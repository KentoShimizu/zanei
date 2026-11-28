mod store;
mod worker;

#[cfg(test)]
use std::time::Instant;
use std::{
    collections::BTreeMap,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use zanei_collector::{COLLECTOR_CHANNEL_CAPACITY, RawEvent};
#[cfg(test)]
use zanei_core::schema::Event;
use zanei_core::{
    config::{CaptureSource, Config, FilterConfig},
    privacy::{PairedUses, PrivacyFilter},
    sink::StreamSink,
    store::{DaemonState, StoreWriter},
};

use super::{DaemonError, collectors::SourceGate};
use store::StoreDestination;
pub(crate) use store::StoreHealth;
#[cfg(test)]
use store::StorePersistence;
#[cfg(test)]
use worker::MAX_BATCH_EVENTS;
use worker::{Control, Destination, Worker};

pub(crate) type SharedStoreWriter = Arc<Mutex<StoreWriter>>;

const FLUSH_WAIT_SLICE: Duration = Duration::from_millis(100);

pub(crate) struct Pipeline {
    raw_sender: SyncSender<RawEvent>,
    control_sender: mpsc::Sender<Control>,
    handle: Option<JoinHandle<Result<(), DaemonError>>>,
    dropped: Arc<AtomicU64>,
    degraded: Arc<Mutex<BTreeMap<String, String>>>,
    store_health: Arc<Mutex<StoreHealth>>,
    call_signals: Option<mpsc::Receiver<RawEvent>>,
}

impl Pipeline {
    /// `open_uses` are the audio input uses the store records as open; their stops pass.
    /// While `transcript` is a source, every audio input and app termination event also goes,
    /// before the gate, to the call detector that takes [`Self::take_call_signals`].
    pub(crate) fn store(
        config: &Config,
        writer: SharedStoreWriter,
        open_uses: PairedUses,
    ) -> Result<Self, DaemonError> {
        let transcript = config.capture.sources.contains(&CaptureSource::Transcript);
        let (call_signals, detector) = transcript.then(mpsc::channel).unzip();
        let store_health = Arc::new(Mutex::new(StoreHealth::Healthy));
        let destination = Destination::Store(Box::new(StoreDestination::new(
            writer,
            Arc::clone(&store_health),
        )));
        let mut pipeline = Self::spawn(config, destination, store_health, open_uses, call_signals)?;
        pipeline.call_signals = detector;
        Ok(pipeline)
    }

    pub(crate) fn take_call_signals(&mut self) -> Option<mpsc::Receiver<RawEvent>> {
        self.call_signals.take()
    }

    pub(crate) fn stream(
        config: &Config,
        writer: Box<dyn Write + Send>,
    ) -> Result<Self, DaemonError> {
        Self::spawn(
            config,
            Destination::Stream(StreamSink::new(writer)),
            Arc::new(Mutex::new(StoreHealth::Healthy)),
            PairedUses::default(),
            None,
        )
    }

    fn spawn(
        config: &Config,
        destination: Destination,
        store_health: Arc<Mutex<StoreHealth>>,
        open_uses: PairedUses,
        call_signals: Option<mpsc::Sender<RawEvent>>,
    ) -> Result<Self, DaemonError> {
        let (raw_sender, raw_receiver) = mpsc::sync_channel(COLLECTOR_CHANNEL_CAPACITY);
        let (control_sender, control_receiver) = mpsc::channel();
        let dropped = Arc::new(AtomicU64::new(0));
        let degraded = Arc::new(Mutex::new(BTreeMap::new()));
        let worker_dropped = Arc::clone(&dropped);
        let worker_degraded = Arc::clone(&degraded);
        let gate = SourceGate::new(&config.capture.sources, config.capture.content_snapshot);
        let filter = PrivacyFilter::new(config.filter.clone());
        let batch_interval = Duration::from_secs(config.output.batch_interval_s);
        let handle = thread::Builder::new()
            .name("zanei-pipeline".to_owned())
            .spawn(move || {
                Worker::new(
                    raw_receiver,
                    control_receiver,
                    gate,
                    filter,
                    open_uses,
                    call_signals,
                    destination,
                    batch_interval,
                    worker_dropped,
                    worker_degraded,
                )
                .run()
            })
            .map_err(|source| DaemonError::ThreadSpawn {
                thread: "pipeline",
                source,
            })?;
        Ok(Self {
            raw_sender,
            control_sender,
            handle: Some(handle),
            dropped,
            degraded,
            store_health,
            call_signals: None,
        })
    }

    #[cfg(test)]
    fn store_with_persistence(
        config: &Config,
        writer: Box<dyn StorePersistence>,
    ) -> Result<Self, DaemonError> {
        let store_health = Arc::new(Mutex::new(StoreHealth::Healthy));
        let destination = Destination::Store(Box::new(StoreDestination::with_writer(
            writer,
            Arc::clone(&store_health),
        )));
        Self::spawn(
            config,
            destination,
            store_health,
            PairedUses::default(),
            None,
        )
    }

    /// A store pipeline whose writes fail until `healthy` is set.
    #[cfg(test)]
    pub(crate) fn failing_store(
        config: &Config,
        healthy: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Self, DaemonError> {
        Self::store_with_persistence(config, Box::new(FailingStore(healthy)))
    }

    #[cfg(test)]
    pub(super) fn panicking_store(config: &Config) -> Result<Self, DaemonError> {
        Self::store_with_persistence(config, Box::new(PanickingStore))
    }

    pub(crate) fn sender(&self) -> &SyncSender<RawEvent> {
        &self.raw_sender
    }

    pub(crate) fn heartbeat(&self, state: DaemonState) -> Result<(), DaemonError> {
        self.control_sender
            .send(Control::Heartbeat(state))
            .map_err(|_| DaemonError::PipelineControl {
                operation: "heartbeat",
            })
    }

    #[cfg(test)]
    pub(crate) fn flush(&self) -> Result<(), DaemonError> {
        self.flush_while(|| {})
    }

    /// Flushes, calling `wait` about every 100 ms until the store has taken everything: a
    /// failing store holds a flush until it recovers, and `wait` keeps the caller's deadlines,
    /// such as the stop of a transcription that a pause has begun.
    pub(crate) fn flush_while(&self, mut wait: impl FnMut()) -> Result<(), DaemonError> {
        let (acknowledge, acknowledged) = mpsc::sync_channel(0);
        let failed = || DaemonError::PipelineControl { operation: "flush" };
        (self.control_sender.send(Control::Flush(acknowledge))).map_err(|_| failed())?;
        loop {
            match acknowledged.recv_timeout(FLUSH_WAIT_SLICE) {
                Ok(()) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => wait(),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(failed()),
            }
        }
    }

    pub(crate) fn replace_filter(&self, filter_config: &FilterConfig) -> Result<(), DaemonError> {
        let (acknowledge, acknowledged) = mpsc::sync_channel(0);
        self.control_sender
            .send(Control::ReplaceFilterAndFlush {
                filter: PrivacyFilter::new(filter_config.clone()),
                acknowledge,
            })
            .map_err(|_| DaemonError::PipelineControl {
                operation: "replace privacy filter",
            })?;
        acknowledged
            .recv()
            .map_err(|_| DaemonError::PipelineControl {
                operation: "replace privacy filter",
            })
    }

    pub(crate) fn shutdown(&mut self) -> Result<(), DaemonError> {
        let _ = self.control_sender.send(Control::Shutdown);
        let handle = self
            .handle
            .take()
            .ok_or(DaemonError::ThreadTerminated { thread: "pipeline" })?;
        handle
            .join()
            .map_err(|_| DaemonError::ThreadTerminated { thread: "pipeline" })?
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(crate) fn store_health(&self) -> Result<StoreHealth, DaemonError> {
        self.store_health
            .lock()
            .map(|health| health.clone())
            .map_err(|_| DaemonError::SynchronizationPoisoned {
                name: "store health",
            })
    }

    #[cfg(test)]
    pub(crate) fn retry_store_at(&self, now: Instant) -> Result<(), DaemonError> {
        self.control_sender
            .send(Control::RetryAt(now))
            .map_err(|_| DaemonError::PipelineControl {
                operation: "test store retry",
            })
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(crate) fn degraded(&self) -> Result<BTreeMap<String, String>, DaemonError> {
        self.degraded
            .lock()
            .map(|degraded| degraded.clone())
            .map_err(|_| DaemonError::SynchronizationPoisoned {
                name: "pipeline degradation state",
            })
    }
}

#[cfg(test)]
struct FailingStore(Arc<std::sync::atomic::AtomicBool>);

#[cfg(test)]
impl StorePersistence for FailingStore {
    fn persist(&mut self, events: &[Event], _: Option<&DaemonState>) -> Result<usize, String> {
        let healthy = self.0.load(Ordering::Relaxed);
        healthy
            .then_some(events.len())
            .ok_or_else(|| "disk full".to_owned())
    }
}

#[cfg(test)]
struct PanickingStore;

#[cfg(test)]
impl StorePersistence for PanickingStore {
    fn persist(
        &mut self,
        _events: &[Event],
        _state: Option<&DaemonState>,
    ) -> Result<usize, String> {
        panic!("simulated pipeline writer panic");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        fs,
        io::BufWriter,
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };

    use tempfile::NamedTempFile;
    use zanei_core::{
        config::{CaptureSource, Config},
        schema::Event,
        schema::{
            App, CallId, EmptyData, EventData, InputKeyData, InputKeyKind, TranscriptSegmentData,
            TranscriptSide, Window,
        },
        store::{DaemonState, StoreReader, StoreWriter},
    };

    use super::{MAX_BATCH_EVENTS, PairedUses, Pipeline, StoreHealth, store::StorePersistence};

    #[test]
    fn stream_pipeline_applies_source_gate_before_output() {
        let mut config = Config::default();
        config.capture.sources = vec![CaptureSource::App];
        let output = NamedTempFile::new().expect("temporary output");
        let path = output.path().to_owned();
        let file = output.reopen().expect("reopen output");
        let mut pipeline =
            Pipeline::stream(&config, Box::new(BufWriter::new(file))).expect("pipeline");

        pipeline
            .sender()
            .send(raw("app.launch", EventData::AppLaunch(EmptyData {})))
            .expect("app event");
        pipeline
            .sender()
            .send(raw("window.focus", EventData::WindowFocus(EmptyData {})))
            .expect("window event");
        pipeline.shutdown().expect("shutdown");

        let output = fs::read_to_string(path).expect("read output");
        let lines = output.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"type\":\"app.launch\""));
    }

    #[test]
    fn transcript_text_is_redacted_and_kept_out_while_the_source_is_off() {
        let segment = || {
            let data = EventData::TranscriptSegment(TranscriptSegmentData {
                call_id: CallId::generate(),
                side: TranscriptSide::Myself,
                text: Some("card 4111 1111 1111 1111".to_owned()),
                duration_ms: 900,
            });
            zanei_collector::RawEvent {
                window: None,
                ..raw(data.event_type(), data)
            }
        };
        for (sources, stored) in [(vec![CaptureSource::Transcript], 1), (vec![], 0)] {
            let mut config = Config::default();
            config.capture.sources = sources;
            let output = NamedTempFile::new().expect("temporary output");
            let file = output.reopen().expect("reopen output");
            let mut pipeline =
                Pipeline::stream(&config, Box::new(BufWriter::new(file))).expect("pipeline");
            pipeline.sender().send(segment()).expect("segment");
            pipeline.shutdown().expect("shutdown");

            let output = fs::read_to_string(output.path()).expect("read output");
            assert_eq!(
                output.matches("card [REDACTED:credit_card]").count(),
                stored
            );
            assert!(!output.contains("4111"), "{output}");
        }
    }

    #[test]
    fn filter_reload_applies_replacement_filter_to_pending_events() {
        let mut config = Config::default();
        config.capture.sources = vec![CaptureSource::Input];
        let output = NamedTempFile::new().expect("temporary output");
        let path = output.path().to_owned();
        let file = output.reopen().expect("reopen output");
        let mut pipeline =
            Pipeline::stream(&config, Box::new(BufWriter::new(file))).expect("pipeline");

        pipeline
            .sender()
            .send(raw("input.key", input_text("private")))
            .expect("pre-reload input");
        let mut replacement = config.filter.clone();
        replacement
            .text_content
            .exclude_apps
            .push("dev.example.App".to_owned());
        pipeline
            .replace_filter(&replacement)
            .expect("replace filter");
        pipeline.shutdown().expect("shutdown");

        let output = fs::read_to_string(path).expect("read output");
        let events = output
            .lines()
            .map(|line| serde_json::from_str::<Event>(line).expect("stored event"))
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 1);
        let EventData::InputKey(data) = &events[0].data else {
            panic!("expected input.key");
        };
        assert_eq!(data.count, 1);
        assert_eq!(data.text, None);
    }

    #[test]
    fn exclusion_change_keeps_admitted_stops_and_rejudges_other_pending_events() {
        let audio_input = |data: EventData, bundle_id: &str| zanei_collector::RawEvent {
            app: App {
                name: bundle_id.to_owned(),
                bundle_id: Some(bundle_id.to_owned()),
                pid: Some(1),
            },
            window: None,
            source: "macos.coreaudio".to_owned(),
            ..raw(data.event_type(), data)
        };
        let start = || EventData::AudioInputStart(EmptyData {});
        let stop = || EventData::AudioInputStop(EmptyData {});
        let mut config = Config::default();
        config.capture.sources = vec![CaptureSource::AudioInput, CaptureSource::Input];
        config.capture.text_content = true;
        config
            .filter
            .exclude_apps
            .push("com.example.Excluded".to_owned());
        let output = NamedTempFile::new().expect("temporary output");
        let path = output.path().to_owned();
        let file = output.reopen().expect("reopen output");
        let mut pipeline =
            Pipeline::stream(&config, Box::new(BufWriter::new(file))).expect("pipeline");
        let send = |event| pipeline.sender().send(event).expect("event");

        send(audio_input(start(), "com.example.Excluded"));
        send(audio_input(start(), "us.zoom.xos"));
        // Zoom's use started well before the change; its start is stored.
        pipeline.flush().expect("store the start");
        // Typing in another app is still pending when the filter changes.
        send(raw("input.key", input_text("private")));
        // The reload closes Zoom's use and replaces the filter without flushing first.
        send(audio_input(stop(), "us.zoom.xos"));
        let mut replacement = config.filter.clone();
        replacement.exclude_apps.push("us.zoom.xos".to_owned());
        replacement
            .text_content
            .exclude_apps
            .push("dev.example.App".to_owned());
        pipeline
            .replace_filter(&replacement)
            .expect("replace filter");
        send(audio_input(start(), "us.zoom.xos"));
        send(audio_input(stop(), "us.zoom.xos"));
        pipeline.shutdown().expect("shutdown");

        let output = fs::read_to_string(path).expect("read output");
        let mut events = output
            .lines()
            .map(|line| serde_json::from_str::<Event>(line).expect("stored event"))
            .map(|event| match event.data {
                EventData::InputKey(data) => format!("input.key text={:?}", data.text),
                _ => format!("{} {}", event.event_type, event.app.name),
            })
            .collect::<Vec<_>>();
        events.sort();
        assert_eq!(
            events,
            [
                "audio_input.start us.zoom.xos",
                "audio_input.stop us.zoom.xos",
                "input.key text=None",
            ]
        );
    }

    #[test]
    fn audio_input_stop_is_stored_exactly_when_its_start_was() {
        let config = Config::from_toml(
            r#"
[capture]
sources = ["audio_input"]
[filter.capture_policy.browser]
mode = "rules"
default_policy = "block"
on_url_unavailable = "block"
block_auth = false
block_payments = false
allow_list = [{ host = "meet.google.com", path_prefix = "/", match_subdomains = false }]
block_list = []
[filter.capture_policy.ide]
block_env_files = true
on_file_name_unavailable = "block"
"#,
        )
        .expect("site rules config");
        let app = |name: &str| App {
            name: name.to_owned(),
            bundle_id: None,
            pid: Some(1),
        };
        let start = |name: &str, title: &str, url: Option<&str>| zanei_collector::RawEvent {
            app: app(name),
            window: Some(Window {
                title: Some(title.to_owned()),
                id: Some(2),
            }),
            source: "macos.coreaudio".to_owned(),
            capture_context: zanei_core::schema::CaptureContext {
                url: url.map(Into::into),
                surface: None,
            },
            ..raw(
                "audio_input.start",
                EventData::AudioInputStart(EmptyData {}),
            )
        };
        let stop = |name: &str| zanei_collector::RawEvent {
            app: app(name),
            window: None,
            source: "macos.coreaudio".to_owned(),
            ..raw("audio_input.stop", EventData::AudioInputStop(EmptyData {}))
        };
        let store = NamedTempFile::new().expect("temporary store");
        let writer = Arc::new(Mutex::new(
            StoreWriter::open(store.path()).expect("store writer"),
        ));
        // Safari's use was left open in the store by the previous recorder.
        let restored = PairedUses::new([&app("Safari")]);
        let mut pipeline = Pipeline::store(&config, writer, restored).expect("pipeline");
        for raw in [
            // An allowed site: the start is stored, and so is its stop.
            start(
                "Google Chrome",
                "Meet - Weekly",
                Some("https://meet.google.com/abc"),
            ),
            stop("Google Chrome"),
            // A blocked site, an unknown page, and a .env window: starts and stops dropped.
            start(
                "Google Chrome",
                "Room",
                Some("https://video.example.com/room"),
            ),
            stop("Google Chrome"),
            start("Google Chrome", "Untitled", None),
            stop("Google Chrome"),
            start("Cursor", ".env — project", None),
            stop("Cursor"),
            // An editor window with an ordinary file: both stored.
            start("Cursor", "main.rs — project", None),
            stop("Cursor"),
            // The restored use closes; a stop without any start does not appear.
            stop("Safari"),
            stop("Slack"),
        ] {
            pipeline.sender().send(raw).expect("audio input event");
        }
        pipeline.shutdown().expect("shutdown");

        let stored = StoreReader::open(store.path())
            .expect("store reader")
            .query(
                &zanei_core::store::QueryFilter {
                    types: vec!["audio_input.*".to_owned()],
                    ..Default::default()
                },
                48,
            )
            .expect("query");
        let stored: Vec<_> = stored
            .events
            .iter()
            .map(|event| format!("{} {}", event.event_type, event.app.name))
            .collect();
        assert_eq!(
            stored,
            [
                "audio_input.start Google Chrome",
                "audio_input.stop Google Chrome",
                "audio_input.start Cursor",
                "audio_input.stop Cursor",
                "audio_input.stop Safari",
            ]
        );
    }

    #[test]
    fn store_pipeline_flushes_pending_events_during_shutdown() {
        let mut config = Config::default();
        config.capture.sources = vec![CaptureSource::App];
        let store = NamedTempFile::new().expect("temporary store");
        let writer = Arc::new(Mutex::new(
            StoreWriter::open(store.path()).expect("store writer"),
        ));
        let mut pipeline = Pipeline::store(&config, writer, Default::default()).expect("pipeline");

        pipeline
            .sender()
            .send(raw("app.launch", EventData::AppLaunch(EmptyData {})))
            .expect("app event");
        pipeline.shutdown().expect("shutdown");

        let status = StoreReader::open(store.path())
            .expect("store reader")
            .status()
            .expect("store status");
        assert_eq!(status.events_captured, 1);
    }

    #[test]
    fn call_signals_reach_the_detector_before_the_source_gate() {
        // Transcription detects calls from audio input that is not itself recorded.
        let mut config = Config::default();
        config.capture.sources = vec![CaptureSource::Transcript];
        let store = NamedTempFile::new().expect("temporary store");
        let writer = Arc::new(Mutex::new(
            StoreWriter::open(store.path()).expect("store writer"),
        ));
        let mut pipeline = Pipeline::store(&config, writer, Default::default()).expect("pipeline");
        let detector = pipeline.take_call_signals().expect("call signals");
        for data in [
            EventData::AudioInputStart(EmptyData {}),
            EventData::AppTerminate(EmptyData {}),
            EventData::WindowFocus(EmptyData {}),
        ] {
            pipeline
                .sender()
                .send(raw(data.event_type(), data))
                .expect("event");
        }
        pipeline.shutdown().expect("shutdown");

        let tapped: Vec<_> = detector.try_iter().map(|raw| raw.event_type).collect();
        assert_eq!(tapped, ["audio_input.start", "app.terminate"]);
    }

    #[test]
    fn heartbeat_write_failure_keeps_pipeline_alive_until_recovery() {
        let mut config = Config::default();
        config.capture.sources = vec![];
        let mock = Arc::new(Mutex::new(MockStore {
            results: VecDeque::from([Err("disk full".to_owned()), Ok(0)]),
            states: Vec::new(),
            event_batches: Vec::new(),
        }));
        let mut pipeline =
            Pipeline::store_with_persistence(&config, Box::new(MockStoreHandle(Arc::clone(&mock))))
                .expect("pipeline");
        pipeline
            .heartbeat(DaemonState {
                events_dropped: 9,
                ..DaemonState::default()
            })
            .expect("heartbeat control");

        let retry_at = wait_for_health(&pipeline, |health| match health {
            StoreHealth::Backoff { retry_at, .. } => Some(retry_at),
            StoreHealth::Healthy | StoreHealth::Recovering => None,
        });
        assert!(!pipeline.is_finished());
        pipeline
            .retry_store_at(retry_at)
            .expect("force due recovery");
        wait_for_health(&pipeline, |health| {
            matches!(health, StoreHealth::Healthy).then_some(())
        });
        pipeline.shutdown().expect("shutdown");

        let states = &mock.lock().expect("mock store").states;
        assert_eq!(states.len(), 2);
        assert_eq!(
            states[1].as_ref().map(|state| state.events_dropped),
            Some(9)
        );
    }

    #[test]
    fn failed_batch_stays_in_the_live_pipeline_and_recovers_with_latest_state() {
        let mut config = Config::default();
        config.capture.sources = vec![CaptureSource::App];
        let mock = Arc::new(Mutex::new(MockStore {
            results: VecDeque::from([Ok(0), Err("disk full".to_owned()), Ok(MAX_BATCH_EVENTS)]),
            states: Vec::new(),
            event_batches: Vec::new(),
        }));
        let mut pipeline =
            Pipeline::store_with_persistence(&config, Box::new(MockStoreHandle(Arc::clone(&mock))))
                .expect("pipeline");
        pipeline
            .heartbeat(DaemonState {
                events_dropped: 11,
                ..DaemonState::default()
            })
            .expect("initial heartbeat");
        wait_for_calls(&mock, 1);

        for _ in 0..MAX_BATCH_EVENTS {
            pipeline
                .sender()
                .send(raw("app.launch", EventData::AppLaunch(EmptyData {})))
                .expect("app event");
        }
        let retry_at = wait_for_health(&pipeline, |health| match health {
            StoreHealth::Backoff { retry_at, .. } => Some(retry_at),
            StoreHealth::Healthy | StoreHealth::Recovering => None,
        });
        assert!(!pipeline.is_finished());

        pipeline
            .retry_store_at(retry_at)
            .expect("force due recovery");
        wait_for_health(&pipeline, |health| {
            matches!(health, StoreHealth::Healthy).then_some(())
        });
        pipeline.shutdown().expect("shutdown");

        let mock = mock.lock().expect("mock store");
        assert_eq!(mock.event_batches[1].len(), MAX_BATCH_EVENTS);
        assert_eq!(mock.event_batches[2].len(), MAX_BATCH_EVENTS);
        assert_eq!(
            mock.states[2].as_ref().map(|state| state.events_dropped),
            Some(11)
        );
    }

    struct MockStore {
        results: VecDeque<Result<usize, String>>,
        states: Vec<Option<DaemonState>>,
        event_batches: Vec<Vec<Event>>,
    }

    struct MockStoreHandle(Arc<Mutex<MockStore>>);

    impl StorePersistence for MockStoreHandle {
        fn persist(
            &mut self,
            events: &[Event],
            state: Option<&DaemonState>,
        ) -> Result<usize, String> {
            let mut mock = self.0.lock().expect("mock store");
            mock.states.push(state.cloned());
            mock.event_batches.push(events.to_vec());
            mock.results.pop_front().unwrap_or(Ok(0))
        }
    }

    fn wait_for_calls(mock: &Arc<Mutex<MockStore>>, expected: usize) {
        for _ in 0..100 {
            if mock.lock().expect("mock store").states.len() >= expected {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("pipeline store did not receive {expected} calls");
    }

    fn wait_for_health<T>(pipeline: &Pipeline, select: impl Fn(StoreHealth) -> Option<T>) -> T {
        for _ in 0..100 {
            if let Some(value) = select(pipeline.store_health().expect("store health")) {
                return value;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("pipeline store health did not reach the expected state");
    }

    fn raw(event_type: &str, data: EventData) -> zanei_collector::RawEvent {
        let window = (!event_type.starts_with("app.")).then_some(Window {
            title: None,
            id: None,
        });
        zanei_collector::RawEvent {
            observed_at: None,
            source: "test.collector".to_owned(),
            event_type: event_type.to_owned(),
            app: App {
                name: "Example".to_owned(),
                bundle_id: Some("dev.example.App".to_owned()),
                pid: Some(1),
            },
            window,
            element: None,
            data,
            capture_context: Default::default(),
        }
    }

    fn input_text(text: &str) -> EventData {
        EventData::InputKey(InputKeyData {
            kind: InputKeyKind::Text,
            modifiers: Vec::new(),
            count: 1,
            combo: None,
            text: Some(text.to_owned()),
            field_kind: None,
        })
    }
}
