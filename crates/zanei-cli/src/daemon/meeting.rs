//! Call transcription in the recorder: calls detected from audio input are offered for consent,
//! to the host that started the recorder with `--host-events` or through the helper's window,
//! and a call the user accepts is transcribed by the `zanei-meeting` helper (see `transcribe`).
//! The heartbeat reports the offer, the transcription, and the helper's availability.

mod helper;
mod host;
mod session;
mod transcribe;

use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    process::Child,
    sync::mpsc::{Receiver, SyncSender},
    time::{Duration, Instant},
};

use time::OffsetDateTime;
use zanei_core::{
    RawEvent,
    config::{CaptureSource, Config, MeetingConfig},
    meeting::{
        CallApp, MeetingAction, MeetingAvailability, MeetingReport, MeetingRequest, MeetingState,
        MeetingUnavailable,
        helper::{HelperCommand, HelperStatus},
    },
    normalize::{format_timestamp, normalize},
    privacy::{PrivacyFilter, UseKey, host_in_domains, website_host},
    schema::{App, CallId, EventData, TranscriptStopReason},
};

use super::{
    DaemonError,
    pipeline::{Pipeline, SharedStoreWriter},
};
use helper::HelperError;
use host::{CloseReason, HostEvent, HostOutput, RefuseReason};
use session::Session;

/// Microphone use this long makes a call (the same value as the microphone hook's).
const DETECT_AFTER: Duration = Duration::from_secs(5);
/// Input silence this long ends a call; a start within it continues the call (muting).
const END_AFTER: Duration = Duration::from_secs(60);
/// How long an offer waits for consent. Afterwards `record` still works while the call lasts.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(120);

/// One app's call, from its first microphone use until its input has been silent for a minute.
struct Call {
    id: CallId,
    app: CallApp,
    site: Option<String>,
    /// The `audio_input.start` that made the call, with its window and page. It stays in memory
    /// only, to judge the call again when the filters or the call lists change.
    start: RawEvent,
    phase: Phase,
    input_stopped: Option<Instant>,
    /// The call is over; it goes once its transcription has stopped.
    gone: bool,
}

enum Phase {
    Holding {
        since: Instant,
    },
    AwaitingConsent {
        until: Instant,
        expires_at: String,
    },
    NotRecording,
    /// The helper was told to start; `started_at` is set once it reports `recording`.
    Transcribing {
        locale: String,
        started_at: Option<String>,
    },
    Stopping {
        reason: TranscriptStopReason,
        deadline: Instant,
        started_at: Option<String>,
    },
    /// Transcription stopped while the call goes on; the call is not offered again.
    Ended,
}

/// Why a call ends before its transcription, if any, has stopped.
#[derive(Clone, Copy)]
enum End {
    CallEnded,
    Paused,
    Excluded,
}

impl End {
    const fn close_reason(self) -> CloseReason {
        match self {
            Self::CallEnded => CloseReason::CallEnded,
            Self::Paused => CloseReason::Paused,
            Self::Excluded => CloseReason::Excluded,
        }
    }

    const fn stop_reason(self) -> TranscriptStopReason {
        match self {
            Self::CallEnded => TranscriptStopReason::CallEnded,
            Self::Paused => TranscriptStopReason::Paused,
            Self::Excluded => TranscriptStopReason::Excluded,
        }
    }
}

pub(crate) struct Meeting {
    enabled: bool,
    config: MeetingConfig,
    filter: PrivacyFilter,
    host: Option<HostOutput>,
    helper: Option<PathBuf>,
    status: Option<HelperStatus>,
    /// A running `zanei-meeting prepare`.
    preparing: Option<Child>,
    /// `audio_input.*` and `app.terminate` events as collectors produced them, before any gate.
    signals: Receiver<RawEvent>,
    /// The pipeline, which judges `transcript.*` events as it judges any other.
    events: SyncSender<RawEvent>,
    calls: BTreeMap<UseKey, Call>,
    session: Option<(UseKey, Session)>,
    paused: bool,
    dropped: u64,
    problem: Option<String>,
}

impl Meeting {
    /// With `host_events`, offers go to stdout. The requests queued for an earlier recorder are
    /// dropped: they name its calls, and the CLI queues nothing without a running recorder. The
    /// calls the store records as open (`recorded_open_starts`) are closed as interrupted.
    /// Like the recorder's other permissions, what the helper reports missing is asked for now.
    pub(crate) fn start(
        config: &Config,
        host_events: bool,
        pipeline: &mut Pipeline,
        store: (&SharedStoreWriter, &BTreeMap<CallId, App>),
    ) -> Result<Self, DaemonError> {
        take_requests(store.0)?;
        let events = pipeline.sender().clone();
        transcribe::close_interrupted(store.1, &events)?;
        let signals = pipeline.take_call_signals();
        let signals = signals.unwrap_or_else(|| std::sync::mpsc::channel().1);
        let host = host_events.then(|| Box::new(io::stdout()) as HostOutput);
        let executable = crate::executable::current().map_err(DaemonError::CurrentExecutable)?;
        let helper = helper::locate(&executable);
        let mut meeting = Self::new(config, host, helper, signals, events);
        meeting.prepare_missing();
        Ok(meeting)
    }

