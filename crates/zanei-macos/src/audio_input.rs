//! Which apps use audio input, from CoreAudio's per-process objects.
//!
//! The collector records the fact only: `audio_input.start` when an app begins running
//! audio input and `audio_input.stop` when it ends. It never opens a device. Starts and
//! stops alternate per app: an orderly end of recording (stop, pause, sleep) closes every
//! open use, a start of recording opens one for each app already using input, and uses
//! the store still records as open (after a crash) are reconciled on the next start.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use zanei_collector::{Capability, Collector, CollectorError, RawEvent};
use zanei_core::schema::{App, EmptyData, Event, EventData, Window};

use crate::{
    ffi::{audio_process, window_list, workspace::running_applications},
    workspace::{ApplicationInfo, WorkspaceEvent},
};

const SOURCE: &str = "macos.coreaudio";
const RUN_LOOP_SLICE: Duration = Duration::from_millis(100);
const CHANGE_QUEUE_CAPACITY: usize = 1;
const NO_CAPABILITIES: [Capability; 0] = [];

pub struct AudioInputCollector {
    lifecycle: Arc<Mutex<Receiver<WorkspaceEvent>>>,
    uses: Arc<Mutex<OpenUses>>,
    worker: Option<Worker>,
    dropped_events: Arc<AtomicU64>,
}

