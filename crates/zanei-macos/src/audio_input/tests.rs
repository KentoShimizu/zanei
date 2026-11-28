use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::Duration,
};

use zanei_collector::RawEvent;
use zanei_core::schema::{App, EmptyData, Event, EventData, Redaction, Window};

use super::{AudioInputSystem, InputProcess, OpenUses, Output, attribute, recorded_open_uses, run};
use crate::workspace::{ApplicationActivationPolicy, ApplicationInfo, WorkspaceEvent};

const ZOOM: i64 = 10;
const CHROME: i64 = 20;
const CHROME_HELPER: i64 = 21;
const CHROME_OTHER_HELPER: i64 = 22;
const SLACK: i64 = 30;
const SPEECH: i64 = 40;

enum Step {
    Input(Vec<InputProcess>),
    Lifecycle(WorkspaceEvent),
}

struct FakeSystem {
    steps: VecDeque<Step>,
    current: Vec<InputProcess>,
    lifecycle: SyncSender<WorkspaceEvent>,
    stop: Arc<AtomicBool>,
    events: Receiver<RawEvent>,
    batches: Vec<Vec<String>>,
}

impl FakeSystem {
    fn drain(&mut self) {
        self.batches
            .push(self.events.try_iter().map(describe).collect());
    }
}

impl AudioInputSystem for FakeSystem {
    fn wait_for_change(&mut self, _timeout: Duration) -> bool {
        self.drain();
        match self.steps.pop_front() {
            Some(Step::Input(processes)) => {
                self.current = processes;
                true
            }
            Some(Step::Lifecycle(event)) => {
                self.lifecycle.send(event).expect("lifecycle queue");
                false
            }
            None => {
                self.stop.store(true, Ordering::Release);
                false
            }
        }
    }

    fn input_processes(&self) -> Option<Vec<InputProcess>> {
        Some(self.current.clone())
    }

    fn running_applications(&self) -> Vec<ApplicationInfo> {
        running_apps()
    }

    fn executable(&self, pid: i64) -> Option<PathBuf> {
        executable(pid)
    }

    fn front_window(&self, pid: i64) -> Option<Window> {
        (pid == CHROME).then(|| Window {
            title: Some("Meet - Weekly".to_owned()),
            id: Some(7),
        })
    }
}

fn running_apps() -> Vec<ApplicationInfo> {
    [
        (ZOOM, "zoom.us", "us.zoom.xos"),
        (CHROME, "Google Chrome", "com.google.Chrome"),
        (SLACK, "Slack", "com.tinyspeck.slackmacgap"),
    ]
    .into_iter()
    .map(|(pid, name, bundle_id)| ApplicationInfo {
        name: name.to_owned(),
        bundle_id: Some(bundle_id.to_owned()),
        pid,
        activation_policy: ApplicationActivationPolicy::Regular,
    })
    .collect()
}

fn executable(pid: i64) -> Option<PathBuf> {
    let path = match pid {
        ZOOM => "/Applications/zoom.us.app/Contents/MacOS/zoom.us",
        CHROME => "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        CHROME_HELPER | CHROME_OTHER_HELPER => {
            "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework\
             /Versions/1/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"
        }
        SLACK => "/Applications/Slack.app/Contents/MacOS/Slack",
        SPEECH => "/System/Library/PrivateFrameworks/CoreSpeech.framework/corespeechd",
        _ => return None,
    };
    Some(PathBuf::from(path))
}

fn process(pid: i64, responsible_pid: Option<i64>) -> InputProcess {
    InputProcess {
        pid,
        bundle_id: None,
        responsible_pid,
    }
}

fn describe(event: RawEvent) -> String {
    let title = event.window.and_then(|window| window.title);
    match title {
        Some(title) => format!("{} {} [{title}]", event.event_type, event.app.name),
        None => format!("{} {}", event.event_type, event.app.name),
    }
}

/// Runs the collector loop over `steps` and returns the events written before each step
/// and, last, those written when the loop stopped.
fn run_steps(initial: Vec<InputProcess>, steps: Vec<Step>, uses: OpenUses) -> Vec<Vec<String>> {
    let (sender, events) = sync_channel(64);
    let (lifecycle_sender, lifecycle) = sync_channel(8);
    let stop = Arc::new(AtomicBool::new(false));
    let mut system = FakeSystem {
        steps: steps.into(),
        current: initial,
        lifecycle: lifecycle_sender,
        stop: Arc::clone(&stop),
        events,
        batches: Vec::new(),
    };
    let dropped = AtomicU64::new(0);
    let output = Output {
        sender: &sender,
        dropped: &dropped,
    };
    run(&mut system, &lifecycle, &stop, &Mutex::new(uses), &output);
    system.drain();
    assert_eq!(dropped.load(Ordering::Relaxed), 0);
    system.batches
}

