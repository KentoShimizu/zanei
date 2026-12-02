//! Which apps use audio input, from CoreAudio's per-process objects.
//!
//! The collector records the fact only: `audio_input.start` when an app begins running
//! audio input and `audio_input.stop` when it ends. It never opens a device. Starts and
//! stops alternate per app: an orderly end of recording (stop, pause, sleep) closes every
//! open use, a start of recording opens one for each app already using input, and uses
//! the store still records as open (after a crash) are reconciled on the next start.
//! A use changes only once its event was handed on, so an event that could not be sent
//! is written by a later reconciliation instead of leaving a start or a stop missing.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use zanei_collector::{Capability, Collector, CollectorError, RawEvent};
use zanei_core::{
    privacy::UseKey,
    schema::{App, CaptureContext, EmptyData, Event, EventData, Window},
};

use crate::{
    CapturePolicy,
    browser_context::BrowserTarget,
    ffi::{audio_process, ax, workspace::running_applications},
    workspace::{ApplicationInfo, WorkspaceEvent},
};

const SOURCE: &str = "macos.coreaudio";
const RUN_LOOP_SLICE: Duration = Duration::from_millis(100);
// Design limit: a lost change notification is corrected within this interval; listeners
// make ordinary changes immediate, so shorten it only if a slower correction is observed.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const CLOSE_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const CLOSE_ATTEMPTS: usize = 100;
const CHANGE_QUEUE_CAPACITY: usize = 1;
const NO_CAPABILITIES: [Capability; 0] = [];

pub struct AudioInputCollector {
    lifecycle: Arc<Mutex<Receiver<WorkspaceEvent>>>,
    policy: CapturePolicy,
    state: Arc<State>,
    worker: Option<Worker>,
    dropped_events: Arc<AtomicU64>,
}

struct Worker {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl AudioInputCollector {
    /// `lifecycle` carries workspace sleep and wake notifications; `policy` supplies the
    /// page a browser shows when it starts using input, as for other collectors' events.
    #[must_use]
    pub fn new(lifecycle: Receiver<WorkspaceEvent>, policy: CapturePolicy) -> Self {
        Self {
            lifecycle: Arc::new(Mutex::new(lifecycle)),
            policy,
            state: Arc::default(),
            worker: None,
            dropped_events: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Whether this macOS reports which process uses audio input (macOS 14 or later).
    #[must_use]
    pub fn supported() -> bool {
        audio_process::process_objects_supported()
    }

    /// Adopts the uses the store records as open, so that the next start closes the ones
    /// that ended while nothing was recording instead of leaving them open.
    pub fn restore(&self, open: Vec<App>) {
        *lock(&self.state.uses) = OpenUses::from_apps(open);
    }

    /// Why changes are noticed only by the periodic reconciliation, while that lasts.
    #[must_use]
    pub fn degraded_reason(&self) -> Option<String> {
        lock(&self.state.degraded).clone()
    }

    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }
}

impl Collector for AudioInputCollector {
    fn name(&self) -> &str {
        "audio_input"
    }

    fn required_capabilities(&self) -> &[Capability] {
        &NO_CAPABILITIES
    }

