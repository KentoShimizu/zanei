use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use serde_json::{Value, json};
use zanei_core::{
    RawEvent,
    config::Config,
    meeting::{MeetingRequest, MeetingState},
    schema::EventData,
    store::DaemonState,
};

use super::{
    super::{super::pipeline::Pipeline, Phase},
    Harness, READY, RECORDING, SEGMENT, ZOOM, start,
};

/// A call offered at 0 s and accepted, with the host lines until one of type `until`.
fn recording(on_start: Option<&str>, until: &str) -> (Harness, Value, Vec<Value>) {
    let mut harness = Harness::new(Some(READY));
    if let Some(on_start) = on_start {
        harness.write("on_start", on_start);
    }
    let call_id = harness.offered(ZOOM, None, 0);
    let record = MeetingRequest::Record(call_id.clone());
    harness.meeting.handle(record, harness.now(5));
    let lines = harness.wait(5, |lines| lines.iter().any(|line| line["type"] == until));
    assert_eq!(lines[0]["type"], "recording", "{lines:?}");
    (harness, json!(call_id), lines)
}

fn stopped(harness: &mut Harness, at: u64) -> String {
    let lines = harness.wait(at, |lines| {
        lines.iter().any(|line| line["type"] == "recording_stopped")
    });
    lines.last().expect("line")["reason"]
        .as_str()
        .expect("reason")
        .to_owned()
}

impl Harness {
    fn write(&self, name: &str, content: &str) {
        fs::write(self.directory.path().join(name), content).expect("helper file");
    }

    fn commands(&self) -> String {
        fs::read_to_string(self.directory.path().join("commands")).unwrap_or_default()
    }
}

#[test]
fn an_accepted_call_is_recorded_through_the_pipeline_until_the_user_stops_it() {
    let (mut harness, call_id, _) = recording(None, "recording");
    let commands = harness.commands();
    assert!(
        commands.contains(&format!(
            r#"{{"type":"start","call_id":{call_id},"pids":[42],"locale":"ja-JP"}}"#
        )),
        "{commands}"
    );
    let sent: Vec<RawEvent> = harness.events.try_iter().collect();
    assert_eq!(
        sent.iter()
            .map(|raw| raw.event_type.as_str())
            .collect::<Vec<_>>(),
        ["transcript.start", "transcript.segment"]
    );
    assert_eq!(
        sent[0].window,
        start(ZOOM, None).window,
        "the call's window names the start"
    );
    assert!(
        matches!(&sent[1].data, EventData::TranscriptSegment(segment) if segment.text.as_deref() == Some("hello"))
    );
    assert!(matches!(
        harness.meeting.report().state,
        MeetingState::Recording { .. }
    ));

    let stop = MeetingRequest::Stop(serde_json::from_value(call_id.clone()).expect("call id"));
    harness.meeting.handle(stop, harness.now(6));
    assert_eq!(stopped(&mut harness, 6), "user_stopped");
    assert_eq!(harness.sent(), ["transcript.stop UserStopped"]);
    assert_eq!(harness.meeting.report().state, MeetingState::Idle);
    // The call goes on, but it is not offered or recorded again.
    assert_eq!(
        harness.refusal(&serde_json::from_value(call_id).expect("call id")),
        "not_active"
    );
}

#[test]
fn the_helper_stopping_on_its_own_is_the_users_stop_and_its_failures_are_not() {
    for (on_start, reason, stop) in [
        (
            r#"echo '{"type":"stopped"}'"#,
            "user_stopped",
            "UserStopped",
        ),
        ("exit 3", "capture_failed", "CaptureFailed"),
        ("echo not-json", "capture_failed", "CaptureFailed"),
        (
            r#"echo '{"type":"failed","reason":"transcriber_failed"}'"#,
            "transcriber_failed",
            "TranscriberFailed",
        ),
    ] {
        let on_start = format!("echo '{RECORDING}'; {on_start}");
        let (harness, _, lines) = recording(Some(&on_start), "recording_stopped");
        assert_eq!(lines.last().expect("stop")["reason"], reason, "{on_start}");
        assert_eq!(
            harness.sent(),
            [
                "transcript.start".to_owned(),
                format!("transcript.stop {stop}")
            ]
        );
        assert_eq!(harness.meeting.report().state, MeetingState::Idle);
    }
}

