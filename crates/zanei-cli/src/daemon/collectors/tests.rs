use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use zanei_collector::{Capability, RawEvent};
use zanei_core::{
    CapabilityState, DaemonCapabilities,
    config::{
        CaptureSource, FilterConfig,
        capture_policy::{
            BrowserMode, BrowserPolicy, CapturePolicyConfig, IdePolicy, PolicyAction,
        },
    },
};
use zanei_macos::browser_context::BrowserTarget;
use zanei_macos::{browser_context::required_browser_targets, permission::PermissionStatus};

use super::{
    CollectorSet, Managed, ManagedCollector, SourceGate, start_collector,
    start_collector_if_allowed, supervise_collector,
};
use crate::{
    daemon::{
        permission_worker::PermissionRequestWorker,
        runtime::{configure_eventtap_start_gate, service_permission_request_worker},
        supervisor::{
            CollectorCounters, CollectorKind, EventTapStartGate, START_ORDER, STOP_ORDER,
            removed_collector_counters,
        },
    },
    permissions::PermissionRequestOutcome,
};

#[test]
fn source_gate_maps_support_collector_events_to_configured_families() {
    let gate = SourceGate::new(
        &[
            CaptureSource::Window,
            CaptureSource::Input,
            CaptureSource::Browser,
        ],
        false,
    );

    assert!(!gate.allows_type("app.activate"));
    assert!(gate.allows_type("window.focus"));
    assert!(!gate.allows_type("ui.focus"));
    assert!(gate.allows_type("input.key"));
    assert!(gate.allows_type("clipboard.copy"));
    assert!(gate.allows_type("browser.navigate"));
    assert!(!gate.allows_type("content.snapshot"));
    assert!(!gate.allows_type("audio_input.start"));
    assert!(!gate.allows_type("transcript.segment"));
    assert!(!gate.allows_type("future.event"));

    let audio_input = SourceGate::new(&[CaptureSource::AudioInput], false);
    assert!(audio_input.allows_type("audio_input.start"));
    assert!(audio_input.allows_type("audio_input.stop"));
    assert!(!audio_input.allows_type("app.launch"));

    // Transcription detects calls from audio input without recording its events.
    let transcript = SourceGate::new(&[CaptureSource::Transcript], false);
    assert!(transcript.allows_type("transcript.segment"));
    assert!(!transcript.allows_type("audio_input.start"));
}

#[test]
fn content_snapshot_gate_is_independent_from_capture_sources() {
    let gate = SourceGate::new(&[], true);

    assert!(gate.allows_type("content.snapshot"));
    assert!(!gate.allows_type("window.focus"));
}

#[test]
fn secure_input_monitor_is_created_only_for_an_enabled_consumer() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources.clear();
    config.capture.text_content = false;
    config.capture.content_snapshot = false;
    assert!(CollectorSet::new(&config)._secure_input_monitor.is_none());

    config.capture.text_content = true;
    assert!(
        CollectorSet::new(&config)._secure_input_monitor.is_none(),
        "text opt-in without the input source has no Secure Input consumer"
    );

    config.capture.sources = vec![CaptureSource::Input];
    assert!(CollectorSet::new(&config)._secure_input_monitor.is_some());

    config.capture.sources.clear();
    config.capture.text_content = false;
    config.capture.content_snapshot = true;
    assert!(CollectorSet::new(&config)._secure_input_monitor.is_some());
}

#[test]
fn content_snapshot_collector_and_internal_dependencies_exist_only_when_opted_in() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources.clear();
    let disabled = CollectorSet::new(&config);
    assert!(disabled.content_snapshot.is_none());
    assert!(disabled.ax.is_none());
    assert!(disabled.workspace.is_none());

    config.capture.content_snapshot = true;
    let enabled = CollectorSet::new(&config);
    assert!(enabled.content_snapshot.is_some());
    assert!(enabled.ax.is_some(), "AX produces snapshot triggers");
    assert!(
        enabled.workspace.is_some(),
        "workspace cleans process state"
    );
    assert!(
        !enabled
            .content_snapshot
            .as_ref()
            .expect("content collector")
            .collector
            .is_running(),
        "construction alone does not start zanei-content"
    );
}

