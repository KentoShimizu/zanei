//! The events for the host that started the recorder with `--host-events`: one JSON object per
//! line on stdout. The host shows the consent, the recording, and the stop button from them.

use std::io::{self, Write};

use serde::Serialize;
use zanei_core::{
    meeting::CallApp,
    schema::{CallId, TranscriptStopReason},
};

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum HostEvent {
    /// Ask whether to transcribe the call; the offer lapses at `expires_at`.
    CallDetected {
        call_id: CallId,
        app: CallApp,
        site: Option<String>,
        expires_at: String,
    },
    /// Hide the offer. After `expired` the call goes on: `record` works until another close.
    CallClosed {
        call_id: CallId,
        reason: CloseReason,
    },
    RecordRefused {
        call_id: CallId,
        reason: RefuseReason,
    },
    Recording {
        call_id: CallId,
        app: CallApp,
        started_at: String,
    },
    /// Also ends a `record` whose helper failed before it reported `recording`.
    RecordingStopped {
        call_id: CallId,
        reason: TranscriptStopReason,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CloseReason {
    CallEnded,
    Expired,
    Paused,
    Excluded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RefuseReason {
    NotActive,
    Excluded,
    Paused,
    Busy,
    PermissionMissing,
    Unavailable,
}

pub(super) type HostOutput = Box<dyn Write + Send>;

pub(super) fn write(output: &mut HostOutput, event: &HostEvent) -> io::Result<()> {
    serde_json::to_writer(&mut *output, event)?;
    output.write_all(b"\n")?;
    output.flush()
}
