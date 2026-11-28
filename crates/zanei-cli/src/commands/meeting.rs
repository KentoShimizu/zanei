use std::path::Path;

use zanei_core::meeting::MeetingRequest;

use super::control::daemon_running;
use super::{EXIT_NO_DAEMON, EXIT_SUCCESS};
use crate::cli::MeetingCommand;
use crate::error::CliError;
use crate::store_access::{self, KeyAccess, KeyPrompt};

/// Queues the command for the running recorder, the one path from the CLI to it. The outcome
/// arrives in `zanei status` and, for an embedding host, in its events.
pub fn run(store_path: &Path, command: MeetingCommand, quiet: bool) -> Result<u8, CliError> {
    // A recorder's call ids die with it, so a request it never reads would only go stale.
    if !daemon_running(store_path)? {
        if !quiet {
            eprintln!("Zanei daemon is not running");
        }
        return Ok(EXIT_NO_DAEMON);
    }
    let (request, notice) = match command {
        MeetingCommand::Record { call_id } => (
            MeetingRequest::Record(call_id),
            "Requested transcription of the call",
        ),
        MeetingCommand::Stop { call_id } => (
            MeetingRequest::Stop(call_id),
            "Requested to stop transcribing the call",
        ),
        MeetingCommand::Prepare => (
            MeetingRequest::Prepare,
            "Requested permissions and the speech model",
        ),
    };
    let writer = store_access::open_writer(store_path, KeyAccess::Existing, KeyPrompt::Allowed)?;
    writer.request_meeting(&request)?;
    if !quiet {
        println!("{notice}");
    }
    Ok(EXIT_SUCCESS)
}