    fn start(&mut self, sender: SyncSender<RawEvent>) -> Result<(), CollectorError> {
        if self.worker.is_some() {
            return Err(CollectorError::AlreadyRunning {
                collector: self.name().to_owned(),
            });
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let lifecycle = Arc::clone(&self.lifecycle);
        let state = Arc::clone(&self.state);
        let dropped = Arc::clone(&self.dropped_events);
        let policy = self.policy.clone();
        let handle = thread::Builder::new()
            .name("zanei-audio-input".to_owned())
            .spawn(move || {
                let mut system = NativeAudioInput::new(policy);
                let output = Output {
                    sender: &sender,
                    dropped: &dropped,
                };
                run(
                    &mut system,
                    &lock(&lifecycle),
                    &thread_stop,
                    &state,
                    &output,
                );
            })
            .map_err(|error| CollectorError::Start {
                collector: self.name().to_owned(),
                message: error.to_string(),
            })?;
        self.worker = Some(Worker { stop, handle });
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop.store(true, Ordering::Release);
            let _ = worker.handle.join();
        }
    }
}

impl Drop for AudioInputCollector {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The apps the store records as using audio input: those whose latest
/// `audio_input` event, in store order, is a start.
#[must_use]
pub fn recorded_open_uses<'a>(events: impl IntoIterator<Item = &'a Event>) -> Vec<App> {
    let mut open = BTreeMap::new();
    for event in events {
        match event.data {
            EventData::AudioInputStart(_) => {
                open.insert(UseKey::of(&event.app), event.app.clone());
            }
            EventData::AudioInputStop(_) => {
                open.remove(&UseKey::of(&event.app));
            }
            _ => {}
        }
    }
    open.into_values().collect()
}

/// One process the HAL reports as running audio input.
#[derive(Clone, Debug, Eq, PartialEq)]
struct InputProcess {
    pid: i64,
    bundle_id: Option<String>,
    responsible_pid: Option<i64>,
    parent_pid: Option<i64>,
}

/// Accessibility did not answer which window an app is on.
#[derive(Debug)]
struct WindowUnread;

/// What ended a wait for changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Wake {
    Quiet,
    Changed,
    /// Time to reread the processes even without a notification.
    Reconcile,
    /// The audio service restarted and dropped every listener.
    ServiceRestarted,
}

trait AudioInputSystem {
    /// Installs the change listeners afresh, replacing any earlier ones.
    fn listen(&mut self) -> Result<(), String>;
    fn wait(&mut self, timeout: Duration) -> Wake;
    /// The processes running audio input, or `None` when CoreAudio did not answer.
    fn input_processes(&self) -> Option<Vec<InputProcess>>;
    fn running_applications(&self) -> Vec<ApplicationInfo>;
    fn executable(&self, pid: i64) -> Option<PathBuf>;
    /// The window the app reports as focused, the one its pages are registered under;
    /// `Ok(None)` when it reports none.
    fn focused_window(&self, pid: i64) -> Result<Option<Window>, WindowUnread>;
    /// The page a browser window shows, for site rules, or `None` when the capture policy
    /// denies recording this use.
    fn capture_context(&self, app: &App, window: Option<&Window>) -> Option<CaptureContext>;
}

struct NativeAudioInput {
    sender: SyncSender<()>,
    changes: Receiver<()>,
    restarted: Arc<AtomicBool>,
    listeners: Option<audio_process::ProcessListeners>,
    last_reconcile: Instant,
    policy: CapturePolicy,
}

impl NativeAudioInput {
    fn new(policy: CapturePolicy) -> Self {
        let (sender, changes) = sync_channel(CHANGE_QUEUE_CAPACITY);
        Self {
            sender,
            changes,
            restarted: Arc::default(),
            listeners: None,
            last_reconcile: Instant::now(),
            policy,
        }
    }
}

impl AudioInputSystem for NativeAudioInput {
    fn listen(&mut self) -> Result<(), String> {
        self.listeners = None;
        self.restarted.store(false, Ordering::Release);
        self.listeners = Some(audio_process::ProcessListeners::new(
            audio_process::Wakeup {
                changes: self.sender.clone(),
                restarted: Arc::clone(&self.restarted),
            },
        )?);
        Ok(())
    }

    fn wait(&mut self, timeout: Duration) -> Wake {
        let wake = match self.changes.recv_timeout(timeout) {
            Ok(()) if self.restarted.swap(false, Ordering::AcqRel) => Wake::ServiceRestarted,
            Ok(()) => Wake::Changed,
            Err(_) if self.last_reconcile.elapsed() >= RECONCILE_INTERVAL => Wake::Reconcile,
            Err(_) => return Wake::Quiet,
        };
        self.last_reconcile = Instant::now();
        if let Some(listeners) = &mut self.listeners {
            // A new process may hold input next; watch it before the snapshot.
            listeners.watch_new_processes();
        }
        wake
    }

    fn input_processes(&self) -> Option<Vec<InputProcess>> {
        let processes = audio_process::input_processes()?
            .into_iter()
            .map(|process| InputProcess {
                pid: i64::from(process.pid),
                bundle_id: process.bundle_id,
                responsible_pid: audio_process::responsible_pid(process.pid).map(i64::from),
                parent_pid: audio_process::parent_pid(process.pid).map(i64::from),
            });
        Some(processes.collect())
    }

    fn running_applications(&self) -> Vec<ApplicationInfo> {
        running_applications()
            .into_iter()
            .map(ApplicationInfo::from)
            .collect()
    }

