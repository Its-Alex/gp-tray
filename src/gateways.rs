use std::fs::OpenOptions;
use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::Instant;

use crate::auth::{AuthOutcome, resolve_override, run_auth, terminate};
use crate::paths::Paths;

const AUTH_TIMEOUT: Duration = Duration::from_secs(120);
const LISTING_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MESSAGE_LENGTH: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gateway {
    pub label: String,
    pub address: String,
}

/// Gateway lists fetched from each portal, one `host<TAB>label<TAB>address`
/// line per gateway: labels may hold any character but a tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchedGateways(Vec<(String, Gateway)>);

impl FetchedGateways {
    pub fn parse(text: &str) -> Self {
        Self(
            text.lines()
                .filter_map(|line| {
                    let mut fields = line.split('\t');
                    let (host, label, address) = (fields.next()?, fields.next()?, fields.next()?);
                    (!host.is_empty() && !address.is_empty()).then(|| {
                        (
                            host.to_owned(),
                            Gateway {
                                label: label.to_owned(),
                                address: address.to_owned(),
                            },
                        )
                    })
                })
                .collect(),
        )
    }

    pub fn render(&self) -> String {
        self.0
            .iter()
            .map(|(host, gateway)| format!("{host}\t{}\t{}\n", gateway.label, gateway.address))
            .collect()
    }

    pub fn for_portal(&self, host: &str) -> Vec<&Gateway> {
        let mut gateways: Vec<&Gateway> = self
            .0
            .iter()
            .filter(|(known, _)| known == host)
            .map(|(_, gateway)| gateway)
            .collect();
        gateways.sort_by_cached_key(|gateway| gateway.label.to_lowercase());
        gateways
    }

    pub fn replace(&mut self, host: &str, gateways: Vec<Gateway>) {
        self.0.retain(|(known, _)| known != host);
        self.0.extend(
            gateways
                .into_iter()
                .map(|gateway| (host.to_owned(), gateway)),
        );
    }

    pub fn display_name<'a>(&'a self, host: &str, gateway: &'a str) -> &'a str {
        self.0
            .iter()
            .find(|(known, known_gateway)| known == host && known_gateway.address == gateway)
            .map(|(_, known_gateway)| known_gateway.label.as_str())
            .filter(|label| !label.is_empty())
            .unwrap_or(gateway)
    }
}

pub fn read(paths: &Paths) -> FetchedGateways {
    std::fs::read_to_string(&paths.fetched_gateways)
        .map(|text| FetchedGateways::parse(&text))
        .unwrap_or_default()
}

fn store(paths: &Paths, host: &str, gateways: Vec<Gateway>) -> io::Result<()> {
    let mut fetched = read(paths);
    fetched.replace(host, gateways);
    std::fs::write(&paths.fetched_gateways, fetched.render())
}

pub fn display_name(paths: &Paths, portal: &str, gateway: &str) -> String {
    read(paths).display_name(portal, gateway).to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    AuthTimedOut,
    AuthCancelled,
    Failed(String),
}

/// Signs in with gpauth, then has openconnect read the portal config without
/// starting a tunnel: openconnect logs every gateway the portal offers, which
/// gpclient never does. Nothing here needs root.
pub async fn fetch(paths: &Paths, portal: &str) -> Result<usize, FetchError> {
    let deadline = Instant::now() + AUTH_TIMEOUT;
    let auth_result = match run_auth(&paths.log_file, portal, deadline).await {
        AuthOutcome::Finished {
            succeeded: true,
            cookie,
            username,
        } => (cookie, username),
        AuthOutcome::Finished { .. } => return Err(FetchError::AuthCancelled),
        AuthOutcome::TimedOut => return Err(FetchError::AuthTimedOut),
        AuthOutcome::SpawnFailed(error) => {
            return Err(FetchError::Failed(format!("cannot run gpauth: {error}")));
        }
    };
    let (secret, username) = auth_result;
    let credential = match username {
        Some(username) => PortalCredential::from_password(username, secret),
        None => PortalCredential::from_auth_result(&secret),
    }
    .ok_or(FetchError::AuthCancelled)?;

    let resolve = resolve_override(&paths.log_file, portal).await;
    let output = list_with_openconnect(portal, &credential, resolve)
        .await
        .map_err(FetchError::Failed)?;
    log_listing(paths, &output);

    let gateways = parse_listing(&output);
    if gateways.is_empty() {
        return Err(FetchError::Failed(last_line(&output)));
    }
    let count = gateways.len();
    store(paths, portal, gateways)
        .map_err(|error| FetchError::Failed(format!("cannot save gateways: {error}")))?;
    Ok(count)
}

#[derive(Debug, PartialEq, Eq)]
struct PortalCredential {
    username: String,
    secret: String,
    secret_field: &'static str,
}

impl PortalCredential {
    fn from_password(username: String, password: Vec<u8>) -> Option<Self> {
        Some(Self {
            username,
            secret: String::from_utf8(password).ok()?,
            secret_field: "",
        })
    }