#[test]
fn content_snapshot_health_uses_the_stable_component_name() {
    let mut config = zanei_core::config::Config::default();
    config.capture.content_snapshot = true;
    let mut collectors = CollectorSet::new(&config);
    collectors.start_errors.insert(
        "content_snapshot".to_owned(),
        "simulated content worker failure".to_owned(),
    );

    let health = collectors.health();
    assert_eq!(
        health.degraded.get("content_snapshot").map(String::as_str),
        Some("simulated content worker failure")
    );
}

#[test]
fn chrome_health_is_monotonic_across_remove_and_readd() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::Browser];
    let mut collectors = CollectorSet::new(&config);
    collectors.retained_collector_health.insert(
        "chrome".to_owned(),
        CollectorCounters {
            dropped: 2,
            failures: 3,
        },
    );
    collectors
        .chrome
        .as_mut()
        .expect("Chrome collector")
        .relay_dropped = 5;
    let before_remove = collectors.health();

    collectors.remove_chrome_collector();
    let after_remove = collectors.health();
    assert_eq!(after_remove.dropped, before_remove.dropped);
    assert_eq!(
        after_remove.collector_failures.get("chrome"),
        before_remove.collector_failures.get("chrome")
    );

    collectors.add_chrome_collector();
    collectors
        .chrome
        .as_mut()
        .expect("re-added Chrome collector")
        .relay_dropped = 7;
    let after_readd = collectors.health();
    assert_eq!(after_readd.dropped, before_remove.dropped + 7);
    assert_eq!(after_readd.collector_failures.get("chrome"), Some(&3));
}

#[test]
fn removed_collector_counters_fold_current_and_relay_totals() {
    let current = removed_collector_counters(
        CollectorCounters {
            dropped: 5,
            failures: 7,
        },
        11,
    );

    assert_eq!(
        current,
        CollectorCounters {
            dropped: 16,
            failures: 7,
        }
    );
}

#[test]
fn content_worker_lifecycle_order_keeps_trigger_production_outside_its_lifetime() {
    assert_eq!(
        START_ORDER,
        [
            CollectorKind::ContentSnapshot,
            CollectorKind::Ax,
            CollectorKind::Chrome,
            CollectorKind::AudioInput,
            CollectorKind::Workspace,
            CollectorKind::EventTap,
        ]
    );
    let ax_stop = STOP_ORDER
        .iter()
        .position(|collector| *collector == CollectorKind::Ax)
        .expect("AX stop position");
    let content_stop = STOP_ORDER
        .iter()
        .position(|collector| *collector == CollectorKind::ContentSnapshot)
        .expect("content stop position");
    assert!(
        ax_stop < content_stop,
        "AX producer stops before content discard"
    );
}

#[test]
fn source_gate_drops_every_family_when_capture_is_disabled() {
    let gate = SourceGate::new(&[], false);

    for event_type in [
        "app.launch",
        "window.title",
        "ui.value",
        "input.scroll",
        "clipboard.paste",
        "browser.navigate",
    ] {
        assert!(!gate.allows_type(event_type));
    }
}

#[test]
fn ui_only_gate_rejects_input_and_clipboard_events() {
    let gate = SourceGate::new(&[CaptureSource::Ui], false);

    for event_type in ["ui.focus", "ui.click", "ui.value"] {
        assert!(gate.allows_type(event_type));
    }
    for event_type in [
        "input.key",
        "input.scroll",
        "clipboard.copy",
        "clipboard.paste",
    ] {
        assert!(!gate.allows_type(event_type));
    }
}

