use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tempfile::TempDir;
use time::OffsetDateTime;
use zanei_core::{
    RawEvent,
    config::Config,
    meeting::{
        MeetingAvailability, MeetingRequest, MeetingState,
        MeetingUnavailable::{HelperUnavailable, SourceOff},
    },
    normalize::normalize,
    privacy::PairedUses,
    schema::{
        App, CallId, CaptureContext, EmptyData, EventData, TranscriptStartData, TranscriptStopData,
        TranscriptStopReason, Window,
    },
    store::{QueryFilter, StoreReader, StoreWriter},
};

use super::{
    super::{collectors::recorded_open_starts, pipeline::Pipeline},
    Meeting,
};

mod transcription;

const READY: &str = r#"{"locale":"ja-JP","os_supported":true,"transcriber_available":true,"locale_status":"installed","microphone":"granted","audio_capture":"granted"}"#;
const NO_MICROPHONE: &str = r#"{"locale":"ja-JP","os_supported":true,"transcriber_available":true,"locale_status":"installed","microphone":"not_determined","audio_capture":"granted"}"#;
const ZOOM: &str = "us.zoom.xos";
const CHROME: &str = "com.google.Chrome";
const SAFARI: &str = "com.apple.Safari";
const VOICE_MEMOS: &str = "com.apple.VoiceMemos";
const MEET: &str = "https://meet.google.com/abc";
const RECORDING: &str = r#"{"type":"recording"}"#;
const SEGMENT: &str =
    r#"{"type":"segment","side":"others","start_host_time":1,"end_host_time":2,"text":"hello"}"#;
/// The fake helper; the session logs every command it gets to `commands`. It takes only the
/// arguments `Mode(arguments:)` in `helpers/zanei-meeting/Sources/MeetingCore/Capture.swift`
/// takes; any other is a usage error there, so here it fails and is logged to `usage_errors`.
const HELPER: &str = r#"case "$*" in
status|"status --locale "?*) cat status ;;
prepare|"prepare --locale "?*) . ./on_prepare ;;
session|"session --standalone") echo "$*" >> sessions
  while read -r line; do
  echo "$line" >> commands
  case "$line" in
    *'"type":"ask"'*) cat consent ;;
    *'"type":"start"'*) . ./on_start ;;
    *'"type":"stop"'*) . ./on_stop ;;
  esac
done ;;
*) echo "$*" >> usage_errors; exit 64 ;;
esac
"#;

/// A recorder started with `--host-events` (or without, `host: false`), with a helper next to it
/// that reports `status` (none: no helper), driven by call signals and a clock in seconds. The
/// helper's session logs its arguments to `sessions`, answers `ask` with the file `consent`, and
/// runs `on_start` and `on_stop`.
struct Harness {
    meeting: Meeting,
    signals: mpsc::Sender<RawEvent>,
    /// What the meeting sent the pipeline.
    events: mpsc::Receiver<RawEvent>,
    origin: Instant,
    /// The helper and the host's stdout, of which `read` lines were taken.
    directory: TempDir,
    read: usize,
}

impl Harness {
    fn new(status: Option<&str>) -> Self {
        let config = "[capture]\nsources = [\"transcript\"]";
        Self::with(&Config::from_toml(config).expect("config"), status, true)
    }

    fn with(config: &Config, status: Option<&str>, host: bool) -> Self {
        let directory = TempDir::new().expect("helper directory");
        let write = |name: &str, content: &str| {
            fs::write(directory.path().join(name), content).expect("helper file");
        };
        write("ready", READY);
        write("on_prepare", "cp ready status");
        write(
            "consent",
            "{\"type\":\"consent\",\"decision\":\"accepted\"}\n",
        );
        write("on_start", &format!("echo '{RECORDING}'; echo '{SEGMENT}'"));
        write("on_stop", "echo '{\"type\":\"stopped\"}'; exit 0");
        let helper = status.map(|status| {
            write("status", status);
            let path = directory.path().join("zanei-meeting");
            let script = format!("#!/bin/sh\ncd '{}'\n{HELPER}", directory.path().display());
            fs::write(&path, script).expect("helper script");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
            path
        });
        let (signals, receiver) = mpsc::channel();
        let (sender, events) = mpsc::sync_channel(64);
        let stdout = fs::File::create(directory.path().join("stdout")).expect("host stdout");
        let host = host.then(|| Box::new(stdout) as super::HostOutput);
        let meeting = Meeting::new(config, host, helper, receiver, sender);
        Self {
            meeting,
            signals,
            events,
            origin: Instant::now(),
            directory,
            read: 0,
        }
    }

