use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::Instant;

pub enum AuthOutcome {
    Finished { succeeded: bool, cookie: Vec<u8> },
    TimedOut,
    SpawnFailed(io::Error),
}

/// Runs `gpauth` in the user's session: SAML happens in the browser, its
/// stdout is the single-use cookie, as gpauth's JSON auth result.
pub async fn run_auth(log_file: &Path, portal: &str, deadline: Instant) -> AuthOutcome {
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
        },
        Err(error) => AuthOutcome::SpawnFailed(error),
    }
}

pub async fn terminate(child: &mut Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}
