//! One `zanei-meeting session` per transcribed call: the line protocol of
//! `zanei_core::meeting::helper` on the helper's stdin and stdout, read on its own thread.

use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use time::OffsetDateTime;
use zanei_core::{
    meeting::helper::{HelperCommand, HelperMessage},
    schema::TranscriptSide,
};
use zanei_macos::host_time;

use super::helper::{HELPER_NAME, HelperError};

pub(super) enum SessionEvent {
    Message(HelperMessage),
    /// A segment, its host clock span converted to wall-clock time on arrival.
    Segment {
        side: TranscriptSide,
        started_at: OffsetDateTime,
        duration: Duration,
        text: String,
    },
    /// A line outside the protocol: the helper is broken. The line is not kept; it can be text.
    Invalid,
    /// The helper closed its stdout, normally by exiting.
    Closed,
}

/// A running session. Dropping it closes the helper's stdin and kills it.
pub(super) struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<SessionEvent>,
}

impl Session {
    /// `standalone`: no host offers calls, so the helper shows the consent window and the
    /// menu bar item while it transcribes.
    pub(super) fn spawn(helper: &Path, standalone: bool) -> Result<Self, HelperError> {
        let mut child = Command::new(helper)
            .arg("session")
            .args(standalone.then_some("--standalone"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let (sender, events) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("zanei-meeting-session".to_owned())
            .spawn(move || {
                for line in stdout
                    .into_iter()
                    .flat_map(|out| BufReader::new(out).lines())
                {
                    let Ok(line) = line else { break };
                    if sender.send(event(&line)).is_err() {
                        return;
                    }
                }
                let _ = sender.send(SessionEvent::Closed);
            });
        // Without a reader the session is dropped, which kills the helper.
        let session = Self {
            child,
            stdin,
            events,
        };
        reader?;
        Ok(session)
    }

    pub(super) fn send(&mut self, command: &HelperCommand) -> Result<(), HelperError> {
        let mut line = serde_json::to_vec(command).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let broken = || std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let stdin = self.stdin.as_mut().ok_or_else(broken)?;
        stdin.write_all(&line)?;
        Ok(stdin.flush()?)
    }

    /// Sends `command` and hands the session back, for a session started for it.
    pub(super) fn sent(mut self, command: &HelperCommand) -> Result<Self, HelperError> {
        self.send(command)?;
        Ok(self)
    }

    pub(super) fn try_recv(&self) -> Option<SessionEvent> {
        self.events.try_recv().ok()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stdin = None;
        // An exited helper reports success here; only a failed wait is worth noting.
        if let Err(error) = self.child.kill().and_then(|()| self.child.wait()) {
            eprintln!(
                "zanei: could not stop {HELPER_NAME} (pid {}): {error}",
                self.child.id()
            );
        }
    }
}

fn event(line: &str) -> SessionEvent {
    match serde_json::from_str(line) {
        Ok(HelperMessage::Segment {
            side,
            start_host_time,
            end_host_time,
            text,
        }) => SessionEvent::Segment {
            side,
            started_at: host_time::wall_clock(start_host_time),
            duration: host_time::between(start_host_time, end_host_time),
            text,
        },
        Ok(message) => SessionEvent::Message(message),
        Err(_) => SessionEvent::Invalid,
    }
}