#[test]
fn a_pause_or_an_exclusion_stops_transcription_with_its_reason() {
    let excluded = Config::from_toml(&format!(
        "[capture]\nsources = [\"transcript\"]\n[filter]\nexclude_apps = [\"{ZOOM}\"]"
    ))
    .expect("config");
    for (reason, stop) in [
        ("paused", "Paused"),
        ("excluded", "Excluded"),
        ("shutdown", "Shutdown"),
    ] {
        let (mut harness, _, _) = recording(None, "recording");
        harness.sent();
        match reason {
            "paused" => harness.meeting.set_paused(true, harness.now(6)),
            "excluded" => harness.meeting.reconfigure(&excluded, harness.now(6)),
            // The recorder's exit, on a signal or the parent's stdin closing: the helper's last
            // segments are collected before the stop.
            _ => {
                harness.write(
                    "on_stop",
                    &format!("echo '{SEGMENT}'; echo '{{\"type\":\"stopped\"}}'; exit 0"),
                );
                harness.meeting.shutdown();
                assert_eq!(
                    harness.sent(),
                    ["transcript.segment", "transcript.stop Shutdown"]
                );
                assert_eq!(harness.lines()[0]["reason"], "shutdown");
                assert!(harness.meeting.calls.is_empty() && harness.meeting.session.is_none());
                continue;
            }
        }
        assert_eq!(stopped(&mut harness, 6), reason);
        assert_eq!(harness.sent(), [format!("transcript.stop {stop}")]);
        assert!(
            harness.meeting.calls.is_empty(),
            "the call ends with its transcription"
        );
    }
}

#[test]
fn a_helper_that_does_not_stop_is_killed_after_five_seconds() {
    let (mut harness, call_id, _) = recording(None, "recording");
    harness.write("on_stop", ":");
    let stop = MeetingRequest::Stop(serde_json::from_value(call_id).expect("call id"));
    harness.meeting.handle(stop, harness.now(10));
    harness.at(14, []);
    assert!(harness.lines().is_empty());
    harness.at(15, []);
    assert_eq!(harness.lines()[0]["reason"], "user_stopped");
}

#[test]
fn a_call_whose_start_the_pipeline_cannot_take_records_nothing_more() {
    let mut harness = Harness::new(Some(READY));
    harness.meeting.events = std::sync::mpsc::sync_channel(0).0;
    let call_id = harness.offered(ZOOM, None, 0);
    harness
        .meeting
        .handle(MeetingRequest::Record(call_id), harness.now(5));
    let lines = harness.wait(5, |lines| !lines.is_empty());
    assert_eq!(
        (&lines[0]["type"], &lines[0]["reason"]),
        (&json!("recording_stopped"), &json!("capture_failed"))
    );
    assert_eq!(
        harness.meeting.dropped(),
        1,
        "only the start was offered to the pipeline"
    );
}

#[test]
fn a_pause_stops_transcription_while_a_failing_store_holds_the_flush() {
    let (mut harness, _, _) = recording(None, "recording");
    let healthy = Arc::new(AtomicBool::new(false));
    let pipeline =
        Pipeline::failing_store(&Config::default(), Arc::clone(&healthy)).expect("pipeline");
    pipeline
        .heartbeat(DaemonState::default())
        .expect("a write that fails");
    while pipeline.store_health().expect("health").accepts_intake() {
        std::thread::yield_now();
    }

    harness.meeting.set_paused(true, Instant::now());
    let mut stopped = Vec::new();
    pipeline
        .flush_while(|| {
            harness.meeting.tick(Instant::now());
            stopped.extend(harness.lines());
            if !stopped.is_empty() && !healthy.swap(true, Ordering::Relaxed) {
                let later = Instant::now() + std::time::Duration::from_secs(60);
                pipeline.retry_store_at(later).expect("recover the store");
            }
        })
        .expect("flush after the store recovers");

    assert_eq!(stopped[0]["reason"], "paused", "{stopped:?}");
    assert!(
        harness
            .sent()
            .contains(&"transcript.stop Paused".to_owned())
    );
}