    /// Runs `prepare` when the helper reports a missing permission or speech model. The helper
    /// is the recorder's child, so macOS asks on behalf of the recorder, which records the calls.
    /// A Mac that cannot transcribe, or a recorder without the helper, asks for nothing.
    fn prepare_missing(&mut self) {
        if matches!(self.availability(), MeetingAvailability::ActionRequired(_)) {
            self.prepare();
        }
    }

    /// A recorder without a host or a helper, whose transcript events go nowhere.
    #[cfg(test)]
    pub(crate) fn off(config: &Config) -> Self {
        let signals = std::sync::mpsc::channel().1;
        Self::new(
            config,
            None,
            None,
            signals,
            std::sync::mpsc::sync_channel(0).0,
        )
    }

    fn new(
        config: &Config,
        host: Option<HostOutput>,
        helper: Option<PathBuf>,
        signals: Receiver<RawEvent>,
        events: SyncSender<RawEvent>,
    ) -> Self {
        let mut meeting = Self {
            enabled: config.capture.sources.contains(&CaptureSource::Transcript),
            config: config.meeting.clone(),
            filter: PrivacyFilter::new(config.filter.clone()),
            host,
            helper,
            status: None,
            preparing: None,
            signals,
            events,
            calls: BTreeMap::new(),
            session: None,
            paused: false,
            dropped: 0,
            problem: None,
        };
        meeting.refresh_status();
        meeting
    }

    pub(crate) fn report(&self) -> MeetingReport {
        let state = self.calls.values().find_map(|call| match &call.phase {
            Phase::AwaitingConsent { expires_at, .. } => Some(MeetingState::AwaitingConsent {
                call_id: call.id.clone(),
                app: call.app.clone(),
                expires_at: expires_at.clone(),
            }),
            Phase::Transcribing {
                started_at: Some(started_at),
                ..
            }
            | Phase::Stopping {
                started_at: Some(started_at),
                ..
            } => Some(MeetingState::Recording {
                call_id: call.id.clone(),
                app: call.app.clone(),
                started_at: started_at.clone(),
            }),
            _ => None,
        });
        MeetingReport {
            availability: self.availability(),
            state: state.unwrap_or(MeetingState::Idle),
        }
    }

    pub(crate) fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Transcript events the pipeline queue had no room for.
    pub(crate) const fn dropped(&self) -> u64 {
        self.dropped
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        match (self.preparing.as_mut().map(Child::try_wait)).and_then(Result::transpose) {
            None => {}
            Some(Ok(exit)) => {
                self.preparing = None;
                if exit.success() {
                    self.refresh_status();
                } else {
                    self.problem = Some(HelperError::Failed(exit).to_string());
                }
            }
            Some(Err(error)) => {
                self.problem = Some(HelperError::from(error).to_string());
                self.stop_preparing();
            }
        }
        while let Ok(raw) = self.signals.try_recv() {
            self.signal(raw, now);
        }
        while let Some(event) = self
            .session
            .as_ref()
            .and_then(|(_, session)| session.try_recv())
        {
            self.session_event(event);
        }
        for key in self.calls.keys().cloned().collect::<Vec<_>>() {
            self.advance(&key, now);
        }
    }

    /// Flushes `pipeline` while transcription goes on: a stop a pause began still reaches the
    /// helper and its deadline while a failing store holds the flush.
    pub(crate) fn flush(&mut self, pipeline: &Pipeline) -> Result<(), DaemonError> {
        pipeline.flush_while(|| self.tick(Instant::now()))
    }

    /// Handles the queued `zanei meeting` requests, taken out under the store lock and handled
    /// after it, since a request can run the helper.
    pub(crate) fn serve(&mut self, writer: &SharedStoreWriter) -> Result<(), DaemonError> {
        for request in take_requests(writer)? {
            self.handle(request, Instant::now());
        }
        Ok(())
    }

    fn handle(&mut self, request: MeetingRequest, now: Instant) {
        match request {
            MeetingRequest::Record(call_id) => {
                if let Err(reason) = self.record(&call_id) {
                    self.emit(HostEvent::RecordRefused { call_id, reason });
                }
            }
            MeetingRequest::Stop(call_id) => {
                if let Some(key) = self.find(&call_id) {
                    self.begin_stop(&key, TranscriptStopReason::UserStopped, now);
                }
            }
            MeetingRequest::Prepare => self.prepare(),
        }
    }