    fn usergroup(&self) -> String {
        match self.secret_field {
            "" => "portal".to_owned(),
            field => format!("portal:{field}"),
        }
    }

    fn from_auth_result(auth_result: &[u8]) -> Option<Self> {
        let auth: Value = serde_json::from_slice(auth_result).ok()?;
        let success = auth.get("success")?;
        let field = |name: &str| {
            success
                .get(name)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let username = field("username")?.to_owned();
        let (secret, secret_field) = match field("preloginCookie") {
            Some(cookie) => (cookie, "prelogin-cookie"),
            None => (field("portalUserauthcookie")?, "portal-userauthcookie"),
        };
        Some(Self {
            username,
            secret: secret.to_owned(),
            secret_field,
        })
    }
}

/// Returns openconnect's progress output, cut as soon as the announced
/// gateways are listed: past that point openconnect logs in to the first
/// gateway, a second session that could displace the running tunnel. Its
/// stdout carries a gateway session cookie, so it never reaches the log.
async fn list_with_openconnect(
    portal: &str,
    credential: &PortalCredential,
    resolve: Option<String>,
) -> Result<String, String> {
    let spawned = Command::new("openconnect")
        .arg("--protocol=gp")
        .args(resolve)
        .arg(format!("--usergroup={}", credential.usergroup()))
        .arg(format!("--user={}", credential.username))
        .args(["--passwd-on-stdin", "--authenticate", "--non-inter", "--"])
        .arg(portal)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = spawned.map_err(|error| format!("cannot run openconnect: {error}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let secret = format!("{}\n", credential.secret);
        let _ = stdin.write_all(secret.as_bytes()).await;
    }
    let Some(pipe) = child.stderr.take() else {
        return Err("openconnect has no stderr pipe".to_owned());
    };

    let mut output = String::new();
    let mut listing = Listing::default();
    let mut lines = BufReader::new(pipe).lines();
    let deadline = Instant::now() + LISTING_TIMEOUT;
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line,
            () = tokio::time::sleep_until(deadline) => break,
        };
        let Ok(Some(line)) = line else {
            break;
        };
        output.push_str(&line);
        output.push('\n');
        if listing.feed(&line) {
            break;
        }
    }
    terminate(&mut child).await;
    Ok(output)
}

/// Tracks openconnect's `N gateway servers available:` header and the
/// entries that follow it.
#[derive(Debug, Default)]
struct Listing {
    announced: Option<usize>,
    listed: usize,
}

impl Listing {
    /// Returns true once every announced gateway has been listed.
    fn feed(&mut self, line: &str) -> bool {
        if let Some(count) = line
            .strip_suffix(" gateway servers available:")
            .and_then(|count| count.trim().parse().ok())
        {
            self.announced = Some(count);
            self.listed = 0;
        } else if self.announced.is_some() && parse_entry(line).is_some() {
            self.listed += 1;
        }
        self.announced.is_some_and(|count| self.listed >= count)
    }
}

/// openconnect lists each gateway as `  Label (address) [priority N]`, or
/// `[unprioritized]`; labels may themselves hold parentheses.
fn parse_listing(output: &str) -> Vec<Gateway> {
    output.lines().filter_map(parse_entry).collect()
}

fn parse_entry(line: &str) -> Option<Gateway> {
    let entry = line.strip_prefix("  ")?;
    let (entry, rank) = entry.rsplit_once(" [")?;
    let rank = rank.strip_suffix(']')?;
    let ranked = rank == "unprioritized"
        || rank
            .strip_prefix("priority ")
            .is_some_and(|number| number.parse::<i64>().is_ok());
    if !ranked {
        return None;
    }
    let (label, address) = entry.strip_suffix(')')?.rsplit_once(" (")?;
    let valid_address = !address.is_empty()
        && !address.contains(|c: char| c.is_whitespace() || c == '(' || c == ')');
    valid_address.then(|| Gateway {
        label: label.trim().to_owned(),
        address: address.to_owned(),
    })
}

fn log_listing(paths: &Paths, output: &str) {
    let appended = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log_file)
        .and_then(|mut file| file.write_all(output.as_bytes()));
    let _ = appended;
}

