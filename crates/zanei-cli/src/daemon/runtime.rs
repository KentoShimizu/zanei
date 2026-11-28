use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use zanei_collector::Capability;
use zanei_core::{
    DaemonCapabilities,
    config::{CONFIG_WATCH_INTERVAL, Config, ConfigWatcher},
    normalize::format_timestamp,
    privacy::PairedUses,
    store::{
        DaemonMode, DaemonState, LockedReason, StoreError, StoreFormat, StoreReader, StoreStatus,
        StoreWriter, purge_retired_plaintext, retired_plaintext_stores, set_aside_plaintext,
    },
};
use zanei_macos::content_snapshot::prepare_window_capture;
use zanei_macos::permission::{PermissionError, PermissionStatus, permission_status};

use super::{
    DaemonError, StoreOwner, StoreOwnership,
    collectors::{CollectorSet, merge_collector_failures, recorded_open_starts},
    executable_guard::{ExecutableGuard, executable_shutdown_requested},
    main_thread,
    meeting::Meeting,
    permission_worker::{PermissionRequestPoll, PermissionRequestWorker},
    pipeline::{Pipeline, SharedStoreWriter},
    runtime_support::{
        RUNTIME_POLL_INTERVAL, ShutdownSignals, StdinEofWatcher, ensure_store_parent,
        record_writer, restrict_store_permissions, wait_for_record_shutdown,
    },
    shutdown::shutdown_daemon,
};
use crate::commands::RETIRED_STORE_DEGRADED_COMPONENT;
use crate::permissions::{PermissionRequestOutcome, probe_permissions};
use crate::store_access::{self, KeyAccess, KeyPrompt};

mod config_reload;
mod heartbeat;
mod permission;

