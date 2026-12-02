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
use zanei_core::schema::{App, CaptureContext, EmptyData, Event, EventData, Redaction, Window};

use super::{
    AudioInputSystem, InputProcess, OpenUses, Output, State, Wake, attribute, lock,
    recorded_open_uses, run,
};
use crate::workspace::{ApplicationActivationPolicy, ApplicationInfo, WorkspaceEvent};

const ZOOM: i64 = 10;
const CHROME: i64 = 20;
const CHROME_HELPER: i64 = 21;
const CHROME_OTHER_HELPER: i64 = 22;
const SLACK: i64 = 30;
const SPEECH: i64 = 40;
const TRANSCRIPTION_HELPER: i64 = 50;
const MEET: &str = "https://meet.google.com/abc-defg-hij";

enum Step {
    /// A change notification with the processes using input after it.
    Input(Vec<InputProcess>),
    /// The processes changed without a notification; the periodic check comes.
    Reconcile(Vec<InputProcess>),
    /// The audio service restarted; reinstalling listeners gives `listen`.
    Restart(Vec<InputProcess>, Result<(), String>),
    /// Chrome's focused window as read from now on, before the periodic check.
    ChromeWindow(Option<Window>, Vec<InputProcess>),
    Lifecycle(WorkspaceEvent),
}

struct FakeSystem {
    steps: VecDeque<Step>,
    current: Vec<InputProcess>,
    listen: Result<(), String>,
    chrome_window: Option<Window>,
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
    /// A scripted failure happens once; the next install succeeds.
    fn listen(&mut self) -> Result<(), String> {
        std::mem::replace(&mut self.listen, Ok(()))
    }

