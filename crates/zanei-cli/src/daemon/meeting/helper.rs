//! The `zanei-meeting` helper next to the recorder's executable: its one-line `status`, and
//! `prepare`, which asks for the permissions and fetches the speech model.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use zanei_core::meeting::helper::HelperStatus;

pub(super) const HELPER_NAME: &str = "zanei-meeting";
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(20);

pub(super) fn locate(executable: &Path) -> Option<PathBuf> {
    let helper = executable.parent()?.join(HELPER_NAME);
    helper.is_file().then_some(helper)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HelperError {
    #[error("failed to run or talk to {HELPER_NAME}: {0}")]
    Launch(#[from] io::Error),
    #[error("{HELPER_NAME} status did not finish within {} seconds", STATUS_TIMEOUT.as_secs())]
    Timeout,
    #[error("{HELPER_NAME} exited with {0}")]
    Failed(ExitStatus),
    #[error("{HELPER_NAME} status printed an invalid line: {0}")]
    InvalidStatus(#[from] serde_json::Error),
}

/// Runs `zanei-meeting prepare [--locale <LOCALE>]` on its own thread, which waits as long as
/// the user takes to answer the permission dialogs, then reads the status it leaves.
pub(super) fn prepare(
    helper: PathBuf,
    locale: Option<String>,
) -> Result<Receiver<Result<HelperStatus, HelperError>>, HelperError> {
    let (sender, done) = mpsc::channel();
    thread::Builder::new()
        .name("zanei-meeting-prepare".to_owned())
        .spawn(move || {
            let mut command = Command::new(&helper);
            command
                .arg("prepare")
                .args(locale.iter().flat_map(|l| ["--locale", l]));
            let result = match command.stdin(Stdio::null()).status() {
                Ok(exit) if exit.success() => status(&helper, locale.as_deref()),
                Ok(exit) => Err(HelperError::Failed(exit)),
                Err(error) => Err(error.into()),
            };
            // A recorder that stopped waiting for the result has no one to tell.
            let _ = sender.send(result);
        })?;
    Ok(done)
}

/// Runs `zanei-meeting status [--locale <LOCALE>]`, killing it after five seconds.
pub(super) fn status(helper: &Path, locale: Option<&str>) -> Result<HelperStatus, HelperError> {
    let locale = locale.map(|locale| ["--locale", locale]);
    let mut child = Command::new(helper)
        .arg("status")
        .args(locale.into_iter().flatten())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            // A helper that exited meanwhile reports success; only a failed wait is an error.
            child.kill().and_then(|()| child.wait())?;
            return Err(HelperError::Timeout);
        }
        thread::sleep(STATUS_POLL_INTERVAL);
    };
    if !status.success() {
        return Err(HelperError::Failed(status));
    }
    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout.read_to_string(&mut output)?;
    }
    Ok(serde_json::from_str(output.trim_end())?)
}
