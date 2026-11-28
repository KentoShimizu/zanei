use std::{
    collections::{BTreeMap, BTreeSet},
    sync::mpsc::SyncSender,
    time::Instant,
};

use zanei_collector::{Capability, Collector, RawEvent};
use zanei_core::{CapabilityState, DaemonCapabilities};
use zanei_macos::chrome::ChromeCollector;

use super::{
    DaemonError,
    collectors::{
        CollectorSet, ProducerFailureOrigin,
        relay::{Relay, RelayExit},
    },
};

mod health;

#[cfg(test)]
pub(super) use health::add_restart_degradation;
use health::{ChromeHealth, RESTART_STABLE_AFTER, RestartState};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct CollectorCounters {
    pub(super) dropped: u64,
    pub(super) failures: u64,
}

impl CollectorCounters {
    pub(super) fn accumulate(&mut self, counters: Self) {
        self.dropped = self.dropped.saturating_add(counters.dropped);
        self.failures = self.failures.saturating_add(counters.failures);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CollectorKind {
    ContentSnapshot,
    Ax,
    Chrome,
    Workspace,
    EventTap,
    AudioInput,
}

pub(super) const START_ORDER: [CollectorKind; 6] = [
    CollectorKind::ContentSnapshot,
    CollectorKind::Ax,
    CollectorKind::Chrome,
    CollectorKind::AudioInput,
    CollectorKind::Workspace,
    CollectorKind::EventTap,
];

pub(super) const STOP_ORDER: [CollectorKind; 6] = [
    CollectorKind::Workspace,
    CollectorKind::AudioInput,
    CollectorKind::Chrome,
    CollectorKind::Ax,
    CollectorKind::ContentSnapshot,
    CollectorKind::EventTap,
];

impl CollectorSet {
    pub(crate) fn start(&mut self, sender: &SyncSender<RawEvent>) {
        let now = Instant::now();
        // The Secure Input owner starts during CollectorSet construction. Start the
        // trigger consumer before AX and the lifecycle consumers before workspace.
        for collector in START_ORDER {
            match collector {
                CollectorKind::ContentSnapshot => {
                    let was_running = self
                        .content_snapshot
                        .as_ref()
                        .is_some_and(|content| content.running);
                    start_collector(
                        &mut self.content_snapshot,
                        sender,
                        &mut self.start_errors,
                        now,
                    );
                    if !was_running {
                        self.clear_content_filter_failure_after_start();
                    }
                }
                CollectorKind::Ax => {
                    start_collector(&mut self.ax, sender, &mut self.start_errors, now);
                }
                CollectorKind::Chrome => {
                    start_collector(&mut self.chrome, sender, &mut self.start_errors, now);
                }
                CollectorKind::AudioInput => self.start_audio_input(sender, now),
                CollectorKind::Workspace => {
                    if !self
                        .producer_failures
                        .contains(ProducerFailureOrigin::WorkspaceMainThread)
                    {
                        start_collector(&mut self.workspace, sender, &mut self.start_errors, now);
                    }
                }
                CollectorKind::EventTap => self.start_eventtap(sender, now),
            }
        }
    }

    pub(crate) fn start_eventtap(&mut self, sender: &SyncSender<RawEvent>, now: Instant) {
        if self
            .producer_failures
            .contains(ProducerFailureOrigin::EventTapMainThread)
        {
            return;
        }
        start_collector_if_allowed(
            &mut self.eventtap,
            sender,
            &mut self.start_errors,
            now,
            self.eventtap_start_gate,
        );
    }

    pub(crate) fn start_audio_input(&mut self, sender: &SyncSender<RawEvent>, now: Instant) {
        start_collector(&mut self.audio_input, sender, &mut self.start_errors, now);
    }

    /// Stops audio input with the stop of every open use forwarded to the pipeline.
    /// Returns whether it was running.
    pub(crate) fn stop_audio_input(&mut self) -> bool {
        let running = self
            .audio_input
            .as_ref()
            .is_some_and(|audio_input| audio_input.running);
        stop_collector(&mut self.audio_input, StopMode::Drain);
        running
    }

    pub(crate) fn stop(&mut self) {
        self.stop_in_order(StopMode::Drain);
    }

    pub(crate) fn suspend(&mut self) {
        self.stop_in_order(StopMode::Discard);
    }

    pub(super) fn remove_chrome_collector(&mut self) {
        stop_collector(&mut self.chrome, StopMode::Discard);
        if let Some(chrome) = self.chrome.take() {
            let counters = removed_collector_counters(
                CollectorCounters {
                    dropped: chrome.collector.dropped_events(),
                    failures: chrome.collector.degraded_operations(),
                },
                chrome.relay_dropped,
            );
            self.retained_collector_health
                .entry("chrome".to_owned())
                .or_default()
                .accumulate(counters);
        }
        self.start_errors.remove("chrome");
    }

    fn stop_in_order(&mut self, mode: StopMode) {
        for collector in STOP_ORDER {
            match collector {
                CollectorKind::ContentSnapshot => {
                    stop_collector(&mut self.content_snapshot, StopMode::Discard);
                }
                CollectorKind::Ax => stop_collector(&mut self.ax, mode),
                CollectorKind::Chrome => stop_collector(&mut self.chrome, mode),
                CollectorKind::AudioInput => stop_collector(&mut self.audio_input, mode),
                CollectorKind::Workspace => stop_collector(&mut self.workspace, mode),
                CollectorKind::EventTap => stop_collector(&mut self.eventtap, mode),
            }
        }
    }

    pub(crate) fn supervise(
        &mut self,
        sender: &SyncSender<RawEvent>,
        permissions: Option<&DaemonCapabilities>,
        now: Instant,
    ) -> Result<(), DaemonError> {
        // Preserve startup ordering: content consumes AX triggers, AX/content consume
        // workspace lifecycle notifications, and Chrome consumes AX focus transitions.
        let content_was_running = self
            .content_snapshot
            .as_ref()
            .is_some_and(|content| content.running);
        supervise_collector(
            &mut self.content_snapshot,
            sender,
            permissions,
            &mut self.start_errors,
            now,
        )?;
        if !content_was_running {
            self.clear_content_filter_failure_after_start();
        }
        supervise_collector(
            &mut self.ax,
            sender,
            permissions,
            &mut self.start_errors,
            now,
        )?;
        supervise_browser_collector(
            &mut self.chrome,
            &self.browser_targets,
            sender,
            permissions,
            &mut self.start_errors,
            now,
        )?;
        supervise_collector(
            &mut self.audio_input,
            sender,
            permissions,
            &mut self.start_errors,
            now,
        )?;
        if !self
            .producer_failures
            .contains(ProducerFailureOrigin::WorkspaceMainThread)
        {
            supervise_collector(
                &mut self.workspace,
                sender,
                permissions,
                &mut self.start_errors,
                now,
            )?;
        }
        if self.eventtap_start_gate.allows_start()
            && !self
                .producer_failures
                .contains(ProducerFailureOrigin::EventTapMainThread)
        {
            supervise_collector(
                &mut self.eventtap,
                sender,
                permissions,
                &mut self.start_errors,
                now,
            )?;
        }
        Ok(())
    }

    fn clear_content_filter_failure_after_start(&mut self) {
        if self
            .content_snapshot
            .as_ref()
            .is_some_and(|content| content.running)
        {
            self.producer_failures
                .clear(ProducerFailureOrigin::ContentSnapshotFilter);
        }
    }
}

pub(super) fn removed_collector_counters(
    current: CollectorCounters,
    relay_dropped: u64,
) -> CollectorCounters {
    CollectorCounters {
        dropped: current.dropped.saturating_add(relay_dropped),
        failures: current.failures,
    }
}

impl Drop for CollectorSet {
    fn drop(&mut self) {
        self.suspend();
    }
}

pub(super) struct Managed<C> {
    pub(super) collector: C,
    running: bool,
    pub(super) relay: Option<Relay>,
    restart: RestartState,
    started_at: Option<Instant>,
    pub(super) relay_dropped: u64,
    #[cfg(test)]
    chrome_health_override: Option<ChromeHealth>,
}

#[derive(Clone, Copy)]
pub(super) struct EventTapStartGate {
    allowed: bool,
}

impl EventTapStartGate {
    pub(super) const fn open() -> Self {
        Self { allowed: true }
    }

    pub(super) fn defer(&mut self) {
        self.allowed = false;
    }

    pub(super) fn allow(&mut self) {
        self.allowed = true;
    }

    pub(super) const fn allows_start(self) -> bool {
        self.allowed
    }
}

impl<C> Managed<C> {
    pub(super) const fn new(collector: C) -> Self {
        Self {
            collector,
            running: false,
            relay: None,
            restart: RestartState::new(),
            started_at: None,
            relay_dropped: 0,
            #[cfg(test)]
            chrome_health_override: None,
        }
    }

    #[cfg(test)]
    pub(super) const fn restart_degraded_reason(&self) -> Option<&'static str> {
        self.restart.degraded_reason()
    }

    #[cfg(test)]
    pub(super) fn record_started_for_test(&mut self, now: Instant) {
        self.running = true;
        self.started_at = Some(now);
        self.restart = self.restart.started();
    }

    #[cfg(test)]
    pub(super) fn record_unexpected_exit_for_test(&mut self, now: Instant, reason: &'static str) {
        self.restart = self.restart.exited_unexpectedly(now, true, reason);
    }
}

impl Managed<ChromeCollector> {
    fn health(&self) -> ChromeHealth {
        #[cfg(test)]
        if let Some(health) = self.chrome_health_override {
            return health;
        }
        ChromeHealth::new(self.running, self.collector.failure_state())
    }

