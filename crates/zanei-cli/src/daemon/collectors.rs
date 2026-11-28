pub(super) mod relay;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::mpsc::{Receiver, SyncSender},
};

use zanei_collector::{Capability, Collector, RawEvent};
use zanei_core::{
    config::{CaptureConfig, CaptureSource, Config, FilterConfig},
    schema::{App, CallId, EventData},
    store::{QueryFilter, StoreError, StoreReader},
};
use zanei_macos::{
    CapturePolicy, SecureInputMonitor, SecureInputProbe,
    audio_input::{AudioInputCollector, recorded_open_uses},
    ax::{AxCollector, AxCollectorOptions, click_channel},
    browser_context::{BrowserTarget, required_browser_targets},
    chrome::{
        ChromeCollector, ChromeEligibilityPublisher, ChromeObserver, chrome_eligibility_channel,
    },
    content_snapshot::{ContentSnapshotCollector, snapshot_trigger_channel},
    eventtap::{EventTapCollector, EventTapMode, InputSourceObserver},
    focus_context::FocusContext,
    input_authorization_channel,
    workspace::{WorkspaceCollector, WorkspaceEvent, WorkspaceObserver, notification_channel},
};

use super::supervisor::{CollectorCounters, Managed};

#[cfg(test)]
use self::relay::Relay;
#[cfg(test)]
use super::supervisor::{
    ManagedCollector, start_collector, start_collector_if_allowed, supervise_collector,
};

pub(crate) struct CollectorSet {
    pub(super) workspace: Option<Managed<WorkspaceCollector>>,
    pub(super) ax: Option<Managed<AxCollector>>,
    pub(super) content_snapshot: Option<Managed<ContentSnapshotCollector>>,
    pub(super) eventtap: Option<Managed<EventTapCollector>>,
    pub(super) chrome: Option<Managed<ChromeCollector>>,
    pub(super) audio_input: Option<Managed<AudioInputCollector>>,
    chrome_eligibility: ChromeEligibilityPublisher,
    pub(super) browser_targets: BTreeSet<BrowserTarget>,
    capture_policy: CapturePolicy,
    chrome_observer: ChromeObserver,
    focus_context: FocusContext,
    capture: CaptureConfig,
    filter: FilterConfig,
    _secure_input_monitor: Option<SecureInputMonitor>,
    pub(super) retained_collector_health: BTreeMap<String, CollectorCounters>,
    pub(super) producer_failures: ProducerFailures,
    pub(super) start_errors: BTreeMap<String, String>,
    pub(super) eventtap_start_gate: super::supervisor::EventTapStartGate,
    #[cfg(test)]
    pub(super) secure_input_runtime_override: Option<bool>,
    #[cfg(test)]
    pub(super) eventtap_runtime_override: Option<bool>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ProducerFailureOrigin {
    SecureInputStart,
    WorkspaceMainThread,
    EventTapMainThread,
    ContentSnapshotFilter,
}

impl ProducerFailureOrigin {
    const fn component(self) -> &'static str {
        match self {
            Self::SecureInputStart => "secure_input",
            Self::WorkspaceMainThread => "workspace",
            Self::EventTapMainThread => "eventtap",
            Self::ContentSnapshotFilter => "content_snapshot",
        }
    }
}

#[derive(Default)]
pub(super) struct ProducerFailures {
    reasons: BTreeMap<ProducerFailureOrigin, String>,
}

impl ProducerFailures {
    fn record(&mut self, origin: ProducerFailureOrigin, result: Result<(), String>) {
        match result {
            Ok(()) => self.clear(origin),
            Err(reason) => {
                self.reasons.insert(origin, reason);
            }
        }
    }

    pub(super) fn clear(&mut self, origin: ProducerFailureOrigin) {
        self.reasons.remove(&origin);
    }

    pub(super) fn contains(&self, origin: ProducerFailureOrigin) -> bool {
        self.reasons.contains_key(&origin)
    }

    pub(super) fn reasons(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.reasons
            .iter()
            .map(|(origin, reason)| (origin.component(), reason.as_str()))
    }
}

impl CollectorSet {
    pub(crate) fn new(config: &Config) -> Self {
        Self::new_with_secure_input_start(config, || {
            SecureInputMonitor::start().map_err(|error| error.to_string())
        })
    }