    /// A pause ends every call; after it, a call is offered again only when its app starts
    /// using input again.
    pub(crate) fn set_paused(&mut self, paused: bool, now: Instant) {
        self.paused = paused;
        if paused {
            for key in self.calls.keys().cloned().collect::<Vec<_>>() {
                self.end(&key, End::Paused, now);
            }
        }
    }

    /// Applies `[meeting]` and the filters; a call they no longer admit ends as excluded.
    pub(crate) fn reconfigure(&mut self, config: &Config, now: Instant) {
        let locale_changed = self.config.locale != config.meeting.locale;
        self.config = config.meeting.clone();
        self.filter = PrivacyFilter::new(config.filter.clone());
        if locale_changed {
            self.refresh_status();
        }
        for key in self.calls.keys().cloned().collect::<Vec<_>>() {
            if self.eligible(&self.calls[&key].start).is_none() {
                self.end(&key, End::Excluded, now);
            }
        }
    }

    fn availability(&self) -> MeetingAvailability {
        if !self.enabled {
            return MeetingAvailability::Unavailable(MeetingUnavailable::SourceOff);
        }
        self.status.as_ref().map_or(
            MeetingAvailability::Unavailable(MeetingUnavailable::HelperUnavailable),
            HelperStatus::availability,
        )
    }

    fn refresh_status(&mut self) {
        if let (true, Some(helper)) = (self.enabled, &self.helper) {
            match helper::status(helper, self.config.locale.as_deref()) {
                Ok(status) => (self.status, self.problem) = (Some(status), None),
                Err(error) => (self.status, self.problem) = (None, Some(error.to_string())),
            }
        }
    }

    fn signal(&mut self, raw: RawEvent, now: Instant) {
        let key = UseKey::of(&raw.app);
        match (&raw.data, self.calls.get_mut(&key)) {
            (EventData::AudioInputStart(_), Some(call)) => call.input_stopped = None,
            (EventData::AudioInputStart(_), None) => {
                if let Some((app, site)) = self.eligible(&raw) {
                    let call = Call {
                        id: CallId::generate(),
                        app,
                        site,
                        start: raw,
                        phase: Phase::Holding { since: now },
                        input_stopped: None,
                        gone: false,
                    };
                    self.calls.insert(key, call);
                }
            }
            (EventData::AudioInputStop(_), Some(call)) => {
                if matches!(call.phase, Phase::Holding { .. }) {
                    self.calls.remove(&key);
                } else {
                    call.input_stopped.get_or_insert(now);
                }
            }
            (EventData::AppTerminate(_), Some(_)) => self.end(&key, End::CallEnded, now),
            _ => {}
        }
    }

    /// The call a start makes, if any. A start that shows a page is a browser's, matched by the
    /// page's host against `call_sites`; any other by bundle id against `call_apps`. Either way
    /// the filters must admit the start, so exclusions win.
    fn eligible(&self, start: &RawEvent) -> Option<(CallApp, Option<String>)> {
        let bundle_id = start.app.bundle_id.clone()?;
        let site = match start.capture_context.url.as_deref() {
            Some(url) => Some(
                website_host(url).filter(|host| host_in_domains(host, &self.config.call_sites))?,
            ),
            None => {
                let mut apps = self.config.call_apps.iter();
                apps.any(|app| app.eq_ignore_ascii_case(&bundle_id))
                    .then_some(None)?
            }
        };
        let normalized = normalize(start.clone(), OffsetDateTime::now_utc(), 0).ok()?;
        self.filter.process(normalized)?;
        let app = CallApp {
            name: start.app.name.clone(),
            bundle_id,
        };
        Some((app, site))
    }

    fn advance(&mut self, key: &UseKey, now: Instant) {
        let Some(call) = self.calls.get_mut(key) else {
            return;
        };
        if call
            .input_stopped
            .is_some_and(|stopped| now >= stopped + END_AFTER)
        {
            call.input_stopped = None;
            return self.end(key, End::CallEnded, now);
        }
        match call.phase {
            Phase::Holding { since } if now >= since + DETECT_AFTER => self.detect(key, now),
            Phase::AwaitingConsent { until, .. } if now >= until => {
                call.phase = Phase::NotRecording;
                let call_id = call.id.clone();
                self.drop_session(key);
                self.emit(HostEvent::CallClosed {
                    call_id,
                    reason: CloseReason::Expired,
                });
            }
            Phase::Stopping {
                reason, deadline, ..
            } if now >= deadline => self.finish(key, reason),
            _ => {}
        }
    }