#[test]
fn audio_input_alone_needs_no_permission_and_keeps_workspace_sleep_notifications() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::AudioInput];
    let collectors = CollectorSet::new(&config);
    let supported = zanei_macos::audio_input::AudioInputCollector::supported();

    assert_eq!(collectors.audio_input.is_some(), supported);
    assert_eq!(collectors.workspace.is_some(), supported);
    assert!(collectors.ax.is_none());
    assert!(collectors.required_capabilities().is_empty());
}

#[test]
fn permissions_come_from_the_concrete_collectors_selected_by_config() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::App];
    assert!(
        CollectorSet::new(&config)
            .required_capabilities()
            .is_empty()
    );

    config.capture.sources = vec![CaptureSource::Ui];
    let collectors = CollectorSet::new(&config);
    assert!(collectors.ax.is_some());
    assert!(collectors.eventtap.is_some());
    assert!(
        !collectors
            .eventtap
            .as_ref()
            .is_some_and(|eventtap| { eventtap.collector.secure_input_enabled() })
    );
    assert_eq!(
        collectors.required_capabilities(),
        [Capability::ReadAccessibilityTree, Capability::ObserveInput]
            .into_iter()
            .collect()
    );

    config.capture.text_content = true;
    let mut collectors = CollectorSet::new(&config);
    assert!(
        collectors
            .eventtap
            .as_mut()
            .expect("ui capture eventtap")
            .collector
            .prepare_main_thread()
            .expect("click-only eventtap preparation")
            .is_none()
    );
    config.capture.text_content = false;

    config.capture.sources = vec![CaptureSource::Ui, CaptureSource::Input];
    let permissions = CollectorSet::new(&config).required_capabilities();
    assert_eq!(
        permissions,
        [Capability::ReadAccessibilityTree, Capability::ObserveInput]
            .into_iter()
            .collect()
    );

    config.capture.sources = vec![CaptureSource::Input];
    let collectors = CollectorSet::new(&config);
    assert!(collectors.ax.is_some());
    assert!(collectors.eventtap.is_some());
    assert_eq!(
        collectors.required_capabilities(),
        [Capability::ReadAccessibilityTree, Capability::ObserveInput]
            .into_iter()
            .collect()
    );

    config.capture.text_content = true;
    let collectors = CollectorSet::new(&config);
    assert!(collectors.workspace.is_some());
    assert!(collectors.chrome.is_some());
    assert_eq!(
        collectors.required_capabilities(),
        [
            Capability::ReadAccessibilityTree,
            Capability::ObserveInput,
            Capability::AutomateBrowser,
        ]
        .into_iter()
        .collect()
    );

    config.capture.text_content = false;
    config.capture.sources = vec![CaptureSource::Browser];
    assert_eq!(
        CollectorSet::new(&config).required_capabilities(),
        [
            Capability::ReadAccessibilityTree,
            Capability::AutomateBrowser,
            Capability::AutomateSafari,
        ]
        .into_iter()
        .collect()
    );
}

#[test]
fn text_content_chrome_automation_permission_matrix() {
    let automation = Capability::AutomateBrowser;
    let mut config = zanei_core::config::Config::default();
    config.capture.text_content = true;

    for (source, expected) in [
        (
            CaptureSource::Window,
            BTreeSet::from([Capability::ReadAccessibilityTree]),
        ),
        (
            CaptureSource::Ui,
            BTreeSet::from([
                Capability::ReadAccessibilityTree,
                Capability::ObserveInput,
                automation,
            ]),
        ),
        (
            CaptureSource::Input,
            BTreeSet::from([
                Capability::ReadAccessibilityTree,
                Capability::ObserveInput,
                automation,
            ]),
        ),
    ] {
        config.capture.sources = vec![source];

        assert_eq!(CollectorSet::new(&config).required_capabilities(), expected);
    }

    config.capture.sources = vec![CaptureSource::Ui];
    config
        .filter
        .text_content
        .exclude_apps
        .push("com.google.Chrome".to_owned());
    assert!(required_browser_targets(&config.capture, &config.filter).is_empty());
    let excluded = CollectorSet::new(&config);
    assert!(excluded.chrome.is_none());
    assert_eq!(
        excluded.required_capabilities(),
        BTreeSet::from([Capability::ReadAccessibilityTree, Capability::ObserveInput])
    );
}