    fn new_with_secure_input_start(
        config: &Config,
        start_secure_input: impl FnOnce() -> Result<(SecureInputMonitor, SecureInputProbe), String>,
    ) -> Self {
        let sources = &config.capture.sources;
        let capture_app = sources.contains(&CaptureSource::App);
        let capture_window = sources.contains(&CaptureSource::Window);
        let capture_ui = sources.contains(&CaptureSource::Ui);
        let capture_content = config.capture.content_snapshot;
        let capture_input = sources.contains(&CaptureSource::Input);
        let capture_browser = sources.contains(&CaptureSource::Browser);
        // Below macOS 14 no API names the process using input, so nothing is recorded. Calls
        // are detected from it too; the gate stores its events only for `audio_input`.
        let capture_audio_input = (sources.contains(&CaptureSource::AudioInput)
            || sources.contains(&CaptureSource::Transcript))
            && AudioInputCollector::supported();
        let browser_targets = required_browser_targets(&config.capture, &config.filter);
        let browser_required = !browser_targets.is_empty();
        let capture_ax = capture_window
            || capture_ui
            || capture_input
            || capture_browser
            || capture_content
            || browser_required;
        let (chrome_eligibility, chrome_tracker) =
            chrome_eligibility_channel(config.filter.clone());
        let focus_context = FocusContext::new();
        let chrome_observer = ChromeObserver::new();

        let mut subscribers = Vec::new();
        // Queue the content reset before AX publishes the focus resync trigger.
        let content_lifecycle = capture_content.then(|| subscriber(&mut subscribers));
        let ax_lifecycle = capture_ax.then(|| subscriber(&mut subscribers));
        let audio_lifecycle = capture_audio_input.then(|| subscriber(&mut subscribers));
        let workspace = (capture_app
            || capture_ax
            || capture_browser
            || browser_required
            || capture_audio_input)
            .then(|| Managed::new(WorkspaceCollector::new(subscribers)));

        let (click_sender, click_receiver) = click_channel();
        let (authorization_publisher, authorizations) = input_authorization_channel();
        // Key input also tells AX when to look for fields that announce no focus or value
        // changes, so the channel exists whether or not text bodies are captured.
        let authorization_publisher =
            (capture_ax && capture_input).then_some(authorization_publisher);
        let monitor_required = config.capture.text_content && capture_input || capture_content;
        let mut producer_failures = ProducerFailures::default();
        let (secure_input_monitor, secure_input_probe) = if monitor_required {
            match start_secure_input() {
                Ok((monitor, probe)) => (Some(monitor), Some(probe)),
                Err(error) => {
                    producer_failures.record(ProducerFailureOrigin::SecureInputStart, Err(error));
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        let (snapshot_trigger_publisher, snapshot_trigger_receiver) =
            if capture_content && secure_input_probe.is_some() {
                let (publisher, receiver) = snapshot_trigger_channel();
                (Some(publisher), Some(receiver))
            } else {
                (None, None)
            };
        let capture_policy = CapturePolicy::new(
            chrome_tracker.clone(),
            config.filter.clone(),
            secure_input_probe.clone(),
        );
        let audio_input = audio_lifecycle.map(|lifecycle| {
            Managed::new(AudioInputCollector::new(lifecycle, capture_policy.clone()))
        });
        let content_snapshot = match (
            snapshot_trigger_receiver,
            content_lifecycle,
            secure_input_probe.clone(),
        ) {
            (Some(trigger), Some(lifecycle), Some(_secure_input)) => {
                Some(Managed::new(ContentSnapshotCollector::new(
                    trigger,
                    lifecycle,
                    capture_policy.clone(),
                    chrome_observer.clone(),
                    focus_context.clone(),
                )))
            }
            _ => None,
        };
        let ax = ax_lifecycle.map(|lifecycle| {
            Managed::new(AxCollector::new(
                lifecycle,
                click_receiver,
                authorizations,
                AxCollectorOptions {
                    secure_input_probe: secure_input_probe.clone(),
                    capture_text_content: config.capture.text_content,
                    capture_content_snapshot: config.capture.content_snapshot,
                    filter: config.filter.clone(),
                    capture_policy: capture_policy.clone(),
                    chrome_observer: Some(chrome_observer.clone()),
                    snapshot_trigger_publisher: snapshot_trigger_publisher.clone(),
                    focus_context: focus_context.clone(),
                },
            ))
        });
        let eventtap_mode = match (capture_input, capture_ui) {
            (true, true) => Some(EventTapMode::InputAndClicks {
                capture_text_content: config.capture.text_content,
            }),
            (true, false) => Some(EventTapMode::InputOnly {
                capture_text_content: config.capture.text_content,
            }),
            (false, true) => Some(EventTapMode::ClickOnly),
            (false, false) => None,
        };
        let click_sender = capture_ui.then_some(click_sender);
        let eventtap = eventtap_mode.map(|mode| {
            Managed::new(EventTapCollector::new(
                mode,
                click_sender,
                authorization_publisher,
                snapshot_trigger_publisher,
                secure_input_probe,
                capture_policy.clone(),
                chrome_observer.clone(),
                focus_context.clone(),
            ))
        });
        let chrome = browser_required.then(|| {
            let chrome = Managed::new(ChromeCollector::new(
                chrome_eligibility.clone(),
                focus_context.clone(),
                chrome_observer.clone(),
            ));
            chrome.collector.set_query_targets(browser_targets.clone());
            chrome
        });

        Self {
            workspace,
            ax,
            content_snapshot,
            eventtap,
            chrome,
            audio_input,
            chrome_eligibility,
            browser_targets,
            capture_policy,
            chrome_observer,
            focus_context: focus_context.clone(),
            capture: config.capture.clone(),
            filter: config.filter.clone(),
            _secure_input_monitor: secure_input_monitor,
            retained_collector_health: BTreeMap::new(),
            producer_failures,
            start_errors: BTreeMap::new(),
            eventtap_start_gate: super::supervisor::EventTapStartGate::open(),
            #[cfg(test)]
            secure_input_runtime_override: None,
            #[cfg(test)]
            eventtap_runtime_override: None,
        }
    }

    pub(crate) const fn captures_content_snapshot(&self) -> bool {
        self.capture.content_snapshot
    }

    pub(crate) fn has_eventtap(&self) -> bool {
        self.eventtap.is_some()
    }

    pub(crate) fn filter_differs(&self, filter: &FilterConfig) -> bool {
        self.filter != *filter
    }

    /// Hands the audio input collector the uses the store records as still open, so a
    /// crash never leaves a use open past the next start.
    pub(crate) fn restore_audio_input(&self, open: Vec<App>) {
        if let Some(audio_input) = &self.audio_input {
            audio_input.collector.restore(open);
        }
    }

    pub(crate) fn replace_filter(&mut self, filter: FilterConfig) {
        self.filter.clone_from(&filter);
        let browser_targets = required_browser_targets(&self.capture, &filter);
        let browser_required = !browser_targets.is_empty();
        let browser_targets_changed = browser_targets != self.browser_targets;
        self.capture_policy.replace_filter(filter.clone());
        if browser_targets_changed && self.chrome.is_some() {
            self.remove_chrome_collector();
        }
        if let Some(ax) = &self.ax {
            ax.collector.replace_filter(filter.clone());
        }
        if let Some(content) = self
            .content_snapshot
            .as_mut()
            .filter(|content| content.collector.is_running())
        {
            self.producer_failures.record(
                ProducerFailureOrigin::ContentSnapshotFilter,
                content
                    .collector
                    .filter_replaced()
                    .map_err(|error| error.to_string()),
            );
        }
        self.browser_targets = browser_targets;
        match (browser_required, self.chrome.is_some()) {
            (true, false) => self.add_chrome_collector(),
            (false, true) => {
                self.remove_chrome_collector();
            }
            (true, true) | (false, false) => {}
        }
    }

    fn add_chrome_collector(&mut self) {
        self.chrome = Some(Managed::new(ChromeCollector::new(
            self.chrome_eligibility.clone(),
            self.focus_context.clone(),
            self.chrome_observer.clone(),
        )));
        if let Some(chrome) = &self.chrome {
            chrome
                .collector
                .set_query_targets(self.browser_targets.clone());
        }
    }

    pub(crate) fn required_capabilities(&self) -> BTreeSet<Capability> {
        let mut capabilities = BTreeSet::new();
        extend_capabilities(&mut capabilities, self.workspace.as_ref());
        extend_capabilities(&mut capabilities, self.ax.as_ref());
        extend_capabilities(&mut capabilities, self.content_snapshot.as_ref());
        extend_capabilities(&mut capabilities, self.eventtap.as_ref());
        capabilities.extend(
            self.browser_targets
                .iter()
                .map(|target| target.capability()),
        );
        capabilities
    }

    pub(crate) fn prepare_main_thread(&mut self) -> MainThreadObservers {
        let workspace = self.workspace.as_mut().and_then(|managed| {
            match managed.collector.prepare_main_thread() {
                Ok(observer) => {
                    self.producer_failures
                        .clear(ProducerFailureOrigin::WorkspaceMainThread);
                    Some(observer)
                }
                Err(error) => {
                    self.producer_failures.record(
                        ProducerFailureOrigin::WorkspaceMainThread,
                        Err(error.to_string()),
                    );
                    None
                }
            }
        });
        let input_source = self.eventtap.as_mut().and_then(|managed| {
            match managed.collector.prepare_main_thread() {
                Ok(observer) => {
                    self.producer_failures
                        .clear(ProducerFailureOrigin::EventTapMainThread);
                    observer
                }
                Err(error) => {
                    self.producer_failures.record(
                        ProducerFailureOrigin::EventTapMainThread,
                        Err(error.to_string()),
                    );
                    None
                }
            }
        });
        MainThreadObservers {
            _workspace: workspace,
            _input_source: input_source,
        }
    }

    #[cfg(test)]
    pub(super) fn set_producer_result_for_test(
        &mut self,
        origin: ProducerFailureOrigin,
        result: Result<(), &str>,
    ) {
        // Intentional test seam: zanei-macos owns the concrete producers, so CLI tests inject
        // only their result while exercising the real CollectorSet lifecycle and health path.
        self.producer_failures
            .record(origin, result.map_err(str::to_owned));
    }

    #[cfg(test)]
    pub(super) fn set_secure_input_runtime_for_test(&mut self, enabled: bool) {
        self.secure_input_runtime_override = Some(enabled);
    }

    #[cfg(test)]
    pub(super) fn set_eventtap_runtime_for_test(&mut self, degraded: bool) {
        self.eventtap_runtime_override = Some(degraded);
    }
}

pub(crate) struct MainThreadObservers {
    _workspace: Option<WorkspaceObserver>,
    _input_source: Option<InputSourceObserver>,
}

#[derive(Default)]
pub(crate) struct CollectorHealth {
    pub(crate) dropped: u64,
    pub(crate) degraded: BTreeMap<String, String>,
    pub(crate) collector_failures: BTreeMap<String, u64>,
}

#[derive(Clone)]
pub(crate) struct SourceGate {
    sources: BTreeSet<CaptureSource>,
    content_snapshot: bool,
}

impl SourceGate {
    pub(crate) fn new(sources: &[CaptureSource], content_snapshot: bool) -> Self {
        Self {
            sources: sources.iter().copied().collect(),
            content_snapshot,
        }
    }

    pub(crate) fn allows(&self, event: &RawEvent) -> bool {
        self.allows_type(&event.event_type)
    }

    fn allows_type(&self, event_type: &str) -> bool {
        let source = if event_type.starts_with("app.") {
            Some(CaptureSource::App)
        } else if event_type.starts_with("window.") {
            Some(CaptureSource::Window)
        } else if event_type.starts_with("ui.") {
            Some(CaptureSource::Ui)
        } else if event_type.starts_with("input.") || event_type.starts_with("clipboard.") {
            Some(CaptureSource::Input)
        } else if event_type.starts_with("browser.") {
            Some(CaptureSource::Browser)
        } else if event_type.starts_with("audio_input.") {
            Some(CaptureSource::AudioInput)
        } else if event_type.starts_with("transcript.") {
            Some(CaptureSource::Transcript)
        } else if event_type.starts_with("content.") {
            return self.content_snapshot;
        } else {
            None
        };
        source.is_some_and(|source| self.sources.contains(&source))
    }
}

/// What the store records as started and not stopped: audio input uses, and calls with the app
/// of their `transcript.start`.
pub(crate) fn recorded_open_starts(
    reader: &StoreReader,
    retention_hours: u64,
) -> Result<(Vec<App>, BTreeMap<CallId, App>), StoreError> {
    let types = ["audio_input.*", "transcript.start", "transcript.stop"];
    let filter = QueryFilter {
        types: types.map(str::to_owned).to_vec(),
        ..QueryFilter::default()
    };
    let events = reader.query(&filter, retention_hours)?.events;
    let mut calls = BTreeMap::new();
    for event in &events {
        match &event.data {
            EventData::TranscriptStart(data) => {
                drop(calls.insert(data.call_id.clone(), event.app.clone()))
            }
            EventData::TranscriptStop(data) => drop(calls.remove(&data.call_id)),
            _ => {}
        }
    }
    Ok((recorded_open_uses(&events), calls))
}

fn subscriber(subscribers: &mut Vec<SyncSender<WorkspaceEvent>>) -> Receiver<WorkspaceEvent> {
    let (sender, receiver) = notification_channel();
    subscribers.push(sender);
    receiver
}

fn extend_capabilities<C: Collector>(
    target: &mut BTreeSet<Capability>,
    collector: Option<&Managed<C>>,
) {
    if let Some(collector) = collector {
        target.extend(collector.collector.required_capabilities().iter().copied());
    }
}

pub(crate) fn merge_collector_failures(
    base: &BTreeMap<String, u64>,
    current: &BTreeMap<String, u64>,
) -> BTreeMap<String, u64> {
    let mut merged = base.clone();
    for (collector, failures) in current {
        merged
            .entry(collector.clone())
            .and_modify(|total| *total = total.saturating_add(*failures))
            .or_insert(*failures);
    }
    merged
}

#[cfg(test)]
mod tests;