#[test]
fn without_a_host_the_helper_asks_and_a_decline_records_nothing() {
    let config = Config::from_toml("[capture]\nsources = [\"transcript\"]").expect("config");
    for (consent, recorded) in [("accepted", true), ("declined", false)] {
        let mut harness = Harness::with(&config, Some(READY), false);
        let line = format!("{{\"type\":\"consent\",\"decision\":\"{consent}\"}}\n");
        harness.write("consent", &line);
        harness.at(0, [start(ZOOM, None)]);
        let settled = |harness: &Harness| {
            let phase = harness
                .meeting
                .calls
                .values()
                .next()
                .map(|call| &call.phase);
            let recording = |phase: &Phase| {
                matches!(
                    phase,
                    Phase::Transcribing {
                        started_at: Some(_),
                        ..
                    }
                )
            };
            phase.is_some_and(|phase| matches!(phase, Phase::NotRecording) || recording(phase))
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !settled(&harness) {
            assert!(Instant::now() < deadline, "no consent");
            harness.at(5, []);
        }
        let ask = r#"{"type":"ask","app":"us.zoom.xos"}"#;
        assert!(
            harness.commands().starts_with(ask),
            "{}",
            harness.commands()
        );
        let state = harness.meeting.report().state;
        assert_eq!(
            matches!(state, MeetingState::Recording { .. }),
            recorded,
            "{consent}"
        );
        assert_eq!(
            harness.meeting.session.is_some(),
            recorded,
            "a declining helper is closed"
        );
    }
}

#[test]
fn only_a_recorder_without_a_host_runs_its_sessions_standalone() {
    let config = Config::from_toml("[capture]\nsources = [\"transcript\"]").expect("config");
    // Standalone, the session that asks is declined and `record` starts a second one.
    for (host, sessions) in [
        (false, "session --standalone\n".repeat(2)),
        (true, "session\n".to_owned()),
    ] {
        let mut harness = Harness::with(&config, Some(READY), host);
        harness.write(
            "consent",
            "{\"type\":\"consent\",\"decision\":\"declined\"}\n",
        );
        harness.at(0, [start(ZOOM, None)]);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let offered = |harness: &Harness| {
            let phase = &harness.meeting.calls.values().next().expect("call").phase;
            matches!(phase, Phase::NotRecording)
                || host && matches!(phase, Phase::AwaitingConsent { .. })
        };
        harness.at(5, []);
        while !offered(&harness) {
            assert!(Instant::now() < deadline, "no decision");
            harness.at(5, []);
        }
        let call_id = harness.call_of(ZOOM);
        harness
            .meeting
            .handle(MeetingRequest::Record(call_id), harness.now(5));
        let logged =
            || fs::read_to_string(harness.directory.path().join("sessions")).unwrap_or_default();
        while logged().len() < sessions.len() {
            assert!(Instant::now() < deadline, "{host}: {}", logged());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(logged(), sessions, "host: {host}");
    }
}

#[test]
fn the_helper_is_run_only_with_arguments_it_accepts() {
    let config = "[capture]\nsources = [\"transcript\"]\n[meeting]\nlocale = \"en-US\"";
    let config = Config::from_toml(config).expect("config");
    let mut harness = Harness::with(&config, Some(super::NO_MICROPHONE), false);
    harness.write("on_prepare", "touch prepared");
    harness.meeting.prepare_missing();
    if let Some(child) = harness.meeting.preparing.as_mut() {
        child.wait().expect("prepare exits");
    }
    let directory = harness.directory.path();
    assert!(directory.join("prepared").exists(), "prepare --locale");
    let errors = fs::read_to_string(directory.join("usage_errors")).unwrap_or_default();
    assert_eq!(errors, "", "status and prepare arguments");
}

#[test]
fn prepare_rereads_the_status_the_helper_leaves() {
    let mut harness = Harness::new(Some(super::NO_MICROPHONE));
    harness
        .meeting
        .handle(MeetingRequest::Prepare, harness.now(0));
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    let available = zanei_core::meeting::MeetingAvailability::Available;
    while harness.meeting.report().availability != available {
        assert!(
            Instant::now() < deadline,
            "prepare never updated the status"
        );
        harness.at(0, []);
    }
}

#[test]
fn a_prepare_still_running_is_killed_when_the_recorder_exits() {
    let mut harness = Harness::new(Some(super::NO_MICROPHONE));
    harness.write("on_prepare", "exec sleep 60");
    harness
        .meeting
        .handle(MeetingRequest::Prepare, harness.now(0));
    harness.at(1, []);
    let pid = harness
        .meeting
        .preparing
        .as_ref()
        .expect("prepare runs")
        .id();

    harness.meeting.shutdown();

    assert!(harness.meeting.preparing.is_none());
    let alive = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status();
    assert!(
        !alive.expect("kill -0").success(),
        "prepare (pid {pid}) is left running"
    );
}

#[test]
fn a_start_asks_only_for_what_a_mac_that_can_transcribe_is_missing() {
    let old_os = r#"{"locale":"ja-JP","os_supported":false,"transcriber_available":false,"locale_status":"unsupported","microphone":"not_determined","audio_capture":"not_determined"}"#;
    for (status, asks) in [
        (Some(super::NO_MICROPHONE), true),
        (Some(READY), false),
        (Some(old_os), false),
        (None, false),
    ] {
        let mut harness = Harness::new(status);
        harness.write("on_prepare", "touch prepared");
        harness.meeting.prepare_missing();
        if let Some(child) = harness.meeting.preparing.as_mut() {
            child.wait().expect("prepare exits");
        }
        let prepared = harness.directory.path().join("prepared").exists();
        assert_eq!(prepared, asks, "{status:?}");
    }
}