#[test]
fn transcription_alone_runs_the_browser_page_source_it_matches_call_sites_with() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::Transcript];
    let collectors = CollectorSet::new(&config);

    assert!(collectors.chrome.is_some() && collectors.ax.is_some());
    assert_eq!(
        collectors.browser_targets,
        BTreeSet::from([BrowserTarget::Chrome, BrowserTarget::Safari])
    );
}

#[test]
fn content_snapshot_permission_matrix_honors_global_and_scoped_app_rules() {
    let accessibility = Capability::ReadAccessibilityTree;
    let automation = Capability::AutomateBrowser;
    let mut config = zanei_core::config::Config::default();
    config.capture.sources.clear();
    config.capture.content_snapshot = true;

    assert_eq!(
        CollectorSet::new(&config).required_capabilities(),
        BTreeSet::from([accessibility, automation])
    );

    config
        .filter
        .content_snapshot
        .exclude_apps
        .push("com.google.Chrome".to_owned());
    assert_eq!(
        CollectorSet::new(&config).required_capabilities(),
        BTreeSet::from([accessibility])
    );

    config.filter.content_snapshot.exclude_apps.clear();
    config
        .filter
        .exclude_apps
        .push("com.google.Chrome".to_owned());
    assert_eq!(
        CollectorSet::new(&config).required_capabilities(),
        BTreeSet::from([accessibility, Capability::AutomateSafari])
    );
}

#[test]
fn browser_source_keeps_safari_when_global_scope_excludes_chrome() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::Browser];

    for filter in [
        zanei_core::config::FilterConfig {
            exclude_apps: vec!["com.google.Chrome".to_owned()],
            ..zanei_core::config::FilterConfig::default()
        },
        zanei_core::config::FilterConfig {
            include_only_apps: vec!["com.apple.Safari".to_owned()],
            ..zanei_core::config::FilterConfig::default()
        },
    ] {
        config.filter = filter;
        let collectors = CollectorSet::new(&config);

        assert_eq!(
            required_browser_targets(&config.capture, &config.filter),
            BTreeSet::from([BrowserTarget::Safari])
        );
        assert!(collectors.chrome.is_some());
        assert_eq!(
            collectors.required_capabilities(),
            BTreeSet::from([
                Capability::ReadAccessibilityTree,
                Capability::AutomateSafari
            ])
        );
    }
}

#[test]
fn global_filter_reload_reconciles_browser_chrome_topology_without_applescript() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::Browser];
    config.filter.exclude_apps.extend([
        "com.google.Chrome".to_owned(),
        "com.apple.Safari".to_owned(),
    ]);
    let mut collectors = CollectorSet::new(&config);
    assert!(collectors.chrome.is_none());

    let mut admitted = config.filter.clone();
    admitted.exclude_apps.clear();
    collectors.replace_filter(admitted);
    assert!(collectors.chrome.is_some());

    collectors.replace_filter(config.filter);
    assert!(collectors.chrome.is_none());
}

#[test]
fn filter_reload_reconciles_chrome_collector_topology_without_applescript() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources.clear();
    config.capture.content_snapshot = true;
    config
        .filter
        .content_snapshot
        .exclude_apps
        .push("com.google.Chrome".to_owned());
    let mut collectors = CollectorSet::new(&config);
    assert!(required_browser_targets(&config.capture, &config.filter).is_empty());
    assert!(collectors.chrome.is_none());

    let mut admitted = config.filter.clone();
    admitted.content_snapshot.exclude_apps.clear();
    assert!(!required_browser_targets(&config.capture, &admitted).is_empty());
    collectors.replace_filter(admitted);
    assert!(
        collectors.chrome.is_some(),
        "reload creates the managed collector"
    );

    collectors.replace_filter(config.filter.clone());
    assert!(
        collectors.chrome.is_none(),
        "reload stops and drops the collector"
    );
}

