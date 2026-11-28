//! Contracts of call transcription: commands to the recorder, the state it reports, and the
//! line protocol with the transcription helper. The recorder owns the behavior behind them.

pub mod helper;

use serde::{Deserialize, Serialize};

use crate::schema::CallId;

/// A command for the recorder, queued in the store by the CLI and taken by the recorder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MeetingRequest {
    /// Transcribe this call; accepted only while the call awaits consent or is not recording.
    Record(CallId),
    Stop(CallId),
    /// Ask once for the microphone and system audio permissions and fetch the language model.
    Prepare,
}

/// The app a call runs in: the call app, or the browser showing the call's page.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CallApp {
    pub name: String,
    pub bundle_id: String,
}

/// Transcription as the recorder reports it in its heartbeat.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeetingReport {
    pub availability: MeetingAvailability,
    pub state: MeetingState,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingAvailability {
    Available,
    /// The user can fix these, mostly with `zanei meeting prepare`.
    ActionRequired(Vec<MeetingAction>),
    Unavailable(MeetingUnavailable),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingAction {
    Microphone,
    AudioCapture,
    SpeechModel,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingUnavailable {
    OsTooOld,
    NoAppleSilicon,
    LocaleUnsupported,
    /// `transcript` is not in `capture.sources`.
    SourceOff,
    /// `zanei-meeting` is not next to the recorder's executable, or did not report its status.
    HelperUnavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingState {
    Idle,
    AwaitingConsent {
        call_id: CallId,
        app: CallApp,
        expires_at: String,
    },
    Recording {
        call_id: CallId,
        app: CallApp,
        started_at: String,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn report_uses_the_documented_status_shape() {
        // Pantaray reads this shape from `zanei status --json`; a serde attribute change breaks it.
        let call_id = CallId::generate();
        let report = MeetingReport {
            availability: MeetingAvailability::ActionRequired(vec![
                MeetingAction::Microphone,
                MeetingAction::SpeechModel,
            ]),
            state: MeetingState::Recording {
                call_id: call_id.clone(),
                app: CallApp {
                    name: "zoom.us".to_owned(),
                    bundle_id: "us.zoom.xos".to_owned(),
                },
                started_at: "2026-11-28T01:02:03.000Z".to_owned(),
            },
        };
        let value = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(
            value,
            json!({
                "availability": { "action_required": ["microphone", "speech_model"] },
                "state": { "recording": {
                    "call_id": call_id.as_str(),
                    "app": { "name": "zoom.us", "bundle_id": "us.zoom.xos" },
                    "started_at": "2026-11-28T01:02:03.000Z"
                } }
            })
        );
        let idle = json!({ "availability": { "unavailable": "source_off" }, "state": "idle" });
        let read: MeetingReport = serde_json::from_value(idle.clone()).expect("idle report");
        assert_eq!(read.state, MeetingState::Idle);
        assert_eq!(serde_json::to_value(read).expect("serialize idle"), idle);
    }
}