use heartbeat::initial_heartbeat;
pub(super) use permission::{
    configure_eventtap_start_gate, queue_permission_expansion, service_permission_request_worker,
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const PAUSE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RETENTION_PURGE_INTERVAL: time::Duration = time::Duration::minutes(10);
const PERMISSION_REQUEST_TIMEOUT_MESSAGE: &str =
    "permission request timed out before macOS reported a decision";
const PERMISSION_REQUEST_WORKER_STOPPED_MESSAGE: &str =
    "permission request worker terminated without a result";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecordOutput {
    Stdout,
    File(PathBuf),
}

pub fn required_capabilities_for(config: &Config) -> BTreeSet<Capability> {
    CollectorSet::new(config).required_capabilities()
}

pub fn run_daemon(
    config_path: &Path,
    store_path: &Path,
    mode: DaemonMode,
    exit_on_stdin_eof: bool,
    host_events: bool,
) -> Result<(), DaemonError> {
    let parent_stdin = if exit_on_stdin_eof {
        Some(StdinEofWatcher::start_required()?)
    } else {
        None
    };
    let config = Config::load(config_path)?;
    let mut config_watcher = ConfigWatcher::new(config_path.to_owned())?;
    let executable = crate::executable::current().map_err(DaemonError::CurrentExecutable)?;
    ensure_store_parent(store_path)?;
    restrict_store_permissions(store_path)?;
    let started_at = format_timestamp(OffsetDateTime::now_utc());
    let owner = StoreOwner::new(mode, started_at);
    // Ownership comes first: setting a plaintext store aside renames files, and
    // only the single recorder that owns the store may do that.
    let signals = ShutdownSignals::install()?;
    let ownership = StoreOwnership::acquire(store_path, owner.clone())?;
    let (mut writer, reader) = open_encrypted_store(store_path)?;
    let initial_status = reader.status()?;
    let base_dropped = initial_status.events_dropped;
    let base_collector_failures = initial_status.collector_failures.clone();
    let initial_heartbeat =
        initial_heartbeat(&owner, config.output.retention_hours, &initial_status);
    let (
        main_run_loop,
        mut collectors,
        initial_input_monitoring_status,
        permission_request_worker,
        main_thread_observers,
    ) = initialize_permission_dependent_runtime(&writer, &initial_heartbeat, || {
        let main_run_loop = main_thread::prepare()?;
        let mut collectors = CollectorSet::new(&config);
        if collectors.captures_content_snapshot() {
            prepare_window_capture();
        }
        let initial_input_monitoring_status = collectors
            .has_eventtap()
            .then(|| permission_status(&Capability::ObserveInput));
        let permission_request_worker = PermissionRequestWorker::start(
            collectors.required_capabilities(),
            collectors.captures_content_snapshot(),
        )?;
        let main_thread_observers = collectors.prepare_main_thread();
        Ok((
            main_run_loop,
            collectors,
            initial_input_monitoring_status,
            permission_request_worker,
            main_thread_observers,
        ))
    })?;
    let (open_uses, open_calls) = recorded_open_starts(&reader, config.output.retention_hours)?;
    collectors.restore_audio_input(open_uses.clone());
    let mut runtime_degraded = BTreeMap::new();
    apply_retention(
        &mut writer,
        store_path,
        OffsetDateTime::now_utc(),
        config.output.retention_hours,
        &mut runtime_degraded,
    )?;
    let writer = Arc::new(Mutex::new(writer));
    let paired = PairedUses::new(&open_uses).with_calls(open_calls.keys());
    let mut pipeline = Pipeline::store(&config, Arc::clone(&writer), paired)?;
    let mut meeting = Meeting::start(&config, host_events, &mut pipeline, (&writer, &open_calls))?;
    let mut paused = false;
    let _main_thread_observers = main_thread_observers;
    main_thread::run(main_run_loop, "daemon-runtime", move || {
        let _ownership = ownership;
        let loop_result = ActiveDaemon {
            store_path,
            config_watcher: &mut config_watcher,
            active_retention_hours: config.output.retention_hours,
            pending_retention_hours: None,
            writer: &writer,
            reader: &reader,
            pipeline: &pipeline,
            collectors: &mut collectors,
            owner: &owner,
            base_dropped,
            base_collector_failures: &base_collector_failures,
            paused: &mut paused,
            intake_suspended: false,
            degraded: &mut runtime_degraded,
            last_status: initial_status,
            last_capabilities: None,
            initial_input_monitoring_status,
            permission_request_worker: Some(permission_request_worker),
            pending_permission_request: None,
            executable_guard: ExecutableGuard::new(executable),
            meeting: &mut meeting,
        }
        .run(signals.stop_flag(), parent_stdin.as_ref());
        meeting.shutdown();
        shutdown_daemon(
            loop_result,
            &writer,
            &reader,
            &mut collectors,
            &mut pipeline,
            base_dropped,
            &base_collector_failures,
        )
    })?
}

/// Applies the retention window everywhere it matters: expired events in the
/// live store, expired events inside set-aside plaintext stores, and set-aside
/// stores whose timestamp has left the window (deleted whole). Every purge the
/// recorder runs — at startup, periodically, and when retention changes — goes
/// through here.
fn apply_retention(
    writer: &mut StoreWriter,
    store_path: &Path,
    now: OffsetDateTime,
    retention_hours: u64,
    degraded: &mut BTreeMap<String, String>,
) -> Result<(), StoreError> {
    writer.purge_retention(now, retention_hours)?;
    let retired = purge_retired_plaintext(store_path, now, retention_hours)?;
    for removed in &retired.removed {
        eprintln!(
            "zanei: removed the set-aside plaintext store {} (older than the retention window)",
            removed.path.display()
        );
    }
    // A set-aside store that cannot be purged is left alone and reported: it
    // must not keep the recorder from writing the live store. Logged when the
    // situation changes, not on every periodic purge.
    if retired.skipped.is_empty() {
        degraded.remove(RETIRED_STORE_DEGRADED_COMPONENT);
        return Ok(());
    }
    let summary = retired
        .skipped
        .iter()
        .map(zanei_core::store::SkippedRetired::describe)
        .collect::<Vec<_>>()
        .join("; ");
    if degraded.get(RETIRED_STORE_DEGRADED_COMPONENT) != Some(&summary) {
        eprintln!(
            "zanei: retention left a set-aside plaintext store alone; recording continues: {summary}"
        );
    }
    degraded.insert(RETIRED_STORE_DEGRADED_COMPONENT.to_owned(), summary);
    Ok(())
}

/// Opens the recorder's store, creating its key on first use. A store written
/// before encryption existed is not rewritten: it is set aside under a
/// timestamped name, a fresh encrypted store takes its place, and readers keep
/// returning the old events alongside the new ones until they age out. The
/// recorder never shows key store dialogs: a locked or inaccessible key store
/// fails the start with a message.
fn open_encrypted_store(store_path: &Path) -> Result<(StoreWriter, StoreReader), DaemonError> {
    let format = StoreFormat::probe(store_path)?;
    // An encrypted store only ever gets its existing key: generating a fresh one
    // would turn "key missing" into "key mismatch" and collide with the original
    // item if it is restored later. A new or plaintext store gets a key created.
    // The key comes first so a locked or denied key store leaves a plaintext
    // store exactly where it was, still readable by every command.
    let key = match format {
        StoreFormat::Encrypted => Some(
            store_access::load_store_key(KeyAccess::Existing, KeyPrompt::Suppressed)?
                .ok_or(StoreError::Locked(LockedReason::KeyMissing))?,
        ),
        StoreFormat::Missing | StoreFormat::Plaintext => Some(
            store_access::load_store_key(KeyAccess::CreateIfMissing, KeyPrompt::Suppressed)?
                .ok_or(StoreError::Locked(LockedReason::KeyMissing))?,
        ),
        // Let the open below report the damage instead of touching any key.
        StoreFormat::Unrecognized => None,
    };
    let format = if format == StoreFormat::Plaintext {
        if let Some(retired) = set_aside_plaintext(store_path, OffsetDateTime::now_utc())? {
            eprintln!(
                "zanei: kept the previous plaintext store as {}; its events stay readable \
                 next to the new encrypted store until they age out of retention",
                retired.path.display()
            );
        }
        StoreFormat::Missing
    } else {
        format
    };
    // `rename` kept each set-aside store's mode, and a 0.2.x store created with
    // the default umask is readable by every account on the Mac. Every start
    // covers all of them before anything that can fail below: a start that
    // crashed right after the rename never enters the set-aside branch again,
    // and one that cannot open the new store must still not leave them open.
    for retired in retired_plaintext_stores(store_path)? {
        restrict_store_permissions(&retired.path)?;
    }
    // The format was probed before any connection existed; probing again while
    // the writer is open would drop its WAL-mode file lock (see
    // `StoreFormat::probe`).
    let writer = StoreWriter::open_known(store_path, format, key.as_ref())?;
    let reader = StoreReader::open_known(store_path, writer.format(), key.as_ref())?;
    adopt_previous_state_once(&writer, store_path)?;
    restrict_store_permissions(store_path)?;
    Ok((writer, reader))
}

/// Carries the newest set-aside store's daemon state — an active pause, the
/// counters, the last event time, collector failures, the last permission
/// report — into the live store, once per live store: the store records the
/// step as owed in the transaction that creates it and as done in the one
/// that adopts, so a crash in between is retried on the next start and a
/// store that has adopted is never touched again. The state is the user's,
/// not the file's, so an unreadable set-aside store is reported rather than
/// allowed to stop the start.
fn adopt_previous_state_once(writer: &StoreWriter, store_path: &Path) -> Result<(), DaemonError> {
    if !writer.daemon_state_adoption_pending()? {
        return Ok(());
    }
    let previous = match retired_plaintext_stores(store_path)?.pop() {
        // Probing opens the set-aside file only, never the live store.
        Some(previous) if StoreFormat::probe(&previous.path)? == StoreFormat::Plaintext => {
            match StoreReader::open_known(&previous.path, StoreFormat::Plaintext, None)
                .and_then(|previous| previous.status())
            {
                Ok(state) => Some(state),
                Err(error) => {
                    eprintln!(
                        "zanei: could not carry the previous store's state over from {}: {error}",
                        previous.path.display()
                    );
                    None
                }
            }
        }
        _ => None,
    };
    writer.adopt_daemon_state(previous.as_ref())?;
    Ok(())
}

pub fn run_record(config_path: &Path, output: RecordOutput) -> Result<(), DaemonError> {
    let config = Config::load(config_path)?;
    let main_run_loop = main_thread::prepare()?;
    let writer = record_writer(output)?;
    let mut pipeline = Pipeline::stream(&config, writer)?;
    let mut collectors = CollectorSet::new(&config);
    let _main_thread_observers = collectors.prepare_main_thread();
    main_thread::run(main_run_loop, "record-runtime", move || {
        let record_result = wait_for_record_shutdown(&pipeline, &mut collectors);
        collectors.stop();
        let pipeline_result = pipeline.shutdown();
        record_result.and(pipeline_result)
    })?
}

struct ActiveDaemon<'a> {
    store_path: &'a Path,
    config_watcher: &'a mut ConfigWatcher,
    active_retention_hours: u64,
    pending_retention_hours: Option<u64>,
    writer: &'a SharedStoreWriter,
    reader: &'a StoreReader,
    pipeline: &'a Pipeline,
    collectors: &'a mut CollectorSet,
    owner: &'a StoreOwner,
    base_dropped: u64,
    base_collector_failures: &'a BTreeMap<String, u64>,
    paused: &'a mut bool,
    intake_suspended: bool,
    degraded: &'a mut BTreeMap<String, String>,
    last_status: StoreStatus,
    last_capabilities: Option<DaemonCapabilities>,
    initial_input_monitoring_status: Option<Result<PermissionStatus, PermissionError>>,
    permission_request_worker: Option<PermissionRequestWorker>,
    pending_permission_request: Option<BTreeSet<Capability>>,
    executable_guard: ExecutableGuard,
    meeting: &'a mut Meeting,
}