#[test]
fn starts_and_stops_alternate_per_app() {
    let batches = run_steps(
        vec![process(ZOOM, Some(ZOOM))],
        vec![
            Step::Input(vec![
                process(ZOOM, Some(ZOOM)),
                process(CHROME_HELPER, Some(CHROME)),
                process(CHROME_OTHER_HELPER, Some(CHROME)),
            ]),
            Step::Input(vec![process(CHROME_HELPER, Some(CHROME))]),
            Step::Input(vec![process(CHROME_OTHER_HELPER, Some(CHROME))]),
            Step::Input(Vec::new()),
            Step::Input(vec![process(ZOOM, Some(ZOOM))]),
        ],
        OpenUses::default(),
    );

    assert_eq!(
        batches,
        [
            vec!["audio_input.start zoom.us"],
            vec!["audio_input.start Google Chrome [Meet - Weekly]"],
            vec!["audio_input.stop zoom.us"],
            vec![],
            vec!["audio_input.stop Google Chrome"],
            vec!["audio_input.start zoom.us"],
            vec!["audio_input.stop zoom.us"],
        ]
    );
}

#[test]
fn sleep_closes_every_use_and_wake_reopens_the_ones_still_running() {
    let batches = run_steps(
        vec![process(ZOOM, Some(ZOOM))],
        vec![
            Step::Lifecycle(WorkspaceEvent::WillSleep),
            // Input still running on the way to sleep is not a new use.
            Step::Input(vec![process(ZOOM, Some(ZOOM)), process(SLACK, Some(SLACK))]),
            Step::Lifecycle(WorkspaceEvent::DidWake),
        ],
        OpenUses::default(),
    );

    assert_eq!(
        batches,
        [
            vec!["audio_input.start zoom.us"],
            vec!["audio_input.stop zoom.us"],
            vec![],
            vec!["audio_input.start Slack", "audio_input.start zoom.us"],
            vec!["audio_input.stop Slack", "audio_input.stop zoom.us"],
        ]
    );
}

#[test]
fn uses_the_store_left_open_are_closed_or_kept_on_start() {
    let event = |name: &str, bundle_id: &str, data: fn(EmptyData) -> EventData| Event {
        version: 5,
        id: String::new(),
        ts: String::new(),
        mono_ns: 0,
        source: "macos.coreaudio".to_owned(),
        event_type: data(EmptyData {}).event_type().to_owned(),
        app: App {
            name: name.to_owned(),
            bundle_id: Some(bundle_id.to_owned()),
            pid: Some(1),
        },
        window: None,
        element: None,
        data: data(EmptyData {}),
        redaction: Redaction {
            applied: false,
            rules: Vec::new(),
        },
    };
    let (start, stop) = (EventData::AudioInputStart, EventData::AudioInputStop);
    // A crash left Zoom and Teams open; Slack's use was closed.
    let recorded = [
        event("zoom.us", "us.zoom.xos", start),
        event("Microsoft Teams", "com.microsoft.teams2", start),
        event("Slack", "com.tinyspeck.slackmacgap", start),
        event("Slack", "com.tinyspeck.slackmacgap", stop),
    ];
    let uses = OpenUses::from_apps(recorded_open_uses(&recorded));

    let batches = run_steps(
        vec![
            process(ZOOM, Some(ZOOM)),
            process(CHROME_HELPER, Some(CHROME)),
        ],
        Vec::new(),
        uses,
    );

    assert_eq!(
        batches,
        [
            vec![
                "audio_input.stop Microsoft Teams",
                "audio_input.start Google Chrome [Meet - Weekly]",
            ],
            vec!["audio_input.stop Google Chrome", "audio_input.stop zoom.us"],
        ]
    );
}

#[test]
fn input_is_attributed_to_the_app_that_owns_the_process() {
    let apps = running_apps();
    let app = |process: InputProcess| {
        let app = attribute(&process, &apps, executable).expect("attributed");
        format!("{} {:?} {:?}", app.name, app.bundle_id, app.pid)
    };
    let chrome = r#"Google Chrome Some("com.google.Chrome") Some(20)"#;
    let speech = InputProcess {
        pid: SPEECH,
        bundle_id: Some("com.apple.CoreSpeech".to_owned()),
        responsible_pid: Some(SPEECH),
    };

    assert_eq!(app(process(CHROME_HELPER, Some(CHROME))), chrome);
    // Without a responsible process, the helper's outermost bundle is the browser's.
    assert_eq!(app(process(CHROME_HELPER, None)), chrome);
    // A process outside any app keeps its executable name and CoreAudio identifier.
    assert_eq!(
        app(speech),
        r#"corespeechd Some("com.apple.CoreSpeech") Some(40)"#
    );
}
