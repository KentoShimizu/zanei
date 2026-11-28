//! Call transcription in the recorder: calls detected from audio input are offered for consent
//! to the host that started the recorder with `--host-events`, which answers with `zanei meeting`
//! requests. The heartbeat reports the offer and the helper's availability.

mod helper;
mod host;

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

use time::OffsetDateTime;
use zanei_core::{
    RawEvent,
    config::{CaptureSource, Config, MeetingConfig},
    meeting::{
        CallApp, MeetingAction, MeetingAvailability, MeetingReport, MeetingRequest, MeetingState,
        MeetingUnavailable, helper::HelperStatus,
    },
    normalize::{format_timestamp, normalize},
    privacy::{PrivacyFilter, UseKey, host_in_domains, website_host},
    schema::{CallId, EventData},
};

use super::{DaemonError, pipeline::SharedStoreWriter};
use host::{CloseReason, HostEvent, HostOutput, RefuseReason};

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
}

enum Phase {
    Holding { since: Instant },
    AwaitingConsent { until: Instant, expires_at: String },
    NotRecording,
}

pub(crate) struct Meeting {
    enabled: bool,
    config: MeetingConfig,
    filter: PrivacyFilter,
    host: Option<HostOutput>,
    helper: Option<PathBuf>,
    status: Option<HelperStatus>,
    /// `audio_input.*` and `app.terminate` events as collectors produced them, before any gate.
    signals: Receiver<RawEvent>,
    calls: BTreeMap<UseKey, Call>,
    paused: bool,
    problem: Option<String>,
}

impl Meeting {
    /// With `host_events`, offers go to stdout. The requests queued for an earlier recorder are
    /// dropped: they name its calls, and the CLI queues nothing without a running recorder.
    /// The sender is for the pipeline's call signals, only while `transcript` is a source.
    pub(crate) fn start(
        config: &Config,
        host_events: bool,
        executable: &Path,
        writer: &SharedStoreWriter,
    ) -> Result<(Self, Option<Sender<RawEvent>>), DaemonError> {
        take_requests(writer)?;
        let (sender, signals) = mpsc::channel();
        let host = host_events.then(|| Box::new(io::stdout()) as HostOutput);
        let meeting = Self::new(config, host, helper::locate(executable), signals);
        let tap = meeting.enabled.then_some(sender);
        Ok((meeting, tap))
    }

    fn new(
        config: &Config,
        host: Option<HostOutput>,
        helper: Option<PathBuf>,
        signals: Receiver<RawEvent>,
    ) -> Self {
        let mut meeting = Self {
            enabled: config.capture.sources.contains(&CaptureSource::Transcript),
            config: config.meeting.clone(),
            filter: PrivacyFilter::new(config.filter.clone()),
            host,
            helper,
            status: None,
            signals,
            calls: BTreeMap::new(),
            paused: false,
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
            Phase::Holding { .. } | Phase::NotRecording => None,
        });
        MeetingReport {
            availability: self.availability(),
            state: state.unwrap_or(MeetingState::Idle),
        }
    }

    pub(crate) fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        while let Ok(raw) = self.signals.try_recv() {
            self.signal(raw, now);
        }
        for key in self.calls.keys().cloned().collect::<Vec<_>>() {
            self.advance(&key, now);
        }
    }

    /// Handles the queued `zanei meeting` requests, taken out under the store lock and handled
    /// after it, since a request can run the helper.
    pub(crate) fn serve(&mut self, writer: &SharedStoreWriter) -> Result<(), DaemonError> {
        for request in take_requests(writer)? {
            self.handle(request);
        }
        Ok(())
    }

    fn handle(&mut self, request: MeetingRequest) {
        match request {
            MeetingRequest::Record(call_id) => {
                if let Err(reason) = self.record(&call_id) {
                    self.emit(HostEvent::RecordRefused { call_id, reason });
                }
            }
            // Nothing is transcribed yet that a stop could end, or that `prepare` could prepare.
            MeetingRequest::Stop(_) | MeetingRequest::Prepare => {}
        }
    }

    /// A pause ends every call; after it, a call is offered again only when its app starts
    /// using input again.
    pub(crate) fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            for key in self.calls.keys().cloned().collect::<Vec<_>>() {
                self.end(&key, CloseReason::Paused);
            }
        }
    }

    /// Applies `[meeting]` and the filters; a call they no longer admit ends as excluded.
    pub(crate) fn reconfigure(&mut self, config: &Config) {
        let locale_changed = self.config.locale != config.meeting.locale;
        self.config = config.meeting.clone();
        self.filter = PrivacyFilter::new(config.filter.clone());
        if locale_changed {
            self.refresh_status();
        }
        for key in self.calls.keys().cloned().collect::<Vec<_>>() {
            if self.eligible(&self.calls[&key].start).is_none() {
                self.end(&key, CloseReason::Excluded);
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
            (EventData::AppTerminate(_), Some(_)) => self.end(&key, CloseReason::CallEnded),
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
            return self.end(key, CloseReason::CallEnded);
        }
        match call.phase {
            Phase::Holding { since } if now >= since + DETECT_AFTER => self.detect(key, now),
            Phase::AwaitingConsent { until, .. } if now >= until => {
                call.phase = Phase::NotRecording;
                let call_id = call.id.clone();
                self.emit(HostEvent::CallClosed {
                    call_id,
                    reason: CloseReason::Expired,
                });
            }
            _ => {}
        }
    }

    /// Offers the call unless it cannot be transcribed now; then it waits, unoffered, for a
    /// `record` that can. Without a host there is no one to offer it to yet.
    fn detect(&mut self, key: &UseKey, now: Instant) {
        let mut offer = self.host.is_some() && !self.paused && !self.busy(key);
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
        self.emit(HostEvent::CallDetected {
            call_id,
            app,
            site,
            expires_at,
        });
    }

    fn record(&mut self, call_id: &CallId) -> Result<(), RefuseReason> {
        let key = self.find(call_id).ok_or(RefuseReason::NotActive)?;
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
            MeetingAvailability::ActionRequired(actions)
                if actions.contains(&MeetingAction::Microphone)
                    || actions.contains(&MeetingAction::AudioCapture) =>
            {
                Err(RefuseReason::PermissionMissing)
            }
            // Running the helper for a call is the next change; until then nothing records.
            _ => Err(RefuseReason::Unavailable),
        }
    }

    fn end(&mut self, key: &UseKey, reason: CloseReason) {
        let Some(call) = self.calls.remove(key) else {
            return;
        };
        if !matches!(call.phase, Phase::Holding { .. }) {
            self.emit(HostEvent::CallClosed {
                call_id: call.id,
                reason,
            });
        }
    }

    /// Whether a call other than `key` holds the one offer at a time.
    fn busy(&self, key: &UseKey) -> bool {
        self.calls.iter().any(|(other, call)| {
            other != key && matches!(call.phase, Phase::AwaitingConsent { .. })
        })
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