impl ActiveDaemon<'_> {
    fn run(
        mut self,
        stop: Arc<AtomicBool>,
        parent_stdin: Option<&StdinEofWatcher>,
    ) -> Result<(), DaemonError> {
        // A stop received during initialization must reach the normal cleanup without capture.
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        *self.paused =
            normalize_pause_request(self.writer, self.last_status.paused_until.as_deref())?;
        configure_eventtap_start_gate(
            self.initial_input_monitoring_status.take(),
            &mut self.collectors.eventtap_start_gate,
            self.degraded,
        );
        if !*self.paused {
            self.collectors.start(self.pipeline.sender());
        }
        self.poll_permission_request();
        self.publish_heartbeat()?;
        self.run_loop(stop, parent_stdin)
    }

    fn run_loop(
        &mut self,
        stop: Arc<AtomicBool>,
        parent_stdin: Option<&StdinEofWatcher>,
    ) -> Result<(), DaemonError> {
        let mut last_heartbeat = Instant::now();
        let mut last_pause_poll = Instant::now();
        let mut last_config_poll = Instant::now();
        let mut retention_purge_deadline = OffsetDateTime::now_utc() + RETENTION_PURGE_INTERVAL;

        while !stop.load(Ordering::Relaxed) {
            if let Some(watcher) = parent_stdin {
                match watcher.try_result() {
                    Some(Ok(())) => break,
                    Some(Err(error)) => return Err(DaemonError::Stdin(error)),
                    None => {}
                }
            }
            self.poll_permission_request();
            self.sync_store_intake()?;
            if last_pause_poll.elapsed() >= PAUSE_POLL_INTERVAL {
                self.update_pause_state()?;
                self.meeting.serve(self.writer)?;
                last_pause_poll = Instant::now();
            }
            self.meeting.tick(Instant::now());
            let now = OffsetDateTime::now_utc();
            if last_config_poll.elapsed() >= CONFIG_WATCH_INTERVAL {
                let retention_promoted = match self.config_watcher.reload_if_changed() {
                    Ok(Some(config)) => {
                        let previous_capabilities = self.collectors.required_capabilities();
                        self.meeting.reconfigure(&config, Instant::now());
                        self.replace_filter(&config.filter)?;
                        queue_permission_expansion(
                            &previous_capabilities,
                            &self.collectors.required_capabilities(),
                            &mut self.pending_permission_request,
                        );
                        self.start_pending_permission_request();
                        self.degraded.remove("config");
                        self.request_retention_reload(config.output.retention_hours, now)?
                    }
                    Ok(None) => self.retry_pending_retention(now)?,
                    Err(error) => {
                        self.degraded.insert("config".to_owned(), error.to_string());
                        false
                    }
                };
                if retention_promoted {
                    retention_purge_deadline = now + RETENTION_PURGE_INTERVAL;
                }
                last_config_poll = Instant::now();
            }
            if now >= retention_purge_deadline {
                self.purge_active_retention(now)?;
                retention_purge_deadline = now + RETENTION_PURGE_INTERVAL;
            }
            if last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL {
                if executable_shutdown_requested(
                    &mut self.executable_guard,
                    |path| fs::metadata(path).is_ok(),
                    |message| eprintln!("{message}"),
                ) {
                    return Ok(());
                }
                ensure_pipeline_running(self.pipeline, self.collectors)?;
                let capabilities = self.refresh_capabilities();
                if !*self.paused && !self.intake_suspended {
                    self.collectors.supervise(
                        self.pipeline.sender(),
                        capabilities.as_ref(),
                        Instant::now(),
                    )?;
                }
                self.publish_heartbeat_with_capabilities(capabilities)?;
                last_heartbeat = Instant::now();
            }
            thread::sleep(RUNTIME_POLL_INTERVAL);
        }
        Ok(())
    }

    fn sync_store_intake(&mut self) -> Result<(), DaemonError> {
        let accepts_intake = self.pipeline.store_health()?.accepts_intake();
        match (accepts_intake, self.intake_suspended) {
            (false, false) => {
                self.collectors.suspend();
                self.intake_suspended = true;
                self.degraded.insert(
                    "store_intake".to_owned(),
                    "capture intake is stopped while the store recovers".to_owned(),
                );
                self.publish_heartbeat()?;
            }
            (true, true) => {
                self.intake_suspended = false;
                self.degraded.remove("store_intake");
                if !*self.paused {
                    self.collectors.start(self.pipeline.sender());
                }
                self.publish_heartbeat()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn update_pause_state(&mut self) -> Result<(), DaemonError> {
        let status = self.reader.status()?;
        let requested = normalize_pause_request(self.writer, status.paused_until.as_deref())?;
        self.meeting.set_paused(requested, Instant::now());
        match (requested, *self.paused) {
            (true, false) => {
                self.collectors.stop();
                self.meeting.flush(self.pipeline)?;
                *self.paused = true;
            }
            (false, true) => {
                if !self.intake_suspended {
                    self.collectors.start(self.pipeline.sender());
                }
                *self.paused = false;
            }
            _ => {}
        }
        Ok(())
    }

    fn poll_permission_request(&mut self) {
        let start_now = !*self.paused && !self.intake_suspended;
        service_permission_request_worker(
            &mut self.permission_request_worker,
            self.degraded,
            start_now,
            |start_now| {
                self.collectors.eventtap_start_gate.allow();
                if start_now {
                    self.collectors
                        .start_eventtap(self.pipeline.sender(), Instant::now());
                }
            },
        );
        self.start_pending_permission_request();
    }

    fn start_pending_permission_request(&mut self) {
        if self.permission_request_worker.is_some() {
            return;
        }
        let Some(required) = self.pending_permission_request.take() else {
            return;
        };
        match PermissionRequestWorker::start(required, false) {
            Ok(worker) => self.permission_request_worker = Some(worker),
            Err(error) => {
                self.degraded
                    .insert("permission_request".to_owned(), error.to_string());
            }
        }
    }
}

fn initialize_permission_dependent_runtime<T>(
    writer: &StoreWriter,
    initial_heartbeat: &DaemonState,
    initialize: impl FnOnce() -> Result<T, DaemonError>,
) -> Result<T, DaemonError> {
    writer.write_daemon_state(initial_heartbeat)?;
    initialize()
}

fn ensure_pipeline_running(
    pipeline: &Pipeline,
    collectors: &mut CollectorSet,
) -> Result<(), DaemonError> {
    if pipeline.is_finished() {
        collectors.suspend();
        Err(DaemonError::ThreadTerminated { thread: "pipeline" })
    } else {
        Ok(())
    }
}

fn normalize_pause_request(
    writer: &SharedStoreWriter,
    paused_until: Option<&str>,
) -> Result<bool, DaemonError> {
    let Some(paused_until) = paused_until else {
        return Ok(false);
    };
    if paused_until == "infinity" {
        return Ok(true);
    }
    let deadline = OffsetDateTime::parse(paused_until, &Rfc3339).map_err(|source| {
        DaemonError::InvalidPausedUntil {
            value: paused_until.to_owned(),
            source,
        }
    })?;
    if deadline > OffsetDateTime::now_utc() {
        return Ok(true);
    }
    // When another request replaced the expired one after it was read, stay
    // paused until the next pause poll reads it: a new `pause` must not let
    // capture start in between.
    Ok(!lock_writer(writer)?.clear_expired_pause(paused_until)?)
}

fn lock_writer(
    writer: &SharedStoreWriter,
) -> Result<std::sync::MutexGuard<'_, StoreWriter>, DaemonError> {
    writer
        .lock()
        .map_err(|_| DaemonError::SynchronizationPoisoned {
            name: "store writer",
        })
}

#[cfg(test)]
mod tests;