    /// Offers the call unless it cannot be transcribed now; then it waits, unoffered, for a
    /// `record` that can. Without a host, the helper asks in its own window.
    fn detect(&mut self, key: &UseKey, now: Instant) {
        let mut offer = !self.paused && !self.busy(key);
        if offer {
            // Permissions change while the recorder runs. The read is bounded at five seconds and
            // happens once per call; the report shows its result too.
            self.refresh_status();
            offer = self.availability() == MeetingAvailability::Available;
        }
        let Some(call) = self.calls.get_mut(key) else {
            return;
        };
        if !offer {
            call.phase = Phase::NotRecording;
            return;
        }
        let expires_at = format_timestamp(OffsetDateTime::now_utc() + CONSENT_TIMEOUT);
        call.phase = Phase::AwaitingConsent {
            until: now + CONSENT_TIMEOUT,
            expires_at: expires_at.clone(),
        };
        let (call_id, app, site) = (call.id.clone(), call.app.clone(), call.site.clone());
        if self.host.is_some() {
            return self.emit(HostEvent::CallDetected {
                call_id,
                app,
                site,
                expires_at,
            });
        }
        // Offered means available, which a helper's status reported.
        let ask = HelperCommand::Ask { app: app.name };
        let asked = (self.helper.as_deref()).map(|helper| Session::spawn(helper, true)?.sent(&ask));
        match asked {
            Some(Ok(session)) => self.session = Some((key.clone(), session)),
            Some(Err(error)) => {
                self.problem = Some(error.to_string());
                self.set_phase(key, Phase::NotRecording);
            }
            None => self.set_phase(key, Phase::NotRecording),
        }
    }

    fn record(&mut self, call_id: &CallId) -> Result<(), RefuseReason> {
        let key = self.find(call_id).ok_or(RefuseReason::NotActive)?;
        match self.calls[&key].phase {
            Phase::AwaitingConsent { .. } | Phase::NotRecording => {}
            Phase::Transcribing { .. } | Phase::Stopping { .. } => return Err(RefuseReason::Busy),
            Phase::Holding { .. } | Phase::Ended => return Err(RefuseReason::NotActive),
        }
        if self.paused {
            return Err(RefuseReason::Paused);
        }
        if self.eligible(&self.calls[&key].start).is_none() {
            return Err(RefuseReason::Excluded);
        }
        if self.busy(&key) {
            return Err(RefuseReason::Busy);
        }
        // Permissions can change at any time; recheck them before every recording.
        self.refresh_status();
        match self.availability() {
            MeetingAvailability::Available => self.transcribe(&key),
            MeetingAvailability::ActionRequired(actions)
                if actions.contains(&MeetingAction::Microphone)
                    || actions.contains(&MeetingAction::AudioCapture) =>
            {
                Err(RefuseReason::PermissionMissing)
            }
            _ => Err(RefuseReason::Unavailable),
        }
    }

    fn end(&mut self, key: &UseKey, end: End, now: Instant) {
        let Some(call) = self.calls.get_mut(key) else {
            return;
        };
        call.gone = true;
        match call.phase {
            Phase::Transcribing { .. } => self.begin_stop(key, end.stop_reason(), now),
            Phase::Stopping { .. } => {}
            Phase::AwaitingConsent { .. } | Phase::NotRecording => {
                let call_id = call.id.clone();
                self.calls.remove(key);
                self.drop_session(key);
                let reason = end.close_reason();
                self.emit(HostEvent::CallClosed { call_id, reason });
            }
            Phase::Holding { .. } | Phase::Ended => drop(self.calls.remove(key)),
        }
    }

    /// Whether a call other than `key` holds the one offer or transcription at a time.
    fn busy(&self, key: &UseKey) -> bool {
        self.calls.iter().any(|(other, call)| {
            other != key
                && matches!(
                    call.phase,
                    Phase::AwaitingConsent { .. }
                        | Phase::Transcribing { .. }
                        | Phase::Stopping { .. }
                )
        })
    }

    fn set_phase(&mut self, key: &UseKey, phase: Phase) {
        if let Some(call) = self.calls.get_mut(key) {
            call.phase = phase;
        }
    }

    fn find(&self, call_id: &CallId) -> Option<UseKey> {
        self.calls
            .iter()
            .find(|(_, call)| call.id == *call_id)
            .map(|(key, _)| key.clone())
    }

    fn emit(&mut self, event: HostEvent) {
        if let Some(output) = &mut self.host
            && let Err(error) = host::write(output, &event)
        {
            self.problem = Some(format!("could not write a host event: {error}"));
        }
    }
}

fn take_requests(writer: &SharedStoreWriter) -> Result<Vec<MeetingRequest>, DaemonError> {
    let writer = writer
        .lock()
        .map_err(|_| DaemonError::SynchronizationPoisoned {
            name: "store writer",
        })?;
    Ok(writer.take_meeting_requests()?)
}

#[cfg(test)]
mod tests;