struct Worker {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl AudioInputCollector {
    /// `lifecycle` carries workspace sleep and wake notifications.
    #[must_use]
    pub fn new(lifecycle: Receiver<WorkspaceEvent>) -> Self {
        Self {
            lifecycle: Arc::new(Mutex::new(lifecycle)),
            uses: Arc::default(),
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
        *lock(&self.uses) = OpenUses::from_apps(open);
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
        let uses = Arc::clone(&self.uses);
        let dropped = Arc::clone(&self.dropped_events);
        let handle = thread::Builder::new()
            .name("zanei-audio-input".to_owned())
            .spawn(move || {
                let mut system = NativeAudioInput::new();
                let output = Output {
                    sender: &sender,
                    dropped: &dropped,
                };
                run(&mut system, &lock(&lifecycle), &thread_stop, &uses, &output);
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
                open.insert(AppKey::of(&event.app), event.app.clone());
            }
            EventData::AudioInputStop(_) => {
                open.remove(&AppKey::of(&event.app));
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
}

trait AudioInputSystem {
    /// Waits up to `timeout` for a change in which processes run audio input.
    fn wait_for_change(&mut self, timeout: Duration) -> bool;
    /// The processes running audio input, or `None` when CoreAudio did not answer.
    fn input_processes(&self) -> Option<Vec<InputProcess>>;
    fn running_applications(&self) -> Vec<ApplicationInfo>;
    fn executable(&self, pid: i64) -> Option<PathBuf>;
    fn front_window(&self, pid: i64) -> Option<Window>;
}

struct NativeAudioInput {
    changes: Receiver<()>,
    listeners: audio_process::ProcessListeners,
}

impl NativeAudioInput {
    fn new() -> Self {
        let (sender, changes) = sync_channel(CHANGE_QUEUE_CAPACITY);
        Self {
            changes,
            listeners: audio_process::ProcessListeners::new(sender),
        }
    }
}

impl AudioInputSystem for NativeAudioInput {
    fn wait_for_change(&mut self, timeout: Duration) -> bool {
        match self.changes.recv_timeout(timeout) {
            Ok(()) => {
                // A new process may hold input next; watch it before the snapshot.
                self.listeners.watch_new_processes();
                true
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => false,
        }
    }

    fn input_processes(&self) -> Option<Vec<InputProcess>> {
        let processes = audio_process::input_processes()?
            .into_iter()
            .map(|process| InputProcess {
                pid: i64::from(process.pid),
                bundle_id: process.bundle_id,
                responsible_pid: audio_process::responsible_pid(process.pid).map(i64::from),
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

    fn front_window(&self, pid: i64) -> Option<Window> {
        window_list::front_window(pid).map(|window| Window {
            title: window.title,
            id: window.id,
        })
    }
}

struct Output<'a> {
    sender: &'a SyncSender<RawEvent>,
    dropped: &'a AtomicU64,
}

impl Output<'_> {
    fn send(&self, data: EventData, app: App, window: Option<Window>) {
        let event = RawEvent {
            observed_at: None,
            source: SOURCE.to_owned(),
            event_type: data.event_type().to_owned(),
            app,
            window,
            element: None,
            data,
            capture_context: Default::default(),
        };
        if self.sender.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn stop(&self, app: App) {
        self.send(EventData::AudioInputStop(EmptyData {}), app, None);
    }
}

fn run(
    system: &mut impl AudioInputSystem,
    lifecycle: &Receiver<WorkspaceEvent>,
    stop: &AtomicBool,
    uses: &Mutex<OpenUses>,
    output: &Output<'_>,
) {
    // Notifications from before this start describe a sleep that is already over.
    lifecycle.try_iter().for_each(drop);
    record_current(system, uses, output);
    let mut asleep = false;
    while !stop.load(Ordering::Acquire) {
        let mut changed = system.wait_for_change(RUN_LOOP_SLICE);
        for event in lifecycle.try_iter() {
            match event {
                WorkspaceEvent::WillSleep => {
                    close_all(uses, output);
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
            record_current(system, uses, output);
        }
    }
    close_all(uses, output);
}

fn record_current(system: &impl AudioInputSystem, uses: &Mutex<OpenUses>, output: &Output<'_>) {
    // An unanswered read says nothing about who uses input; keep the open uses as they are.
    let Some(processes) = system.input_processes() else {
        return;
    };
    let apps = system.running_applications();
    let mut current = BTreeMap::new();
    for process in processes {
        if let Some(app) = attribute(&process, &apps, |pid| system.executable(pid)) {
            current.entry(AppKey::of(&app)).or_insert(app);
        }
    }
    let (stopped, started) = lock(uses).update(current);
    stopped.into_iter().for_each(|app| output.stop(app));
    for app in started {
        let window = app.pid.and_then(|pid| system.front_window(pid));
        output.send(EventData::AudioInputStart(EmptyData {}), app, window);
    }
}

fn close_all(uses: &Mutex<OpenUses>, output: &Output<'_>) {
    let (stopped, _) = lock(uses).update(BTreeMap::new());
    stopped.into_iter().for_each(|app| output.stop(app));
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

/// An app as the filters and Pantaray key it: by bundle identifier, else by name.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum AppKey {
    Bundle(String),
    Name(String),
}

impl AppKey {
    fn of(app: &App) -> Self {
        app.bundle_id
            .clone()
            .map_or_else(|| Self::Name(app.name.clone()), Self::Bundle)
    }
}

/// The uses recorded as open, each with the app its start named.
#[derive(Default)]
struct OpenUses {
    open: BTreeMap<AppKey, App>,
}

impl OpenUses {
    fn from_apps(apps: Vec<App>) -> Self {
        Self {
            open: apps
                .into_iter()
                .map(|app| (AppKey::of(&app), app))
                .collect(),
        }
    }

    /// Moves to the apps using input now. Returns the uses that ended, as recorded at
    /// their start, and the ones that began; an app in both stays open untouched.
    fn update(&mut self, current: BTreeMap<AppKey, App>) -> (Vec<App>, Vec<App>) {
        let mut stopped = Vec::new();
        self.open.retain(|key, app| {
            let keep = current.contains_key(key);
            if !keep {
                stopped.push(app.clone());
            }
            keep
        });
        let mut started = Vec::new();
        for (key, app) in current {
            self.open.entry(key).or_insert_with(|| {
                started.push(app.clone());
                app
            });
        }
        (stopped, started)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