    #[cfg(test)]
    // Intentional test limit until zanei-macos exposes a real producer injection API.
    pub(super) fn set_health_for_test(
        &mut self,
        running: bool,
        failure_state: zanei_macos::chrome::ChromeFailureState,
    ) {
        self.chrome_health_override = Some(ChromeHealth::new(running, failure_state));
    }
}

pub(super) trait ManagedCollector {
    fn worker_name(&self) -> &str;
    fn worker_capabilities(&self) -> BTreeSet<Capability>;
    fn start_worker(&mut self, sender: SyncSender<RawEvent>) -> Result<(), String>;
    fn stop_worker(&mut self);
}

impl<C: Collector> ManagedCollector for C {
    fn worker_name(&self) -> &str {
        Collector::name(self)
    }

    fn worker_capabilities(&self) -> BTreeSet<Capability> {
        Collector::required_capabilities(self)
            .iter()
            .copied()
            .collect()
    }

    fn start_worker(&mut self, sender: SyncSender<RawEvent>) -> Result<(), String> {
        Collector::start(self, sender).map_err(|error| error.to_string())
    }

    fn stop_worker(&mut self) {
        Collector::stop(self);
    }
}

pub(super) fn start_collector<C: ManagedCollector>(
    managed: &mut Option<Managed<C>>,
    sender: &SyncSender<RawEvent>,
    errors: &mut BTreeMap<String, String>,
    now: Instant,
) {
    let Some(managed) = managed.as_mut() else {
        return;
    };
    start_managed(managed, sender, errors, now, true);
}

pub(super) fn start_collector_if_allowed<C: ManagedCollector>(
    managed: &mut Option<Managed<C>>,
    sender: &SyncSender<RawEvent>,
    errors: &mut BTreeMap<String, String>,
    now: Instant,
    gate: EventTapStartGate,
) {
    if gate.allows_start() {
        start_collector(managed, sender, errors, now);
    }
}

fn start_managed<C: ManagedCollector>(
    managed: &mut Managed<C>,
    sender: &SyncSender<RawEvent>,
    errors: &mut BTreeMap<String, String>,
    now: Instant,
    permissions_granted: bool,
) {
    let name = managed.collector.worker_name().to_owned();
    if managed.running {
        return;
    }
    let (mut relay, collector_sender) = match Relay::spawn(&name, sender.clone()) {
        Ok(relay) => relay,
        Err(error) => {
            errors.insert(name, error.to_string());
            managed.restart = managed.restart.start_failed(now, permissions_granted);
            return;
        }
    };
    match managed.collector.start_worker(collector_sender) {
        Ok(()) => {
            managed.running = true;
            managed.relay = Some(relay);
            managed.started_at = Some(now);
            managed.restart = managed.restart.started();
            errors.remove(&name);
        }
        Err(error) => {
            let _ = relay.stop();
            errors.insert(name, error);
            managed.restart = managed.restart.start_failed(now, permissions_granted);
        }
    }
}

#[derive(Clone, Copy)]
enum StopMode {
    Drain,
    Discard,
}

fn stop_collector<C: ManagedCollector>(managed: &mut Option<Managed<C>>, mode: StopMode) {
    let Some(managed) = managed.as_mut() else {
        return;
    };
    if managed.running {
        managed.collector.stop_worker();
        managed.running = false;
    }
    if let Some(mut relay) = managed.relay.take() {
        let dropped = match mode {
            StopMode::Drain => relay.join().map(|_| 0),
            StopMode::Discard => relay.stop(),
        };
        if let Ok(dropped) = dropped {
            managed.relay_dropped = managed.relay_dropped.saturating_add(dropped);
        }
    }
    managed.started_at = None;
}

pub(super) fn supervise_collector<C: ManagedCollector>(
    managed: &mut Option<Managed<C>>,
    sender: &SyncSender<RawEvent>,
    permissions: Option<&DaemonCapabilities>,
    errors: &mut BTreeMap<String, String>,
    now: Instant,
) -> Result<(), DaemonError> {
    let restart_allowed = managed.as_ref().is_some_and(|managed| {
        let required = managed.collector.worker_capabilities();
        permissions.map_or(required.is_empty(), |capabilities| {
            capabilities_available(&required, capabilities)
        })
    });
    supervise_collector_inner(managed, sender, permissions, errors, now, restart_allowed)
}

pub(super) fn supervise_browser_collector<C: ManagedCollector>(
    managed: &mut Option<Managed<C>>,
    targets: &BTreeSet<zanei_macos::browser_context::BrowserTarget>,
    sender: &SyncSender<RawEvent>,
    permissions: Option<&DaemonCapabilities>,
    errors: &mut BTreeMap<String, String>,
    now: Instant,
) -> Result<(), DaemonError> {
    let restart_allowed = permissions.is_some_and(|capabilities| {
        targets.iter().any(|target| {
            let required = BTreeSet::from([target.capability()]);
            capabilities.ready_for(&required) == Some(true)
        })
    });
    supervise_collector_inner(managed, sender, permissions, errors, now, restart_allowed)
}

fn supervise_collector_inner<C: ManagedCollector>(
    managed: &mut Option<Managed<C>>,
    sender: &SyncSender<RawEvent>,
    permissions: Option<&DaemonCapabilities>,
    errors: &mut BTreeMap<String, String>,
    now: Instant,
    restart_allowed: bool,
) -> Result<(), DaemonError> {
    let Some(managed) = managed.as_mut() else {
        return Ok(());
    };
    let required = managed.collector.worker_capabilities();
    if managed.running && managed.relay.as_ref().is_some_and(Relay::is_finished) {
        managed.collector.stop_worker();
        managed.running = false;
        managed.started_at = None;
        let exit = managed
            .relay
            .as_mut()
            .ok_or(DaemonError::ThreadTerminated {
                thread: "collector relay",
            })?
            .join()?;
        managed.relay = None;
        let reason = match exit {
            RelayExit::SourceClosed => "collector worker terminated unexpectedly",
            RelayExit::PipelineClosed => "collector relay lost the pipeline",
            RelayExit::Stopped { dropped } => {
                managed.relay_dropped = managed.relay_dropped.saturating_add(dropped);
                "collector relay stopped unexpectedly"
            }
        };
        managed.restart = managed
            .restart
            .exited_unexpectedly(now, restart_allowed, reason);
    }

    if managed.running {
        if managed
            .started_at
            .is_some_and(|started_at| now.duration_since(started_at) >= RESTART_STABLE_AFTER)
        {
            managed.restart = managed.restart.stable();
            managed.started_at = None;
        }
        return Ok(());
    }

    if permissions.is_none() && !required.is_empty() {
        return Ok(());
    }

    if managed.restart.ready(now, restart_allowed) {
        start_managed(managed, sender, errors, now, restart_allowed);
    }
    Ok(())
}

fn capabilities_available(
    required: &BTreeSet<Capability>,
    capabilities: &DaemonCapabilities,
) -> bool {
    required
        .iter()
        .all(|capability| capabilities.state(*capability) == CapabilityState::Available)
}