    fn executable(&self, pid: i64) -> Option<PathBuf> {
        audio_process::executable_path(i32::try_from(pid).ok()?)
    }

    fn focused_window(&self, pid: i64) -> Result<Option<Window>, WindowUnread> {
        let Ok(pid) = i32::try_from(pid) else {
            return Ok(None);
        };
        match ax::focused_window(pid) {
            Ok(window) => Ok(window.map(|window| Window {
                title: window.title,
                id: window.id,
            })),
            Err(error) => {
                crate::trace::trace!(
                    "component=audio_input phase=focused_window action=error pid={} operation={} code={}",
                    pid,
                    error.operation(),
                    error.code()
                );
                Err(WindowUnread)
            }
        }
    }

    fn capture_context(&self, app: &App, window: Option<&Window>) -> Option<CaptureContext> {
        self.policy.use_context(
            app,
            window.and_then(|window| window.id),
            window.and_then(|window| window.title.as_deref()),
        )
    }
}

struct Output<'a> {
    sender: &'a SyncSender<RawEvent>,
    dropped: &'a AtomicU64,
}

impl Output<'_> {
    fn send(
        &self,
        data: EventData,
        app: App,
        window: Option<Window>,
        capture_context: CaptureContext,
    ) -> Result<(), Unsent> {
        let sent = self.sender.try_send(RawEvent {
            observed_at: None,
            source: SOURCE.to_owned(),
            event_type: data.event_type().to_owned(),
            app,
            window,
            element: None,
            data,
            capture_context,
        });
        sent.map_err(|error| match error {
            TrySendError::Full(_) => Unsent::Full,
            TrySendError::Disconnected(_) => Unsent::Disconnected,
        })
    }

    fn stop(&self, app: App) -> Result<(), Unsent> {
        self.send(
            EventData::AudioInputStop(EmptyData {}),
            app,
            None,
            Default::default(),
        )
    }
}

enum Unsent {
    Full,
    Disconnected,
}

/// What the worker shares with its collector across restarts.
#[derive(Default)]
struct State {
    uses: Mutex<OpenUses>,
    degraded: Mutex<Option<String>>,
}

impl State {
    fn listening(&self, result: &Result<(), String>) {
        *lock(&self.degraded) = result.as_ref().err().map(|reason| {
            format!(
                "{reason}; changes in microphone use are noticed within {} seconds",
                RECONCILE_INTERVAL.as_secs()
            )
        });
    }
}

fn run(
    system: &mut impl AudioInputSystem,
    lifecycle: &Receiver<WorkspaceEvent>,
    stop: &AtomicBool,
    state: &State,
    output: &Output<'_>,
) {
    // Notifications from before this start describe a sleep that is already over.
    lifecycle.try_iter().for_each(drop);
    let mut listening = system.listen();
    state.listening(&listening);
    record_current(system, &state.uses, output);
    let mut asleep = false;
    while !stop.load(Ordering::Acquire) {
        let wake = system.wait(RUN_LOOP_SLICE);
        let mut changed = wake != Wake::Quiet;
        if wake == Wake::ServiceRestarted || wake == Wake::Reconcile && listening.is_err() {
            listening = system.listen();
            state.listening(&listening);
        }
        for event in lifecycle.try_iter() {
            match event {
                WorkspaceEvent::WillSleep => {
                    close_all(&state.uses, output);
                    asleep = true;
                }
                WorkspaceEvent::DidWake => {
                    asleep = false;
                    changed = true;
                }
                WorkspaceEvent::Activated(_)
                | WorkspaceEvent::Launched(_)
                | WorkspaceEvent::Terminated(_) => {}
            }
        }
        if changed && !asleep && !stop.load(Ordering::Acquire) {
            record_current(system, &state.uses, output);
        }
    }
    close_all(&state.uses, output);
}

