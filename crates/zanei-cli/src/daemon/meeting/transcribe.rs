//! Transcribing an accepted call: one helper session, its messages recorded as `transcript.*`
//! events through the pipeline (filters, redaction, limits, retention), and a stop on every path
//! out, the recorder's own exit and a crash before it included.

use std::{
    collections::BTreeMap,
    sync::mpsc::SyncSender,
    thread,
    time::{Duration, Instant},
};

use time::OffsetDateTime;
use zanei_core::{
    CaptureContext, RawEvent,
    meeting::helper::{ConsentDecision, HelperCommand, HelperMessage},
    normalize::format_timestamp,
    privacy::UseKey,
    schema::{
        App, CallId, EventData, TranscriptSegmentData, TranscriptStartData, TranscriptStopData,
        TranscriptStopReason, Window,
    },
};

use super::{
    Call, DaemonError, Meeting, Phase, helper,
    helper::HELPER_NAME,
    host::{HostEvent, RefuseReason},
    session::{Session, SessionEvent},
};

/// How long the helper has to send its last segments after `stop` before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(10);
const SOURCE: &str = "macos.speech";

/// Closes the calls an earlier recorder left open (a start without a stop) as interrupted. The
/// pipeline keeps these stops whatever the capture settings are now (see `PairedUses`).
pub(super) fn close_interrupted(
    open: &BTreeMap<CallId, App>,
    events: &SyncSender<RawEvent>,
) -> Result<(), DaemonError> {
    for (call_id, app) in open {
        let reason = TranscriptStopReason::Interrupted;
        let call_id = call_id.clone();
        let data = EventData::TranscriptStop(TranscriptStopData { call_id, reason });
        let stop = raw_event(app.clone(), data, None, None, CaptureContext::default());
        events
            .send(stop)
            .map_err(|_| DaemonError::PipelineControl {
                operation: "close interrupted calls",
            })?;
    }
    Ok(())
}

impl Meeting {
    /// Starts the helper for an accepted call; a standalone offer goes on in the session that
    /// asked.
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
        let session = match self.session.take_if(|(owner, _)| *owner == *key) {
            Some((_, session)) => Ok(session),
            None => Session::spawn(helper, self.host.is_none()),
        };
        match session.and_then(|session| session.sent(&start)) {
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
                SessionEvent::Message(HelperMessage::Consent { decision }),
                Phase::AwaitingConsent { .. },
            ) => {
                let call_id = call.id.clone();
                if decision == ConsentDecision::Accepted
                    && let Err(reason) = self.record(&call_id)
                {
                    eprintln!("zanei: could not transcribe the accepted call: {reason:?}");
                }
                if !matches!(self.calls[&key].phase, Phase::Transcribing { .. }) {
                    self.drop_session(&key);
                    self.set_phase(&key, Phase::NotRecording);
                }
            }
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
            (SessionEvent::Closed | SessionEvent::Invalid, Phase::AwaitingConsent { .. }) => {
                self.drop_session(&key);
                self.set_phase(&key, Phase::NotRecording);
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

    /// Stops transcription on the recorder's exit (a signal or the parent's stdin closing). It
    /// runs before the pipeline shuts down, which the stop and the last segments go through, and
    /// gives the helper the stop timeout. Offers simply end with the recorder, and so does a
    /// running `prepare`.
    pub(crate) fn shutdown(&mut self) {
        self.calls.retain(|_, call| {
            call.gone = true;
            matches!(
                call.phase,
                Phase::Transcribing { .. } | Phase::Stopping { .. }
            )
        });
        for key in self.calls.keys().cloned().collect::<Vec<_>>() {
            self.begin_stop(&key, TranscriptStopReason::Shutdown, Instant::now());
        }
        while let Some(key) = self.calls.keys().next().cloned() {
            match self
                .session
                .as_ref()
                .and_then(|(_, session)| session.try_recv())
            {
                Some(event) => self.session_event(event),
                None => {
                    self.advance(&key, Instant::now());
                    thread::sleep(SHUTDOWN_POLL_INTERVAL);
                }
            }
        }
        self.session = None;
        self.stop_preparing();
    }

    pub(super) fn prepare(&mut self) {
        let Some(helper) = self.helper.as_deref().filter(|_| self.enabled) else {
            return;
        };
        if self.preparing.is_none() {
            match helper::prepare(helper, self.config.locale.as_deref()) {
                Ok(child) => self.preparing = Some(child),
                Err(error) => self.problem = Some(error.to_string()),
            }
        }
    }

    /// Kills a running `prepare`, whose dialogs then close.
    pub(super) fn stop_preparing(&mut self) {
        if let Some(mut child) = self.preparing.take()
            && let Err(error) = child.kill().and_then(|()| child.wait())
        {
            eprintln!(
                "zanei: could not stop {HELPER_NAME} prepare (pid {}): {error}",
                child.id()
            );
        }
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
    let context = call.start.capture_context.clone();
    raw_event(call.start.app.clone(), data, observed_at, window, context)
}

fn raw_event(
    app: App,
    data: EventData,
    observed_at: Option<OffsetDateTime>,
    window: Option<Window>,
    capture_context: CaptureContext,
) -> RawEvent {
    RawEvent {
        observed_at,
        source: SOURCE.to_owned(),
        event_type: data.event_type().to_owned(),
        app,
        window,
        element: None,
        data,
        capture_context,
    }
}