#[test]
fn text_scope_reload_starts_chrome_tracking_when_chrome_becomes_allowed() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::Ui];
    config.capture.text_content = true;
    config
        .filter
        .text_content
        .exclude_apps
        .push("com.google.Chrome".to_owned());
    let mut collectors = CollectorSet::new(&config);
    assert!(required_browser_targets(&config.capture, &config.filter).is_empty());
    assert!(collectors.chrome.is_none());

    let mut admitted = config.filter.clone();
    admitted.text_content.exclude_apps.clear();
    assert!(!required_browser_targets(&config.capture, &admitted).is_empty());
    collectors.replace_filter(admitted);
    assert!(collectors.chrome.is_some());
}

#[test]
fn app_owned_browser_targets_follow_topology_and_reload() {
    let mut standalone = zanei_core::config::Config::default();
    standalone.capture.sources = vec![CaptureSource::Browser];
    assert_eq!(
        CollectorSet::new(&standalone).browser_targets,
        BTreeSet::from([BrowserTarget::Chrome, BrowserTarget::Safari])
    );

    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::Browser];
    config.filter = app_owned_filter(BrowserMode::AllSites, &["Google Chrome", "Safari"]);
    let mut collectors = CollectorSet::new(&config);
    assert_eq!(
        collectors.browser_targets,
        BTreeSet::from([BrowserTarget::Chrome, BrowserTarget::Safari])
    );
    assert_eq!(
        collectors.required_capabilities(),
        BTreeSet::from([
            Capability::ReadAccessibilityTree,
            Capability::AutomateBrowser,
            Capability::AutomateSafari,
        ])
    );

    collectors.replace_filter(app_owned_filter(BrowserMode::AllSites, &["Safari"]));
    assert_eq!(
        collectors.browser_targets,
        BTreeSet::from([BrowserTarget::Safari])
    );

    collectors.replace_filter(FilterConfig::default());
    assert_eq!(
        collectors.browser_targets,
        BTreeSet::from([BrowserTarget::Chrome, BrowserTarget::Safari])
    );

    collectors.replace_filter(app_owned_filter(BrowserMode::Off, &["Safari"]));
    assert!(collectors.browser_targets.is_empty());
    assert!(collectors.chrome.is_none());

    config.capture.sources.clear();
    config.filter = app_owned_filter(BrowserMode::AllSites, &["Google Chrome", "Safari"]);
    assert!(CollectorSet::new(&config).browser_targets.is_empty());
    config.capture.sources = vec![CaptureSource::Browser];
    config.filter = app_owned_filter(BrowserMode::AllSites, &["Notes"]);
    assert!(CollectorSet::new(&config).browser_targets.is_empty());
}

#[test]
fn browser_target_change_rebuilds_worker_and_same_targets_keep_it() {
    let mut config = zanei_core::config::Config::default();
    config.capture.sources = vec![CaptureSource::Browser];
    let mut collectors = CollectorSet::new(&config);
    collectors
        .chrome
        .as_mut()
        .expect("standalone Chrome collector")
        .relay_dropped = 7;

    collectors.replace_filter(app_owned_filter(BrowserMode::AllSites, &["Safari"]));
    assert_eq!(
        collectors.browser_targets,
        BTreeSet::from([BrowserTarget::Safari])
    );
    assert_eq!(
        collectors
            .chrome
            .as_ref()
            .expect("rebuilt Safari collector")
            .relay_dropped,
        0
    );
    assert_eq!(collectors.health().dropped, 7);

    collectors
        .chrome
        .as_mut()
        .expect("Safari collector")
        .relay_dropped = 5;
    collectors.replace_filter(app_owned_filter(BrowserMode::Rules, &["Safari"]));
    assert_eq!(
        collectors
            .chrome
            .as_ref()
            .expect("same-target Safari collector")
            .relay_dropped,
        5,
        "same target changes update policy without rebuilding the worker"
    );
}

