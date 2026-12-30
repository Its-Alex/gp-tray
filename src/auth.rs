use std::fs::OpenOptions;
use std::io;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::Instant;

pub enum AuthOutcome {
    /// `username` is `None` for SAML, where `cookie` is gpauth's auth result.
    /// For a password portal it is `Some` and `cookie` holds the password.
    Finished {
        succeeded: bool,
        cookie: Vec<u8>,
        username: Option<String>,
    },
    TimedOut,
    SpawnFailed(io::Error),
}

const ASKPASS: &str = "/usr/lib/gp-tray/gp-tray-askpass";
const NON_SAML: &str = "non-SAML prelogin response";

/// Signs in with SAML, falling back to a username/password dialog when the
/// portal does not offer SAML (gpauth can only do SAML).
pub async fn run_auth(log_file: &Path, portal: &str, deadline: Instant) -> AuthOutcome {
    // A connected VPN's DNS may not know the portal's public name, so gpauth
    // cannot even ask which sign-in it wants. Go by what it said last time.
    let address = resolve(portal).await;
    if address.is_none() && cached_address(log_file, portal).is_some() {
        return ask_password(portal, deadline).await;
    }
    let offset = std::fs::metadata(log_file).map_or(0, |meta| meta.len());
    match run_gpauth(log_file, portal, deadline).await {
        AuthOutcome::Finished {
            succeeded: false, ..
        } if is_password_portal(log_file, offset) => {
            if let Some(address) = address {
                remember_address(log_file, portal, address);
            }
            ask_password(portal, deadline).await
        }
        outcome => outcome,
    }
}

fn host_of(portal: &str) -> &str {
    portal.split_once(':').map_or(portal, |(host, _)| host)
}

async fn resolve(portal: &str) -> Option<IpAddr> {
    let host = host_of(portal).to_owned();
    tokio::task::spawn_blocking(move || {
        let mut addresses = (host.as_str(), 443).to_socket_addrs().ok()?;
        addresses.next().map(|address| address.ip())
    })
    .await
    .ok()
    .flatten()
}

/// Password portals and their last known address, one `portal address` per
/// line, kept next to the log.
fn address_file(log_file: &Path) -> PathBuf {
    log_file.with_file_name("password-portals")
}

fn cached_address(log_file: &Path, portal: &str) -> Option<IpAddr> {
    let text = std::fs::read_to_string(address_file(log_file)).ok()?;
    text.lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(known, _)| *known == portal)
        .and_then(|(_, address)| address.parse().ok())
}

fn remember_address(log_file: &Path, portal: &str, address: IpAddr) {
    let file = address_file(log_file);
    let mut text: String = std::fs::read_to_string(&file)
        .unwrap_or_default()
        .lines()
        .filter(|line| {
            line.split_once(' ')
                .is_none_or(|(known, _)| known != portal)
        })
        .map(|line| format!("{line}\n"))
        .collect();
    text.push_str(&format!("{portal} {address}\n"));
    let _ = std::fs::write(file, text);
}

/// openconnect's `--resolve` argument, needed only while the name of a
/// password portal does not resolve.
pub async fn resolve_override(log_file: &Path, portal: &str) -> Option<String> {
    if resolve(portal).await.is_some() {
        return None;
    }
    cached_address(log_file, portal)
        .map(|address| format!("--resolve={}:{address}", host_of(portal)))
}

/// Looks only at what this attempt appended to the log.
fn is_password_portal(log_file: &Path, offset: u64) -> bool {
    std::fs::read(log_file).is_ok_and(|log| {
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        String::from_utf8_lossy(log.get(start..).unwrap_or_default()).contains(NON_SAML)
    })
}

