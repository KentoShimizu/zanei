//! The line protocol between the recorder and the `zanei-meeting` helper: one JSON object per
//! line on the helper's stdin and stdout. The helper exits as soon as its stdin closes.

use serde::{Deserialize, Serialize};

use super::{MeetingAction, MeetingAvailability, MeetingUnavailable};
use crate::schema::{CallId, TranscriptSide, TranscriptStopReason};

/// Recorder to helper.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperCommand {
    /// Standalone only: show the consent window for a call in `app` (its display name).
    Ask { app: String },
    Start {
        call_id: CallId,
        /// Every process whose audio belongs to the call app.
        pids: Vec<i32>,
        locale: String,
    },
    /// The call app gained or lost processes; replaces the targets of `start`.
    UpdateTargets { pids: Vec<i32> },
    /// Finish the pending text, send it, then `stopped`, and exit.
    Stop,
}

/// Helper to recorder.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperMessage {
    Consent {
        decision: ConsentDecision,
    },
    Recording,
    /// One finalized utterance. Host times are `mach_absolute_time` ticks of the speech span.
    Segment {
        side: TranscriptSide,
        start_host_time: u64,
        end_host_time: u64,
        text: String,
    },
    Failed {
        reason: HelperFailure,
    },
    Stopped,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentDecision {
    Accepted,
    Declined,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperFailure {
    CaptureFailed,
    TranscriberFailed,
}

impl HelperFailure {
    #[must_use]
    pub const fn stop_reason(self) -> TranscriptStopReason {
        match self {
            Self::CaptureFailed => TranscriptStopReason::CaptureFailed,
            Self::TranscriberFailed => TranscriptStopReason::TranscriberFailed,
        }
    }
}

/// The single line `zanei-meeting status [--locale <LOCALE>]` prints.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HelperStatus {
    /// The speech locale: `--locale` when given, else the first macOS preferred language the
    /// transcriber supports. The recorder starts transcription and records calls with it.
    pub locale: String,
    pub os_supported: bool,
    pub transcriber_available: bool,
    pub locale_status: LocaleStatus,
    pub microphone: PermissionState,
    pub audio_capture: PermissionState,
}

/// The speech model of the configured locale, as the OS's asset inventory reports it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocaleStatus {
    Unsupported,
    /// Installable but not installed for this app yet.
    Supported,
    Downloading,
    Installed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionState {
    Granted,
    Denied,
    NotDetermined,
    /// The helper could not check; the recorder treats it as not granted.
    Unknown,
}

impl HelperStatus {
    /// What the recorder reports for this helper status when `transcript` is a capture source.
    #[must_use]
    pub fn availability(&self) -> MeetingAvailability {
        if !self.os_supported {
            return MeetingAvailability::Unavailable(MeetingUnavailable::OsTooOld);
        }
        if !self.transcriber_available {
            return MeetingAvailability::Unavailable(MeetingUnavailable::NoAppleSilicon);
        }
        if self.locale_status == LocaleStatus::Unsupported {
            return MeetingAvailability::Unavailable(MeetingUnavailable::LocaleUnsupported);
        }
        let actions: Vec<_> = [
            (self.microphone != PermissionState::Granted).then_some(MeetingAction::Microphone),
            (self.audio_capture != PermissionState::Granted).then_some(MeetingAction::AudioCapture),
            (self.locale_status != LocaleStatus::Installed).then_some(MeetingAction::SpeechModel),
        ]
        .into_iter()
        .flatten()
        .collect();
        if actions.is_empty() {
            MeetingAvailability::Available
        } else {
            MeetingAvailability::ActionRequired(actions)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_round_trip_and_unknown_shapes_are_rejected() {
        let call_id = CallId::generate();
        let start = format!(
            r#"{{"type":"start","call_id":"{call_id}","pids":[501,502],"locale":"ja-JP"}}"#
        );
        let command: HelperCommand = serde_json::from_str(&start).expect("start line");
        assert_eq!(
            serde_json::to_string(&command).expect("encode start"),
            start
        );

        let segment = r#"{"type":"segment","side":"self","start_host_time":10,"end_host_time":20,"text":"hello"}"#;
        let message: HelperMessage = serde_json::from_str(segment).expect("segment line");
        assert!(matches!(
            message,
            HelperMessage::Segment {
                side: TranscriptSide::Myself,
                ..
            }
        ));
        assert_eq!(serde_json::to_string(&message).expect("encode"), segment);

        for invalid in [
            r#"{"type":"record"}"#,
            r#"{"type":"failed","reason":"capture_failed","detail":"x"}"#,
            r#"{"type":"consent","decision":"maybe"}"#,
            r#"{"type":"segment","side":"them","start_host_time":1,"end_host_time":2,"text":""}"#,
        ] {
            assert!(
                serde_json::from_str::<HelperMessage>(invalid).is_err(),
                "{invalid}"
            );
        }
        assert!(
            serde_json::from_str::<HelperCommand>(
                r#"{"type":"start","call_id":"x","pids":[],"locale":"ja-JP"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn availability_reports_the_blocking_condition_before_fixable_ones() {
        let ready = HelperStatus {
            locale: "ja-JP".to_owned(),
            os_supported: true,
            transcriber_available: true,
            locale_status: LocaleStatus::Installed,
            microphone: PermissionState::Granted,
            audio_capture: PermissionState::Granted,
        };
        assert_eq!(ready.availability(), MeetingAvailability::Available);

        let unprepared = HelperStatus {
            locale_status: LocaleStatus::Supported,
            microphone: PermissionState::NotDetermined,
            audio_capture: PermissionState::Unknown,
            ..ready.clone()
        };
        assert_eq!(
            unprepared.availability(),
            MeetingAvailability::ActionRequired(vec![
                MeetingAction::Microphone,
                MeetingAction::AudioCapture,
                MeetingAction::SpeechModel,
            ])
        );

        let intel = HelperStatus {
            transcriber_available: false,
            ..unprepared.clone()
        };
        assert_eq!(
            intel.availability(),
            MeetingAvailability::Unavailable(MeetingUnavailable::NoAppleSilicon)
        );
        let old_os = HelperStatus {
            os_supported: false,
            ..intel
        };
        assert_eq!(
            old_os.availability(),
            MeetingAvailability::Unavailable(MeetingUnavailable::OsTooOld)
        );
        let unsupported_locale = HelperStatus {
            locale_status: LocaleStatus::Unsupported,
            ..ready
        };
        assert_eq!(
            unsupported_locale.availability(),
            MeetingAvailability::Unavailable(MeetingUnavailable::LocaleUnsupported)
        );
    }
}