    fn wait(&mut self, _timeout: Duration) -> Wake {
        self.drain();
        match self.steps.pop_front() {
            Some(Step::Input(processes)) => {
                self.current = processes;
                Wake::Changed
            }
            Some(Step::Reconcile(processes)) => {
                self.current = processes;
                Wake::Reconcile
            }
            Some(Step::Restart(processes, listen)) => {
                self.current = processes;
                self.listen = listen;
                Wake::ServiceRestarted
            }
            Some(Step::ChromeWindow(window, processes)) => {
                self.chrome_window = window;
                self.current = processes;
                Wake::Reconcile
            }
            Some(Step::Lifecycle(event)) => {
                self.lifecycle.send(event).expect("lifecycle queue");
                Wake::Quiet
            }
            None => {
                self.stop.store(true, Ordering::Release);
                Wake::Quiet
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

    fn focused_window(&self, pid: i64) -> Option<Window> {
        (pid == CHROME)
            .then(|| self.chrome_window.clone())
            .flatten()
    }

    /// The capture policy denies the speech process; Chrome shows the meeting.
    fn capture_context(&self, app: &App, _window: Option<&Window>) -> Option<CaptureContext> {
        (app.pid != Some(SPEECH)).then(|| CaptureContext {
            url: (app.pid == Some(CHROME)).then(|| MEET.into()),
            surface: None,
        })
    }
}

fn meet_window() -> Window {
    Window {
        title: Some("Meet - Weekly".to_owned()),
        id: Some(7),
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
        parent_pid: Some(1),
    }
}

fn describe(event: RawEvent) -> String {
    let mut line = format!("{} {}", event.event_type, event.app.name);
    if let Some(title) = event.window.and_then(|window| window.title) {
        line.push_str(&format!(" [{title}]"));
    }
    if let Some(url) = event.capture_context.url {
        line.push_str(&format!(" <{url}>"));
    }
    line
}

fn state(uses: OpenUses) -> State {
    State {
        uses: Mutex::new(uses),
        degraded: Mutex::new(None),
    }
}

/// Runs the collector loop over `steps` and returns the events written before each step
/// and, last, those written when the loop stopped. `queue` bounds the events in flight.
fn run_on(
    initial: Vec<InputProcess>,
    steps: Vec<Step>,
    state: &State,
    queue: usize,
) -> Vec<Vec<String>> {
    let (sender, events) = sync_channel(queue);
    let (lifecycle_sender, lifecycle) = sync_channel(8);
    let stop = Arc::new(AtomicBool::new(false));
    let mut system = FakeSystem {
        steps: steps.into(),
        current: initial,
        listen: Ok(()),
        chrome_window: Some(meet_window()),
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
    run(&mut system, &lifecycle, &stop, state, &output);
    system.drain();
    system.batches
}

fn run_steps(initial: Vec<InputProcess>, steps: Vec<Step>, uses: OpenUses) -> Vec<Vec<String>> {
    run_on(initial, steps, &state(uses), 64)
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
            vec![
                "audio_input.start Google Chrome [Meet - Weekly] <https://meet.google.com/abc-defg-hij>"
            ],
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
                "audio_input.start Google Chrome [Meet - Weekly] <https://meet.google.com/abc-defg-hij>",
            ],
            vec!["audio_input.stop Google Chrome", "audio_input.stop zoom.us"],
        ]
    );
}

#[test]
fn events_that_did_not_fit_the_queue_are_written_later_not_lost() {
    let state = state(OpenUses::default());
    let in_use = || {
        vec![
            process(ZOOM, Some(ZOOM)),
            process(CHROME_HELPER, Some(CHROME)),
        ]
    };

    // One slot: Chrome's start fits, Zoom's does not and is written by the reconciliation.
    // On exit only one stop fits; Zoom's use stays open instead of vanishing.
    let batches = run_on(in_use(), vec![Step::Reconcile(in_use())], &state, 1);
    assert_eq!(
        batches,
        [
            vec![
                "audio_input.start Google Chrome [Meet - Weekly] <https://meet.google.com/abc-defg-hij>"
            ],
            vec!["audio_input.start zoom.us"],
            vec!["audio_input.stop Google Chrome"],
        ]
    );

    // The next start closes it.
    let batches = run_on(Vec::new(), Vec::new(), &state, 1);
    assert_eq!(batches, [vec!["audio_input.stop zoom.us"], vec![]]);
}

#[test]
fn a_restart_of_the_audio_service_reinstalls_listeners_and_reconciles() {
    let state = state(OpenUses::default());
    let failed = Err("CoreAudio rejected a change listener (status 1)".to_owned());

    let batches = run_on(
        vec![process(ZOOM, Some(ZOOM))],
        vec![
            // Zoom stopped while the service restarted; no change notification came.
            Step::Restart(Vec::new(), failed),
            Step::Reconcile(vec![process(SLACK, Some(SLACK))]),
        ],
        &state,
        64,
    );

    assert_eq!(batches[1], ["audio_input.stop zoom.us"]);
    assert_eq!(batches[2], ["audio_input.start Slack"]);
    // The periodic reconciliation retried the failed reinstall and cleared the report.
    assert_eq!(lock(&state.degraded).clone(), None);
}

#[test]
fn a_failed_listener_install_is_reported_as_degraded() {
    let state = state(OpenUses::default());
    let failed = Err("CoreAudio rejected a change listener (status 1)".to_owned());

    run_on(
        Vec::new(),
        vec![Step::Restart(Vec::new(), failed)],
        &state,
        64,
    );

    let degraded = lock(&state.degraded).clone().expect("degraded");
    assert!(degraded.starts_with("CoreAudio rejected a change listener"));
}

#[test]
fn a_use_the_capture_policy_denies_writes_no_start() {
    let speech = || InputProcess {
        pid: SPEECH,
        bundle_id: Some("com.apple.CoreSpeech".to_owned()),
        responsible_pid: Some(SPEECH),
        parent_pid: Some(1),
    };

    let batches = run_steps(
        vec![speech()],
        vec![
            Step::Reconcile(vec![speech()]),
            Step::Input(vec![speech(), process(ZOOM, Some(ZOOM))]),
        ],
        OpenUses::default(),
    );

    // No start, and no retry on later checks. The stop still leaves; the pipeline drops it
    // because it admitted no start for the use.
    assert_eq!(
        batches,
        [
            vec![],
            vec![],
            vec!["audio_input.start zoom.us"],
            vec!["audio_input.stop corespeechd", "audio_input.stop zoom.us"],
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
        parent_pid: Some(1),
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

#[test]
fn the_recorders_own_children_are_no_use() {
    // The transcription helper, which macOS holds the app that started the recorder (here
    // Slack) responsible for.
    let helper = InputProcess {
        parent_pid: Some(i64::from(std::process::id())),
        ..process(TRANSCRIPTION_HELPER, Some(SLACK))
    };

    let batches = run_steps(
        vec![helper.clone()],
        vec![Step::Input(vec![helper, process(ZOOM, Some(ZOOM))])],
        OpenUses::default(),
    );

    assert_eq!(
        batches,
        [
            vec![],
            vec!["audio_input.start zoom.us"],
            vec!["audio_input.stop zoom.us"],
        ]
    );
}

#[test]
fn a_browser_use_waits_until_its_window_is_identified() {
    let in_use = || {
        vec![
            process(CHROME_HELPER, Some(CHROME)),
            process(SLACK, Some(SLACK)),
        ]
    };

    let batches = run_steps(
        Vec::new(),
        vec![
            // The read failed or the app reports no focused window.
            Step::ChromeWindow(None, in_use()),
            // A window that is not in the on-screen list has a title but no id.
            Step::ChromeWindow(
                Some(Window {
                    id: None,
                    ..meet_window()
                }),
                in_use(),
            ),
            Step::ChromeWindow(Some(meet_window()), in_use()),
        ],
        OpenUses::default(),
    );

    // Slack starts without a window. Chrome's use is judged by its window's page, so it
    // writes nothing until the window is identified, and is then judged and recorded.
    assert_eq!(
        batches,
        [
            vec![],
            vec!["audio_input.start Slack"],
            vec![],
            vec![
                "audio_input.start Google Chrome [Meet - Weekly] <https://meet.google.com/abc-defg-hij>"
            ],
            vec!["audio_input.stop Google Chrome", "audio_input.stop Slack"],
        ]
    );
}