async fn ask_password(portal: &str, deadline: Instant) -> AuthOutcome {
    let program = std::env::var_os("GP_TRAY_ASKPASS").unwrap_or_else(|| ASKPASS.into());
    let child = Command::new(program)
        .arg(portal)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let child = match child {
        Ok(child) => child,
        Err(error) => return AuthOutcome::SpawnFailed(error),
    };
    match tokio::time::timeout_at(deadline, child.wait_with_output()).await {
        Err(_) => AuthOutcome::TimedOut,
        Ok(Err(error)) => AuthOutcome::SpawnFailed(error),
        Ok(Ok(output)) => {
            let answer = output
                .status
                .success()
                .then(|| parse_answer(&output.stdout))
                .flatten();
            let succeeded = answer.is_some();
            let (username, password) = answer.unzip();
            AuthOutcome::Finished {
                succeeded,
                cookie: password.unwrap_or_default(),
                username,
            }
        }
    }
}

/// The dialog prints `username\npassword\n`.
fn parse_answer(output: &[u8]) -> Option<(String, Vec<u8>)> {
    let text = std::str::from_utf8(output).ok()?;
    let mut lines = text.split('\n');
    let username = lines.next().filter(|line| !line.is_empty())?;
    let password = lines.next().filter(|line| !line.is_empty())?;
    Some((username.to_owned(), password.as_bytes().to_vec()))
}

/// Runs `gpauth` in the user's session: SAML happens in the browser, its
/// stdout is the single-use cookie, as gpauth's JSON auth result.
async fn run_gpauth(log_file: &Path, portal: &str, deadline: Instant) -> AuthOutcome {
    let stderr = match OpenOptions::new().create(true).append(true).open(log_file) {
        Ok(file) => file,
        Err(error) => return AuthOutcome::SpawnFailed(error),
    };
    let spawned = Command::new("gpauth")
        .args(["--browser", "default", portal])
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr))
        .process_group(0)
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => return AuthOutcome::SpawnFailed(error),
    };
    let Some(mut pipe) = child.stdout.take() else {
        return AuthOutcome::SpawnFailed(io::Error::other("gpauth has no stdout pipe"));
    };
    let reader = tokio::spawn(async move {
        let mut cookie = Vec::new();
        let _ = pipe.read_to_end(&mut cookie).await;
        cookie
    });

    let status = tokio::select! {
        status = child.wait() => status,
        () = tokio::time::sleep_until(deadline) => {
            terminate(&mut child).await;
            return AuthOutcome::TimedOut;
        }
    };
    let cookie = reader.await.unwrap_or_default();
    match status {
        Ok(status) => AuthOutcome::Finished {
            succeeded: status.success(),
            cookie,
            username: None,
        },
        Err(error) => AuthOutcome::SpawnFailed(error),
    }
}

pub async fn terminate(child: &mut Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_dialog_answer() {
        assert_eq!(
            parse_answer(b"CORP\\alex\np w \n"),
            Some(("CORP\\alex".to_owned(), b"p w ".to_vec()))
        );
        assert_eq!(parse_answer(b"alex\n\n"), None);
        assert_eq!(parse_answer(b""), None);
    }

    #[test]
    fn remembers_one_address_per_portal() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("connect.log");
        assert_eq!(cached_address(&log, "a.example"), None);
        remember_address(&log, "a.example", "192.0.2.1".parse().unwrap());
        remember_address(&log, "b.example:4443", "192.0.2.2".parse().unwrap());
        remember_address(&log, "a.example", "192.0.2.3".parse().unwrap());
        assert_eq!(
            cached_address(&log, "a.example"),
            Some("192.0.2.3".parse().unwrap())
        );
        assert_eq!(
            cached_address(&log, "b.example:4443"),
            Some("192.0.2.2".parse().unwrap())
        );
        assert_eq!(host_of("b.example:4443"), "b.example");
    }

    #[test]
    fn detects_a_password_portal_only_in_new_log_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("connect.log");
        std::fs::write(&log, format!("Error: Received {NON_SAML}\n")).unwrap();
        assert!(is_password_portal(&log, 0));
        let offset = std::fs::metadata(&log).unwrap().len();
        assert!(!is_password_portal(&log, offset));
    }
}