/// Moves the open uses toward the apps using input now. A use opens or closes only when
/// its event was handed on; the rest stays a difference for the next reconciliation.
fn record_current(system: &impl AudioInputSystem, uses: &Mutex<OpenUses>, output: &Output<'_>) {
    // An unanswered read says nothing about who uses input; keep the open uses as they are.
    let Some(processes) = system.input_processes() else {
        return;
    };
    let apps = system.running_applications();
    let recorder = i64::from(std::process::id());
    let mut current = BTreeMap::new();
    // The recorder's children are its own: the transcription helper's microphone, which macOS
    // attributes to whatever app is responsible for the recorder, is no use by that app.
    let processes = processes
        .into_iter()
        .filter(|process| process.parent_pid != Some(recorder));
    for process in processes {
        if let Some(app) = attribute(&process, &apps, |pid| system.executable(pid)) {
            current.entry(UseKey::of(&app)).or_insert(app);
        }
    }
    let mut uses = lock(uses);
    uses.open
        .retain(|key, app| current.contains_key(key) || output.stop(app.clone()).is_err());
    for (key, app) in current {
        if uses.open.contains_key(&key) {
            continue;
        }
        let window = match app.pid.map(|pid| system.focused_window(pid)).transpose() {
            Ok(window) => window.flatten(),
            // A browser's use is judged by the page its window shows. Leave it unopened so
            // the next reconciliation reads the window again.
            Err(WindowUnread)
                if BrowserTarget::from_bundle_id(app.bundle_id.as_deref()).is_some() =>
            {
                continue;
            }
            Err(WindowUnread) => None,
        };
        let Some(context) = system.capture_context(&app, window.as_ref()) else {
            // A denied use is open but unrecorded: no start, and the pipeline drops its
            // stop because no start was admitted.
            uses.open.insert(key, app);
            continue;
        };
        let start = EventData::AudioInputStart(EmptyData {});
        if output.send(start, app.clone(), window, context).is_ok() {
            uses.open.insert(key, app);
        }
    }
}

/// Closes every open use, retrying while the queue is full. A use whose stop still
/// cannot be sent stays open, so the next start closes it (or the next recorder, from
/// the store).
fn close_all(uses: &Mutex<OpenUses>, output: &Output<'_>) {
    for _ in 0..CLOSE_ATTEMPTS {
        let mut uses = lock(uses);
        let mut disconnected = false;
        uses.open.retain(|_, app| match output.stop(app.clone()) {
            Ok(()) => false,
            Err(Unsent::Full) => true,
            Err(Unsent::Disconnected) => {
                disconnected = true;
                true
            }
        });
        if uses.open.is_empty() {
            return;
        }
        if disconnected {
            break;
        }
        drop(uses);
        thread::sleep(CLOSE_RETRY_INTERVAL);
    }
    let unsent = lock(uses).open.len() as u64;
    output.dropped.fetch_add(unsent, Ordering::Relaxed);
}

/// The app a process's audio input belongs to: the app of the process macOS holds
/// responsible for it, else the running app whose bundle contains its executable, else
/// the process itself under its executable name and CoreAudio bundle identifier.
fn attribute(
    process: &InputProcess,
    apps: &[ApplicationInfo],
    executable: impl Fn(i64) -> Option<PathBuf>,
) -> Option<App> {
    let owner = process.responsible_pid.unwrap_or(process.pid);
    if let Some(app) = apps.iter().find(|app| app.pid == owner) {
        return Some(app.raw_app());
    }
    let bundle = [owner, process.pid]
        .into_iter()
        .filter_map(&executable)
        .find_map(|path| outermost_app(&path));
    if let Some(bundle) = bundle
        && let Some(app) = apps.iter().find(|app| {
            executable(app.pid)
                .and_then(|path| outermost_app(&path))
                .is_some_and(|app_bundle| app_bundle == bundle)
        })
    {
        return Some(app.raw_app());
    }
    let name = executable(process.pid)
        .and_then(|path| path.file_name()?.to_str().map(str::to_owned))
        .or_else(|| process.bundle_id.clone())?;
    Some(App {
        name,
        bundle_id: process.bundle_id.clone(),
        pid: Some(process.pid),
    })
}

/// The outermost `.app` bundle around a path: a browser helper nested in its app's
/// frameworks resolves to the browser.
fn outermost_app(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .filter(|ancestor| ancestor.extension() == Some(OsStr::new("app")))
        .last()
        .map(Path::to_path_buf)
}

/// The uses recorded as open, each with the app its start named.
#[derive(Default)]
struct OpenUses {
    open: BTreeMap<UseKey, App>,
}

impl OpenUses {
    fn from_apps(apps: Vec<App>) -> Self {
        Self {
            open: apps
                .into_iter()
                .map(|app| (UseKey::of(&app), app))
                .collect(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