fn last_line(output: &str) -> String {
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("openconnect listed no gateways")
        .chars()
        .take(MAX_MESSAGE_LENGTH)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gateway(label: &str, address: &str) -> Gateway {
        Gateway {
            label: label.to_owned(),
            address: address.to_owned(),
        }
    }

    #[test]
    fn parses_openconnect_gateway_listing() {
        let output = "\
Portal set HIP report interval to 60 minutes).
3 gateway servers available:
  Ireland (ie.gw.example.com) [priority 5]
  Australia West (Perth)** (au-west.gw.example.com) [priority 0]
  Lab (lab.gw.example.com:4443) [unprioritized]
   Indented (deeper.gw.example.com) [priority 1]
  No rank (norank.gw.example.com)
  Broken (two words.example.com) [priority 1]
  Bad rank (bad.gw.example.com) [priority x]
";
        assert_eq!(
            parse_listing(output),
            vec![
                gateway("Ireland", "ie.gw.example.com"),
                gateway("Australia West (Perth)**", "au-west.gw.example.com"),
                gateway("Lab", "lab.gw.example.com:4443"),
                gateway("Indented", "deeper.gw.example.com"),
            ]
        );
    }

    #[test]
    fn listing_is_complete_once_every_announced_gateway_is_seen() {
        let mut listing = Listing::default();
        assert!(!listing.feed("  Early (early.example.com) [priority 1]"));
        assert!(!listing.feed("2 gateway servers available:"));
        assert!(!listing.feed("  Ireland (ie.gw.example.com) [priority 5]"));
        assert!(!listing.feed("some noise"));
        assert!(listing.feed("  Sweden (se.gw.example.com) [unprioritized]"));
    }

    #[test]
    fn listing_without_header_never_completes() {
        let mut listing = Listing::default();
        assert!(!listing.feed("  Ireland (ie.gw.example.com) [priority 5]"));
        assert!(!listing.feed("GlobalProtect portal configuration lists no gateway servers."));
    }

    #[test]
    fn reads_the_prelogin_cookie_first() {
        let auth = br#"{"success":{"username":"alex","preloginCookie":"pre","portalUserauthcookie":"portal","token":null}}"#;
        assert_eq!(
            PortalCredential::from_auth_result(auth),
            Some(PortalCredential {
                username: "alex".to_owned(),
                secret: "pre".to_owned(),
                secret_field: "prelogin-cookie",
            })
        );
    }

    #[test]
    fn falls_back_to_the_portal_user_auth_cookie() {
        let auth =
            br#"{"success":{"username":"alex","preloginCookie":"","portalUserauthcookie":"portal"}}"#;
        assert_eq!(
            PortalCredential::from_auth_result(auth).map(|credential| credential.secret_field),
            Some("portal-userauthcookie")
        );
    }

    #[test]
    fn rejects_cancelled_failed_or_incomplete_auth_results() {
        for auth in [
            &br#""cancelled""#[..],
            br#"{"failure":"denied"}"#,
            br#"{"success":{"username":"alex"}}"#,
            br#"{"success":{"preloginCookie":"pre"}}"#,
            b"not json",
            b"",
        ] {
            assert_eq!(PortalCredential::from_auth_result(auth), None);
        }
    }

    #[test]
    fn fetched_gateways_round_trip_sorted_per_portal() {
        let mut fetched = FetchedGateways::default();
        fetched.replace(
            "portal.example.com",
            vec![
                gateway("sweden", "se.example.com"),
                gateway("Finland", "fi.example.com"),
            ],
        );
        fetched.replace("other.example.com", vec![gateway("Other", "o.example.com")]);
        fetched.replace(
            "portal.example.com",
            vec![
                gateway("Sweden", "se.example.com"),
                gateway("Finland", "fi.example.com"),
                gateway("france North", "fr.example.com"),
            ],
        );

        let parsed = FetchedGateways::parse(&fetched.render());
        assert_eq!(parsed, fetched);
        let labels: Vec<&str> = parsed
            .for_portal("portal.example.com")
            .iter()
            .map(|gateway| gateway.label.as_str())
            .collect();
        assert_eq!(labels, ["Finland", "france North", "Sweden"]);
        assert_eq!(parsed.for_portal("other.example.com").len(), 1);
    }

    #[test]
    fn display_name_falls_back_to_the_raw_gateway() {
        let mut fetched = FetchedGateways::default();
        fetched.replace(
            "portal.example.com",
            vec![
                gateway("Sweden", "se.example.com"),
                gateway("", "blank.example.com"),
            ],
        );
        assert_eq!(
            fetched.display_name("portal.example.com", "se.example.com"),
            "Sweden"
        );
        assert_eq!(
            fetched.display_name("portal.example.com", "blank.example.com"),
            "blank.example.com"
        );
        assert_eq!(
            fetched.display_name("other.example.com", "se.example.com"),
            "se.example.com"
        );
        assert_eq!(
            fetched.display_name("portal.example.com", "EU Gateway"),
            "EU Gateway"
        );
    }

    #[test]
    fn malformed_fetched_lines_are_skipped() {
        let parsed =
            FetchedGateways::parse("only-host\nhost\tlabel\n\tlabel\taddr\nhost\t\taddr\n");
        assert_eq!(parsed.for_portal("host"), vec![&gateway("", "addr")]);
    }

    #[test]
    fn failure_detail_is_the_last_non_empty_line() {
        assert_eq!(last_line("a\nFailed to log in\n\n"), "Failed to log in");
        assert_eq!(last_line(""), "openconnect listed no gateways");
    }
}
