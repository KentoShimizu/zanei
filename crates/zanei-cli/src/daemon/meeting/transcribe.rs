//! Transcribing an accepted call: one helper session, its messages recorded as `transcript.*`
//! events through the pipeline (filters, redaction, limits, retention), and a stop on every path
//! out of the session.

use std::time::{Duration, Instant};

use time::OffsetDateTime;
use zanei_core::{
    RawEvent,
    meeting::helper::{HelperCommand, HelperMessage},
    normalize::format_timestamp,
    privacy::UseKey,
    schema::{
        EventData, TranscriptSegmentData, TranscriptStartData, TranscriptStopData,
        TranscriptStopReason, Window,
    },
};

use super::{
    Call, Meeting, Phase,
    helper::HELPER_NAME,
    host::{HostEvent, RefuseReason},
    session::{Session, SessionEvent},
};

/// How long the helper has to send its last segments after `stop` before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const SOURCE: &str = "macos.speech";

impl Meeting {
    /// Starts the helper for an accepted call.
    pub(super) fn transcribe(&mut self, key: &UseKey) -> Result<(), RefuseReason> {
        let (Some(status), Some(helper)) = (&self.status, &self.helper) else {
            return Err(RefuseReason::Unavailable);
        };
        let (locale, call) = (status.locale.clone(), &self.calls[key]);
        let start = HelperCommand::Start {
            call_id: call.id.clone(),
            // The app's own process; the helper adds the processes macOS holds it responsible for.
            pids: (call.start.app.pid.and_then(|pid| i32::try_from(pid).ok()))
                .into_iter()
                .collect(),
            locale: locale.clone(),
        };
        match Session::spawn(helper).and_then(|session| session.sent(&start)) {
            Ok(session) => {
                self.session = Some((key.clone(), session));
                let started_at = None;
                self.set_phase(key, Phase::Transcribing { locale, started_at });
                Ok(())
            }
            Err(error) => {
                self.problem = Some(error.to_string());
                self.set_phase(key, Phase::NotRecording);
                Err(RefuseReason::Unavailable)
            }
        }
    }

    pub(super) fn session_event(&mut self, event: SessionEvent) {
        let Some(key) = self.session.as_ref().map(|(key, _)| key.clone()) else {
            return;
        };
        let Some(call) = self.calls.get_mut(&key) else {
            self.session = None;
            return;
        };
        match (event, &mut call.phase) {
            (
                SessionEvent::Message(HelperMessage::Recording),
                Phase::Transcribing {
                    locale,
                    started_at: None,
                },
            ) => {
                let now = OffsetDateTime::now_utc();
                let started_at = format_timestamp(now);
                let data = EventData::TranscriptStart(TranscriptStartData {
                    call_id: call.id.clone(),
                    locale: locale.clone(),
                    site: call.site.clone(),
                });
                let raw = call_event(call, data, Some(now), call.start.window.clone());
                let (call_id, app) = (call.id.clone(), call.app.clone());
                // Segments and a stop of a call whose start the store lacks must not be stored.
                if !self.send_event(raw) {
                    return self.finish(&key, TranscriptStopReason::CaptureFailed);
                }
                if let Some(Phase::Transcribing {
                    started_at: started,
                    ..
                }) = self.calls.get_mut(&key).map(|call| &mut call.phase)
                {
                    *started = Some(started_at.clone());
                }
                self.emit(HostEvent::Recording {
                    call_id,
                    app,
                    started_at,
                });
            }
            (
                SessionEvent::Segment {
                    side,
                    started_at,
                    duration,
                    text,
                },
                Phase::Transcribing {
                    started_at: Some(_),
                    ..
                }
                | Phase::Stopping {
                    started_at: Some(_),
                    ..
                },
            ) => {
                let data = EventData::TranscriptSegment(TranscriptSegmentData {
                    call_id: call.id.clone(),
                    side,
                    text: Some(text),
                    duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
                });
                let raw = call_event(call, data, Some(started_at), None);
                self.send_event(raw);
            }
            (
                SessionEvent::Message(HelperMessage::Failed { reason }),
                Phase::Transcribing { .. },
            ) => {
                self.finish(&key, reason.stop_reason());
            }
            // The helper's own stop control (standalone) is the user's stop.
            (SessionEvent::Message(HelperMessage::Stopped), Phase::Transcribing { .. }) => {
                self.finish(&key, TranscriptStopReason::UserStopped);
            }
            (SessionEvent::Closed | SessionEvent::Invalid, Phase::Transcribing { .. }) => {
                self.finish(&key, TranscriptStopReason::CaptureFailed);
            }
            (
                SessionEvent::Message(HelperMessage::Failed { .. } | HelperMessage::Stopped)
                | SessionEvent::Closed
                | SessionEvent::Invalid,
                Phase::Stopping { reason, .. },
            ) => {
                let reason = *reason;
                self.finish(&key, reason);
            }
            // The content is not logged: it can be transcript text.
            _ => eprintln!("zanei: ignored a {HELPER_NAME} message out of turn"),
        }
    }