    fn now(&self, seconds: u64) -> Instant {
        self.origin + Duration::from_secs(seconds)
    }

    fn at(&mut self, seconds: u64, signals: impl IntoIterator<Item = RawEvent>) {
        signals
            .into_iter()
            .for_each(|raw| self.signals.send(raw).expect("signal"));
        self.meeting.tick(self.now(seconds));
    }

    /// Ticks at `seconds` until the host lines so far satisfy `done`, as the helper answers.
    fn wait(&mut self, seconds: u64, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let (mut lines, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(5));
        while !done(&lines) {
            assert!(
                Instant::now() < deadline,
                "the helper did not answer: {lines:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
            self.at(seconds, []);
            lines.extend(self.lines());
        }
        lines
    }

    /// The `type` of each event sent to the pipeline, with its reason when it has one.
    fn sent(&self) -> Vec<String> {
        let event = |raw: RawEvent| match raw.data {
            EventData::TranscriptStop(stop) => format!("{} {:?}", raw.event_type, stop.reason),
            _ => raw.event_type,
        };
        self.events.try_iter().map(event).collect()
    }

    fn lines(&mut self) -> Vec<Value> {
        let text = fs::read_to_string(self.directory.path().join("stdout")).expect("stdout");
        let text = &text[std::mem::replace(&mut self.read, text.len())..];
        text.lines()
            .map(|line| serde_json::from_str(line).expect("JSON line"))
            .collect()
    }

    fn offered(&mut self, bundle_id: &str, url: Option<&str>, at: u64) -> CallId {
        self.at(at, [start(bundle_id, url)]);
        self.at(at + 5, []);
        let line = self.lines().pop().expect("an offer");
        assert_eq!(line["type"], "call_detected", "{line}");
        CallId::parse(line["call_id"].as_str().expect("call id")).expect("call id")
    }

    fn refusal(&mut self, call_id: &CallId) -> String {
        let now = self.now(0);
        self.meeting
            .handle(MeetingRequest::Record(call_id.clone()), now);
        let lines = self.lines();
        assert_eq!(
            (lines.len(), &lines[0]["type"]),
            (1, &json!("record_refused"))
        );
        lines[0]["reason"].as_str().expect("reason").to_owned()
    }

    fn call_of(&self, bundle_id: &str) -> CallId {
        let mut calls = self.meeting.calls.values();
        calls
            .find(|call| call.app.bundle_id == bundle_id)
            .expect("call")
            .id
            .clone()
    }
}

fn closed(call_id: &CallId, reason: &str) -> Value {
    json!({ "type": "call_closed", "call_id": call_id, "reason": reason })
}

fn start(bundle_id: &str, url: Option<&str>) -> RawEvent {
    RawEvent {
        observed_at: None,
        source: "macos.coreaudio".to_owned(),
        event_type: "audio_input.start".to_owned(),
        app: App {
            name: bundle_id.to_owned(),
            bundle_id: Some(bundle_id.to_owned()),
            pid: Some(42),
        },
        window: Some(Window {
            title: Some("Weekly".to_owned()),
            id: Some(7),
        }),
        element: None,
        data: EventData::AudioInputStart(EmptyData {}),
        capture_context: CaptureContext {
            url: url.map(Into::into),
            surface: None,
        },
    }
}

fn stop(bundle_id: &str) -> RawEvent {
    let data = EventData::AudioInputStop(EmptyData {});
    let event_type = data.event_type().to_owned();
    RawEvent {
        event_type,
        window: None,
        data,
        ..start(bundle_id, None)
    }
}

#[test]
fn offers_any_app_after_five_seconds_of_input_unless_a_filter_excludes_it() {
    let config =
        "[capture]\nsources = [\"transcript\"]\n[filter]\nexclude_apps = [\"us.zoom.xos\"]";
    let config = Config::from_toml(config).expect("config");
    let mut harness = Harness::with(&config, Some(READY), true);
    harness.at(0, [start(ZOOM, None)]);
    harness.at(1, [start(VOICE_MEMOS, None)]);
    harness.at(5, []);
    assert!(harness.lines().is_empty());

    harness.at(6, []);
    let lines = harness.lines();
    let (call_id, expires_at) = (&lines[0]["call_id"], &lines[0]["expires_at"]);
    let expected = json!({
        "type": "call_detected",
        "call_id": call_id,
        "app": { "name": VOICE_MEMOS, "bundle_id": VOICE_MEMOS },
        "site": null,
        "expires_at": expires_at,
    });
    assert_eq!(lines, [expected]);
    let awaiting = harness.meeting.report().state;
    assert!(matches!(awaiting, MeetingState::AwaitingConsent { .. }));
    assert_eq!(
        harness.meeting.calls.len(),
        1,
        "the excluded app made no call"
    );
}

#[test]
fn a_browser_call_is_offered_for_any_page_and_never_without_its_page() {
    let mut harness = Harness::new(Some(READY));
    // Without the page, its site exclusions and private windows cannot be checked.
    harness.at(0, [start(CHROME, None), start(SAFARI, None)]);
    harness.at(10, []);
    assert!(harness.lines().is_empty());
    assert!(harness.meeting.calls.is_empty(), "nothing to record later");

    harness.at(10, [start(CHROME, Some("https://video.example.com/room"))]);
    harness.at(15, []);
    let lines = harness.lines();
    assert_eq!(
        (&lines[0]["type"], &lines[0]["site"]),
        (&json!("call_detected"), &json!("video.example.com"))
    );
}

#[test]
fn an_offer_lapses_after_two_minutes_and_its_call_after_a_minute_without_input() {
    let mut harness = Harness::new(Some(READY));
    harness.at(0, [start(ZOOM, None)]);
    harness.at(4, [stop(ZOOM)]);
    harness.at(10, []);
    assert!(
        harness.lines().is_empty(),
        "a use under five seconds is no call"
    );

    let call_id = harness.offered(ZOOM, None, 20);
    harness.at(30, [stop(ZOOM)]);
    harness.at(89, [start(ZOOM, None)]);
    harness.at(144, [stop(ZOOM)]);
    assert!(
        harness.lines().is_empty(),
        "a mute under a minute keeps the call"
    );
    harness.at(145, []);
    assert_eq!(harness.lines(), [closed(&call_id, "expired")]);
    assert_eq!(harness.meeting.report().state, MeetingState::Idle);
    // The call goes on, so `record` still transcribes it, until the call ends.
    let record = MeetingRequest::Record(call_id.clone());
    harness.meeting.handle(record, harness.now(145));
    assert_eq!(
        harness.wait(145, |lines| !lines.is_empty())[0]["type"],
        "recording"
    );

    harness.at(203, []);
    assert!(harness.lines().is_empty());
    let stopped = harness.wait(204, |lines| !lines.is_empty());
    let expected =
        json!({ "type": "recording_stopped", "call_id": call_id, "reason": "call_ended" });
    assert_eq!(stopped, [expected]);
    assert_eq!(harness.refusal(&call_id), "not_active");
}

#[test]
fn a_second_call_is_not_offered_while_one_is() {
    let mut harness = Harness::new(Some(READY));
    harness.offered(ZOOM, None, 0);
    harness.at(10, [start("com.microsoft.teams2", None)]);
    harness.at(20, []);
    assert!(harness.lines().is_empty());
    let teams = harness.call_of("com.microsoft.teams2");
    assert_eq!(harness.refusal(&teams), "busy");
}

#[test]
fn a_pause_and_an_exclusion_close_the_offer() {
    let mut harness = Harness::new(Some(READY));
    let paused = harness.offered(ZOOM, None, 0);
    harness.meeting.set_paused(true, harness.now(0));
    assert_eq!(harness.lines(), [closed(&paused, "paused")]);
    assert_eq!(harness.refusal(&paused), "not_active");
    harness.meeting.set_paused(false, harness.now(0));

    let excluded = harness.offered(CHROME, Some(MEET), 10);
    let config =
        "[capture]\nsources = [\"transcript\"]\n[filter]\nexclude_websites = [\"google.com\"]";
    let config = Config::from_toml(config).expect("config");
    harness.meeting.reconfigure(&config, harness.now(20));
    assert_eq!(harness.lines(), [closed(&excluded, "excluded")]);
    harness.at(30, [start(CHROME, Some(MEET))]);
    harness.at(40, []);
    assert!(harness.lines().is_empty());
}

#[test]
fn nothing_is_offered_while_transcription_is_off_unavailable_or_unpermitted() {
    let off = Config::from_toml("[capture]\nsources = [\"audio_input\"]").expect("config");
    for (mut harness, availability) in [
        (Harness::with(&off, Some(READY), true), Some(SourceOff)),
        (Harness::new(None), Some(HelperUnavailable)),
        (Harness::new(Some(NO_MICROPHONE)), None),
    ] {
        harness.at(0, [start(ZOOM, None)]);
        harness.at(5, []);
        assert!(harness.lines().is_empty());
        let reported = harness.meeting.report().availability;
        match availability {
            Some(reason) => assert_eq!(reported, MeetingAvailability::Unavailable(reason)),
            None => {
                assert!(matches!(reported, MeetingAvailability::ActionRequired(_)));
                let call_id = harness.call_of(ZOOM);
                assert_eq!(harness.refusal(&call_id), "permission_missing");
            }
        }
    }
}

#[test]
fn granting_or_revoking_a_permission_after_start_changes_whether_a_call_is_offered() {
    let mut harness = Harness::new(Some(NO_MICROPHONE));
    let status = harness.directory.path().join("status");
    fs::write(&status, READY).expect("granted");
    harness.offered(ZOOM, None, 0);
    assert_eq!(
        harness.meeting.report().availability,
        MeetingAvailability::Available
    );

    harness.meeting.set_paused(true, harness.now(0));
    harness.meeting.set_paused(false, harness.now(0));
    harness.lines();
    fs::write(&status, NO_MICROPHONE).expect("revoked");
    harness.at(10, [start(ZOOM, None)]);
    harness.at(15, []);
    assert!(harness.lines().is_empty());
    let revoked = harness.meeting.report().availability;
    assert!(matches!(revoked, MeetingAvailability::ActionRequired(_)));
}

#[test]
fn a_start_closes_the_calls_left_open_as_interrupted_whatever_is_captured_now() {
    let policy = r#"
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
"#;
    let on = "[capture]\nsources = [\"transcript\"]\n";
    let settings = [
        "[capture]\nsources = [\"app\"]".to_owned(),
        format!("{on}[filter]\nexclude_apps = [\"{CHROME}\"]"),
        format!("{on}{policy}"),
    ];
    for now in &settings {
        let config = Config::from_toml(now).expect("config");
        let directory = TempDir::new().expect("store directory");
        let path = directory.path().join("store.sqlite");
        let mut writer = StoreWriter::open(&path).expect("store");
        let (open, closed) = (CallId::generate(), CallId::generate());
        for (call_id, stopped) in [(&open, false), (&closed, true)] {
            let opened = TranscriptStartData {
                call_id: call_id.clone(),
                locale: "ja-JP".to_owned(),
                site: Some("meet.google.com".to_owned()),
            };
            let stop = TranscriptStopData {
                call_id: call_id.clone(),
                reason: TranscriptStopReason::UserStopped,
            };
            let mut events = vec![EventData::TranscriptStart(opened)];
            events.extend(stopped.then_some(EventData::TranscriptStop(stop)));
            for data in events {
                let event_type = data.event_type().to_owned();
                let raw = RawEvent {
                    event_type,
                    data,
                    window: None,
                    ..start(CHROME, None)
                };
                let event = normalize(raw, OffsetDateTime::now_utc(), 0)
                    .expect("event")
                    .event;
                writer.append(&event).expect("stored");
            }
        }
        writer
            .request_meeting(&MeetingRequest::Prepare)
            .expect("queue prepare");
        let writer = Arc::new(Mutex::new(writer));
        let reader = StoreReader::open(&path).expect("reader");

        // As the recorder starts: the open starts pair the pipeline's stops and are closed.
        let (uses, calls) = recorded_open_starts(&reader, 48).expect("open starts");
        let paired = PairedUses::new(&uses).with_calls(calls.keys());
        let mut pipeline = Pipeline::store(&config, Arc::clone(&writer), paired).expect("pipeline");
        Meeting::start(&config, false, &mut pipeline, (&writer, &calls)).expect("start");
        pipeline.shutdown().expect("flush");

        let left = writer.lock().expect("writer").take_meeting_requests();
        assert_eq!(
            left.expect("queue"),
            Vec::new(),
            "requests for an earlier recorder"
        );
        let filter = QueryFilter {
            types: vec!["transcript.stop".to_owned()],
            ..QueryFilter::default()
        };
        let stops = reader.query(&filter, 48).expect("query").events;
        let stops: Vec<_> = stops.into_iter().map(|event| event.data).collect();
        let interrupted = TranscriptStopData {
            call_id: open,
            reason: TranscriptStopReason::Interrupted,
        };
        assert_eq!(stops.len(), 2, "{now}: {stops:?}");
        assert_eq!(stops[1], EventData::TranscriptStop(interrupted), "{now}");
    }
}