fn app_owned_filter(mode: BrowserMode, allowed_apps: &[&str]) -> FilterConfig {
    FilterConfig {
        capture_policy: Some(CapturePolicyConfig {
            allowed_apps: Some(allowed_apps.iter().map(|name| (*name).to_owned()).collect()),
            browser: BrowserPolicy {
                mode,
                default_policy: PolicyAction::Allow,
                on_url_unavailable: PolicyAction::Block,
                block_auth: false,
                block_payments: false,
                allow_list: Vec::new(),
                block_list: Vec::new(),
            },
            ide: IdePolicy {
                block_env_files: false,
                on_file_name_unavailable: PolicyAction::Allow,
            },
        }),
        ..FilterConfig::default()
    }
}

mod supervisor_tests;

#[derive(Default)]
struct FakeState {
    sender: Mutex<Option<SyncSender<RawEvent>>>,
    starts: AtomicUsize,
}

impl FakeState {
    fn finish(&self) {
        self.sender.lock().expect("fake sender").take();
    }
}

struct FakeCollector {
    state: Arc<FakeState>,
    required: BTreeSet<Capability>,
    fail_start: bool,
}

impl FakeCollector {
    fn new(state: Arc<FakeState>, required: BTreeSet<Capability>) -> Self {
        Self {
            state,
            required,
            fail_start: false,
        }
    }

    fn failing(state: Arc<FakeState>) -> Self {
        Self {
            state,
            required: BTreeSet::new(),
            fail_start: true,
        }
    }
}

impl ManagedCollector for FakeCollector {
    fn worker_name(&self) -> &str {
        "fake"
    }

    fn worker_capabilities(&self) -> BTreeSet<Capability> {
        self.required.clone()
    }

    fn start_worker(&mut self, sender: SyncSender<RawEvent>) -> Result<(), String> {
        self.state.starts.fetch_add(1, Ordering::Relaxed);
        if self.fail_start {
            return Err("missing permission".to_owned());
        }
        *self.state.sender.lock().expect("fake sender") = Some(sender);
        Ok(())
    }

    fn stop_worker(&mut self) {
        self.state.finish();
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_permission_worker(
    worker: &mut Option<PermissionRequestWorker>,
    gate: &mut EventTapStartGate,
    eventtap: &mut Option<Managed<FakeCollector>>,
    pipeline: &SyncSender<RawEvent>,
    errors: &mut BTreeMap<String, String>,
    degraded: &mut BTreeMap<String, String>,
    start_now: bool,
) {
    for _ in 0..1_000 {
        service_permission_request_worker(worker, degraded, start_now, |start_now| {
            gate.allow();
            if start_now {
                start_collector_if_allowed(eventtap, pipeline, errors, Instant::now(), *gate);
            }
        });
        if worker.is_none() {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("permission worker did not complete");
}

fn wait_for_relay(managed: &Option<Managed<FakeCollector>>) {
    for _ in 0..100 {
        if managed
            .as_ref()
            .and_then(|managed| managed.relay.as_ref())
            .is_some_and(super::Relay::is_finished)
        {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("collector relay did not finish");
}

fn granted_permissions() -> DaemonCapabilities {
    DaemonCapabilities::new(
        BTreeSet::new(),
        CapabilityState::Available,
        CapabilityState::Available,
        CapabilityState::Available,
    )
}

fn denied_permissions() -> DaemonCapabilities {
    DaemonCapabilities::new(
        BTreeSet::new(),
        CapabilityState::ActionRequired,
        CapabilityState::Available,
        CapabilityState::Available,
    )
}