    /// Asks the helper to send its last segments and stop; it is killed after the timeout.
    pub(super) fn begin_stop(&mut self, key: &UseKey, reason: TranscriptStopReason, now: Instant) {
        let Some(Phase::Transcribing { started_at, .. }) =
            self.calls.get_mut(key).map(|call| &mut call.phase)
        else {
            return;
        };
        let started_at = started_at.take();
        let sent = (self.session.as_mut())
            .filter(|session| session.0 == *key)
            .is_some_and(|(_, session)| session.send(&HelperCommand::Stop).is_ok());
        let deadline = now + STOP_TIMEOUT;
        self.set_phase(
            key,
            Phase::Stopping {
                reason,
                deadline,
                started_at,
            },
        );
        if !sent {
            self.finish(key, reason);
        }
    }

    /// Ends transcription; the stop closes the start in the store when one was written.
    pub(super) fn finish(&mut self, key: &UseKey, reason: TranscriptStopReason) {
        self.drop_session(key);
        let Some(call) = self.calls.get_mut(key) else {
            return;
        };
        let started = matches!(
            call.phase,
            Phase::Transcribing {
                started_at: Some(_),
                ..
            } | Phase::Stopping {
                started_at: Some(_),
                ..
            }
        );
        let call_id = call.id.clone();
        if started {
            let data = EventData::TranscriptStop(TranscriptStopData {
                call_id: call_id.clone(),
                reason,
            });
            let raw = call_event(call, data, None, None);
            self.send_event(raw);
        }
        if self.calls[key].gone {
            self.calls.remove(key);
        } else {
            self.set_phase(key, Phase::Ended);
        }
        self.emit(HostEvent::RecordingStopped { call_id, reason });
    }

    pub(super) fn drop_session(&mut self, key: &UseKey) {
        drop(self.session.take_if(|(owner, _)| *owner == *key));
    }

    /// Whether the pipeline took the event; one it had no room for is counted as dropped.
    fn send_event(&mut self, raw: RawEvent) -> bool {
        let sent = self.events.try_send(raw).is_ok();
        self.dropped = self.dropped.saturating_add(u64::from(!sent));
        sent
    }
}

/// A `transcript.*` event of `call`, with the app and page of the call's start so that the
/// pipeline's filters judge it as they judged the start.
fn call_event(
    call: &Call,
    data: EventData,
    observed_at: Option<OffsetDateTime>,
    window: Option<Window>,
) -> RawEvent {
    RawEvent {
        observed_at,
        source: SOURCE.to_owned(),
        event_type: data.event_type().to_owned(),
        app: call.start.app.clone(),
        window,
        element: None,
        data,
        capture_context: call.start.capture_context.clone(),
    }
}
