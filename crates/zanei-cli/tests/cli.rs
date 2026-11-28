use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use tempfile::TempDir;
use time::OffsetDateTime;
use zanei_core::config::Config;
use zanei_core::meeting::MeetingRequest;
use zanei_core::normalize::normalize;
use zanei_core::schema::{App, CallId, EmptyData, EventData, KNOWN_EVENT_TYPES, RawEvent};
use zanei_core::store::{
    DaemonState, PAUSE_INDEFINITE, QueryFilter, StoreFormat, StoreReader, StoreWriter,
};
use zanei_core::timeline::MIN_TIMELINE_TOKEN_BUDGET_TOKENS;

mod support;

use support::{
    Fixture, STORE_KEY_FILE_ENV, damaged_set_aside_store, read_key, set_aside_store_path,
    write_key_file,
};

const DAEMON_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const DAEMON_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[test]
fn query_timeline_and_export_read_fixture_store() {
    let fixture = Fixture::populated();

    let query = fixture
        .command()
        .args(["query", "--since", "1h", "--format", "json"])
        .output()
        .expect("query output");
    assert!(query.status.success());
    assert!(String::from_utf8_lossy(&query.stdout).contains("app.launch"));

    let timeline = fixture
        .command()
        .args(["timeline", "--since", "1h", "--format", "md"])
        .output()
        .expect("timeline output");
    assert!(timeline.status.success());
    assert!(String::from_utf8_lossy(&timeline.stdout).contains("FixtureApp"));

    let output = fixture.directory.path().join("export.jsonl");
    fixture
        .command()
        .args(["export", "--since", "1h", "--out"])
        .arg(&output)
        .assert()
        .success();
    assert!(
        fs::read_to_string(output)
            .expect("export")
            .contains("app.launch")
    );
}

#[test]
fn status_uses_the_owner_lock_instead_of_a_fresh_orphaned_heartbeat() {
    let fixture = Fixture::populated();
    let output = fixture
        .command()
        .args(["status", "--json"])
        .output()
        .expect("status output");

    assert_eq!(output.status.code(), Some(4));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(value["state"], "stopped");
    assert_eq!(value["running"], false);
    assert_eq!(value["instance"], serde_json::Value::Null);
    assert_eq!(value["mode"], serde_json::Value::Null);
    assert_eq!(value["events_captured"], KNOWN_EVENT_TYPES.len());
    assert_eq!(value["events_dropped"], 2);
    assert_eq!(value["collector_failures"]["eventtap"], 1);
    assert_eq!(value["degraded"], serde_json::json!({}));
    assert_eq!(value["capture"]["sources"][0], "app");
    assert!(value["store"]["size_bytes"].as_u64().is_some());
    assert_eq!(value["permissions_ok"], true);
}

#[test]
fn status_json_stdout_matches_integration_snapshot() {
    let fixture = Fixture::empty();
    let store_path = serde_json::to_string(&fixture.store.display().to_string())
        .expect("serialize empty fixture store path");
    let store_size = fs::metadata(&fixture.store)
        .expect("empty fixture store metadata")
        .len();
    let output = fixture
        .command()
        .args(["status", "--json"])
        .output()
        .expect("status JSON output");

    assert_eq!(output.status.code(), Some(4));
    let snapshot = format!(
        r#"{{
  "state": "stopped",
  "running": false,
  "paused": false,
  "paused_persisted": false,
  "since": null,
  "instance": null,
  "mode": null,
  "uptime_s": null,
  "events_captured": 0,
  "events_dropped": 0,
  "collector_failures": {{}},
  "last_event_ts": null,
  "heartbeat_freshness": "missing",
  "heartbeat_age_s": null,
  "last_event_age_s": null,
  "store_write_state": "stopped",
  "degraded": {{}},
  "store": {{
    "path": {},
    "size_bytes": {},
    "retention_hours": 48,
    "oldest_event_ts": null,
    "encryption": "sqlcipher",
    "retired_plaintext": []
  }},
  "capture": {{
    "sources": [
      "app"
    ],
    "text_content": false,
    "content_snapshot": false,
    "ocr": null
  }},
  "meeting": null,
  "permissions_ok": true
}}"#,
        store_path, store_size,
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("status JSON stdout"),
        format!("{snapshot}\n")
    );
}

#[test]
fn status_ignores_orphaned_heartbeat_retention() {
    let fixture = Fixture::populated();
    fs::write(
        &fixture.config,
        "[capture]\nsources = [\"app\"]\n\n[output]\nretention_hours = 1\n",
    )
    .expect("replace configured retention");

    let output = fixture
        .command()
        .args(["status", "--json"])
        .output()
        .expect("status output");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");

    assert_eq!(output.status.code(), Some(4));
    assert_eq!(value["store"]["retention_hours"], 1);
}

#[test]
fn meeting_commands_reach_the_running_recorder_and_are_refused_without_one() {
    let fixture = Fixture::populated();
    let call_id = CallId::generate();

    let refused = fixture
        .command()
        .args(["meeting", "record", call_id.as_str()])
        .output()
        .expect("meeting record without a recorder");
    assert_eq!(refused.status.code(), Some(4));
    assert_eq!(
        fixture
            .open_writer()
            .take_meeting_requests()
            .expect("queue"),
        []
    );

    let _store_owner = fixture.hold_store_owner();
    for arguments in [
        vec!["meeting", "record", call_id.as_str()],
        vec!["meeting", "stop", call_id.as_str()],
        vec!["meeting", "prepare"],
    ] {
        fixture.command().args(&arguments).assert().success();
    }
    assert_eq!(
        fixture
            .open_writer()
            .take_meeting_requests()
            .expect("queue"),
        [
            MeetingRequest::Record(call_id.clone()),
            MeetingRequest::Stop(call_id),
            MeetingRequest::Prepare,
        ]
    );
}

#[test]
fn status_ignores_orphaned_recorder_permissions() {
    let fixture = Fixture::populated();
    fixture.set_recorder_permissions(false);

    let output = fixture
        .command()
        .args(["status", "--json"])
        .output()
        .expect("status output");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");

    assert_eq!(output.status.code(), Some(4));
    assert_eq!(value["permissions_ok"], true);
}

#[test]
fn status_human_output_shows_text_content_opt_in_state() {
    let fixture = Fixture::populated();
    let output = fixture
        .command()
        .arg("status")
        .output()
        .expect("human status output");

    assert_eq!(output.status.code(), Some(4));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("STATE             stopped"));
    assert!(stdout.contains("INSTANCE          -"));
    assert!(stdout.contains("MODE              -"));
    assert!(
        stdout
            .contains("TEXT CONTENT      off (opt-in: zanei config set capture.text_content true)")
    );

    fs::write(
        &fixture.config,
        "[capture]\nsources = [\"app\"]\ntext_content = true\n",
    )
    .expect("opt-in config");
    let output = fixture
        .command()
        .arg("status")
        .output()
        .expect("opt-in human status output");

    assert_eq!(output.status.code(), Some(4));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("TEXT CONTENT      on (apps: exclude 6, sites: exclude 0)"));
    assert!(stdout.contains(
        "CONTENT SNAPSHOT  off (opt-in: zanei config set capture.content_snapshot true)"
    ));
}

#[test]
fn status_and_doctor_share_control_text_rendering_without_changing_json() {
    const COMPONENT: &str = "chrome\nforged\r\u{1b}[2J";
    const REASON: &str = "failed\r\n\u{1b}[31m";
    const VISIBLE_COMPONENT: &str = "chrome\\nforged\\r\\u{1b}[2J";
    const VISIBLE_REASON: &str = "failed\\r\\n\\u{1b}[31m";

    let fixture = Fixture::populated();
    let status = fixture
        .open_reader()
        .status()
        .expect("running recorder status");
    fixture
        .open_writer()
        .write_daemon_state(&DaemonState {
            pid: status.pid,
            started_at: status.started_at,
            instance_id: status.instance_id,
            mode: status.mode,
            heartbeat_at: status.heartbeat_at,
            retention_hours: status.retention_hours,
            events_captured: status.events_captured,
            events_dropped: status.events_dropped,
            last_event_ts: status.last_event_ts,
            degraded: BTreeMap::from([(COMPONENT.to_owned(), REASON.to_owned())]),
            collector_failures: BTreeMap::from([(COMPONENT.to_owned(), 3)]),
            capabilities: status.capabilities,
        })
        .expect("control text health fixture");
    let _store_owner = fixture.hold_store_owner();

    let status_human = fixture
        .command()
        .arg("status")
        .output()
        .expect("status human output");
    let doctor_human = fixture
        .command()
        .arg("doctor")
        .output()
        .expect("doctor human output");
    let status_json = fixture
        .command()
        .args(["status", "--json"])
        .output()
        .expect("status JSON output");
    let doctor_json = fixture
        .command()
        .args(["doctor", "--json"])
        .output()
        .expect("doctor JSON output");

    for output in [&status_human, &doctor_human, &status_json, &doctor_json] {
        assert!(output.status.success());
    }
    for output in [&status_human, &doctor_human] {
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(&format!("  {VISIBLE_COMPONENT}: 3")));
        assert!(stdout.contains(&format!("  {VISIBLE_COMPONENT}: {VISIBLE_REASON}")));
    }

    let status: serde_json::Value =
        serde_json::from_slice(&status_json.stdout).expect("status JSON");
    let doctor: serde_json::Value =
        serde_json::from_slice(&doctor_json.stdout).expect("doctor JSON");
    assert_eq!(status["degraded"][COMPONENT], REASON);
    assert_eq!(status["collector_failures"][COMPONENT], 3);
    assert_eq!(doctor["health"]["degraded"], status["degraded"]);
    assert_eq!(
        doctor["health"]["collector_failures"],
        status["collector_failures"]
    );
}

#[test]
fn status_reports_a_corrupt_store_without_overwriting_it() {
    let fixture = Fixture::empty();
    let corrupt_header = b"not a sqlite store\n";
    fs::write(&fixture.store, corrupt_header).expect("corrupt fixture store header");

    let output = fixture
        .command()
        .args(["status", "--json"])
        .output()
        .expect("corrupt store JSON status");

    assert_eq!(output.status.code(), Some(1));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(value["state"], "store_corrupt");
    assert_eq!(value["running"], false);
    assert_eq!(value["events_captured"], serde_json::Value::Null);
    assert!(value["degraded"]["store"].as_str().is_some());
    assert_eq!(
        fs::read(&fixture.store).expect("preserved corrupt store"),
        corrupt_header
    );

    let human = fixture
        .command()
        .arg("status")
        .output()
        .expect("corrupt store human status");
    assert_eq!(human.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&human.stdout).contains("STATE             store_corrupt"));
    assert_eq!(
        fs::read(&fixture.store).expect("preserved corrupt store after human status"),
        corrupt_header
    );
}

#[test]
fn relevant_help_describes_every_option_and_config_init() {
    let cases: &[(&[&str], &[&str])] = &[
        (
            &["doctor", "--help"],
            &[
                "Open System Settings for each missing permission",
                "Use this configuration file instead of the default path",
                "Print structured JSON when supported",
            ],
        ),
        (
            &["start", "--help"],
            &[
                "Run recording in the foreground without launchd",
                "Use this event store instead of the default path",
                "Suppress progress messages and notices",
            ],
        ),
        (
            &["status", "--help"],
            &[
                "Print structured JSON when supported",
                "Print diagnostic details to stderr",
            ],
        ),
        (
            &["pause", "--help"],
            &["Pause for this duration; omit to pause indefinitely"],
        ),
        (
            &["record", "--help"],
            &[
                "Stream events to stdout as they occur",
                "Write events to this file instead of stdout",
                "Write events in this output format",
            ],
        ),
        (
            &["query", "--help"],
            &[
                "Start of the time range (relative duration, RFC3339 timestamp, or now)",
                "End of the time range (relative duration, RFC3339 timestamp, or now)",
                "Filter by comma-separated event types; trailing wildcards are allowed",
                "Filter by application name",
                "Filter by application bundle identifier",
                "Return at most this many events",
                "Write events in this output format",
            ],
        ),
        (
            &["timeline", "--help"],
            &[
                "Start of the time range (relative duration, RFC3339 timestamp, or now)",
                "End of the time range (relative duration, RFC3339 timestamp, or now)",
                "Write LLM-ready Markdown or structured JSON",
                "Approximate token cap; content is coarsened to fit",
                "Summarize by session or by interaction",
            ],
        ),
        (
            &["export", "--help"],
            &[
                "Start of the time range (relative duration, RFC3339 timestamp, or now)",
                "End of the time range (relative duration, RFC3339 timestamp, or now)",
                "Write events in this output format",
                "Write output to this file instead of stdout",
            ],
        ),
        (
            &["purge", "--help"],
            &[
                "Delete events older than this time expression",
                "Delete every stored event; prompts unless --quiet",
            ],
        ),
        (
            &["setup", "--help"],
            &[
                "Agent integration to configure",
                "Configure the current project or user account; user-global agents ignore it",
                "Preview planned file changes without writing",
            ],
        ),
        (
            &["config", "--help"],
            &[
                "init  Create a fully commented configuration template",
                "Use this configuration file instead of the default path",
            ],
        ),
    ];

    for (arguments, expected) in cases {
        let output = Command::cargo_bin("zanei")
            .expect("zanei binary")
            .args(*arguments)
            .output()
            .expect("help output");
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        for text in *expected {
            assert!(stdout.contains(text), "missing {text:?} in:\n{stdout}");
        }
    }
}

#[test]
fn config_init_creates_a_complete_template_and_never_overwrites() {
    let home = TempDir::new().expect("default config init home");
    let default_config = home.path().join(".config/zanei/config.toml");
    let output = Command::cargo_bin("zanei")
        .expect("zanei binary")
        .env("HOME", home.path())
        .args(["config", "init"])
        .output()
        .expect("default config init output");

    assert!(output.status.success());
    assert!(default_config.exists());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&default_config.display().to_string())
    );

    let directory = TempDir::new().expect("config init fixture");
    let config = directory.path().join("nested/config.toml");
    let output = Command::cargo_bin("zanei")
        .expect("zanei binary")
        .arg("--config")
        .arg(&config)
        .args(["config", "init"])
        .output()
        .expect("config init output");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains(&config.display().to_string()));
    let template = fs::read_to_string(&config).expect("generated configuration");
    assert_eq!(
        Config::from_toml(&template).expect("generated template should parse"),
        Config::default()
    );
    assert_eq!(
        template
            .lines()
            .filter(|line| line.starts_with("# "))
            .count(),
        20
    );

    let sentinel = "# keep this existing file\n";
    fs::write(&config, sentinel).expect("existing configuration");
    let output = Command::cargo_bin("zanei")
        .expect("zanei binary")
        .arg("--config")
        .arg(&config)
        .args(["config", "init"])
        .output()
        .expect("existing config init output");

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains(&config.display().to_string()));
    assert_eq!(
        fs::read_to_string(&config).expect("preserved configuration"),
        sentinel
    );
}

#[test]
fn config_set_persists_a_valid_scalar_value() {
    let fixture = Fixture::empty();

    fixture
        .command()
        .args(["config", "set", "output.retention_hours", "72"])
        .assert()
        .success();

    let config = Config::load(&fixture.config).expect("edited config");
    assert_eq!(config.output.retention_hours, 72);
}

#[test]
fn config_set_records_an_explicit_false_without_losing_comments() {
    let directory = TempDir::new().expect("config set fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(
        &config,
        "# retained comment\n[capture]\nsources = [\"app\"]\n",
    )
    .expect("undetermined config");

    let output = command(&config, &store)
        .args(["config", "set", "capture.text_content", "false"])
        .output()
        .expect("config set output");

    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Updated"));
    assert_eq!(
        fs::read_to_string(&config).expect("updated config"),
        concat!(
            "# retained comment\n",
            "[capture]\n",
            "text_content = false\n",
            "sources = [\"app\"]\n",
        )
    );
}

#[test]
fn config_set_rejects_unknown_keys_and_invalid_values_without_writing() {
    let fixture = Fixture::empty();
    let original = fs::read_to_string(&fixture.config).expect("original config");
    let cases = [
        (
            ["config", "set", "capture.unknown", "true"],
            "unknown configuration key: capture.unknown",
        ),
        (
            ["config", "set", "capture.sources", "app"],
            "arrays are managed with dedicated commands (filter) or config edit",
        ),
        (
            ["config", "set", "output.mode", "stream"],
            "unknown configuration key: output.mode",
        ),
        (
            ["config", "set", "output.store", "sqlite"],
            "unknown configuration key: output.store",
        ),
        (
            ["config", "set", "capture.text_content", "yes"],
            "invalid value for capture.text_content: yes; expected true or false",
        ),
    ];

    for (arguments, expected_error) in cases {
        let output = fixture
            .command()
            .args(arguments)
            .output()
            .expect("config set error output");

        assert_eq!(output.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected_error),
            "missing {expected_error:?} in:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(&fixture.config).expect("unchanged config"),
            original
        );
    }
}

#[test]
fn config_set_restart_hint_requires_a_live_store_owner() {
    let fixture = Fixture::populated();
    let expected = "Restart recording with `zanei stop && zanei start` for this to take effect.";

    let orphaned_output = fixture
        .command()
        .args(["config", "set", "capture.text_content", "true"])
        .output()
        .expect("orphaned heartbeat config output");
    assert!(orphaned_output.status.success());
    assert!(!String::from_utf8_lossy(&orphaned_output.stdout).contains(expected));

    let directory = TempDir::new().expect("live recorder config fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("live recorder config");
    let mut child = spawn_foreground_daemon(&config, &store);
    wait_for_daemon_ready(&mut child, &store);
    let live_output = command(&config, &store)
        .args(["config", "set", "capture.text_content", "true"])
        .output()
        .expect("live recorder config output");
    assert!(live_output.status.success());
    assert!(String::from_utf8_lossy(&live_output.stdout).contains(expected));
    signal_child(&mut child, "TERM");
    assert!(wait_for_child(&mut child).success());
}

#[test]
fn purge_all_quiet_deletes_fixture_events_without_prompt() {
    let fixture = Fixture::populated();
    fixture
        .command()
        .args(["purge", "--all", "--quiet"])
        .assert()
        .success();

    let events = fixture
        .open_reader()
        .query(&QueryFilter::default(), 48)
        .expect("remaining events");
    assert!(events.events.is_empty());
}

#[test]
fn filter_edits_are_validated_and_persisted() {
    let fixture = Fixture::populated();
    fixture
        .command()
        .args(["filter", "only-site", "add", "github.com"])
        .assert()
        .success();
    let config = Config::load(&fixture.config).expect("edited config");
    assert_eq!(config.filter.include_only_websites, ["github.com"]);

    fixture
        .command()
        .args(["filter", "only-site", "remove", "github.com"])
        .assert()
        .success();
    let config = Config::load(&fixture.config).expect("edited config");
    assert!(config.filter.include_only_websites.is_empty());
}

#[test]
fn every_public_command_classifies_invalid_arguments_as_usage_errors() {
    let fixture = Fixture::uninitialized();
    let cases: &[&[&str]] = &[
        &["doctor", "--fix=maybe"],
        &["start", "--foreground=maybe"],
        &["stop", "unexpected"],
        &["pause", "--for", "bogus"],
        &["resume", "unexpected"],
        &["meeting", "record", "not-a-call-id"],
        &["meeting", "stop"],
        &["status", "unexpected"],
        &["record", "--format", "xml", "--stream"],
        &["query", "--limit", "invalid"],
        &["query", "--since", "bogus"],
        &["query", "--types", "browser.*.navigate"],
        &["timeline", "--token-budget", "0"],
        &["export", "--format", "xml"],
        &["purge", "--before", "bogus"],
        &["filter", "only-site", "add", "https://example.com"],
        &["config", "set", "output.mode", "stream"],
        &["mcp", "unexpected"],
        &["setup", "--agent", "unknown"],
    ];

    for arguments in cases {
        let output = fixture
            .command()
            .args(*arguments)
            .output()
            .expect("invalid argument output");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{arguments:?} produced stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(!fixture.store.exists());
}

#[test]
fn timeline_rejects_token_budget_below_minimum_as_usage_error() {
    let fixture = Fixture::uninitialized();
    let output = fixture
        .command()
        .args(["timeline", "--token-budget"])
        .arg((MIN_TIMELINE_TOKEN_BUDGET_TOKENS - 1).to_string())
        .output()
        .expect("invalid token budget output");

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains(&MIN_TIMELINE_TOKEN_BUDGET_TOKENS.to_string())
    );
    assert!(!fixture.store.exists());
}

#[test]
fn missing_daemon_uses_the_dedicated_exit_code() {
    let output = Fixture::uninitialized()
        .command()
        .args(["status", "--json"])
        .output()
        .expect("missing daemon status");

    assert_eq!(output.status.code(), Some(4));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(value["state"], "stopped");
    assert_eq!(value["running"], false);
    assert_eq!(value["events_captured"], serde_json::Value::Null);
}

// The runner's TCC state is out of the test's control, so assert that doctor's
// exit code and JSON are consistent with whichever required states are real.
#[test]
fn doctor_json_matches_the_real_permission_state() {
    let directory = TempDir::new().expect("doctor fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("missing.sqlite");
    fs::write(&config, "[capture]\nsources = [\"input\"]\n").expect("doctor config");

    let output = command(&config, &store)
        .args(["doctor", "--json"])
        .output()
        .expect("doctor output");

    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("doctor JSON");
    assert_eq!(value["capture_sources"], serde_json::json!(["input"]));
    assert_eq!(value["reported_by_recorder"], false);
    assert_eq!(value["health"]["state"], "status_missing");
    assert_eq!(value["health"]["degraded"], serde_json::Value::Null);
    assert_eq!(
        value["health"]["collector_failures"],
        serde_json::Value::Null
    );
    let accessibility = &value["capabilities"]["read_accessibility_tree"];
    let input = &value["capabilities"]["observe_input"];
    let accessibility_granted = accessibility["detail"]["status"] == "granted";
    let input_granted = input["detail"]["status"] == "granted";
    assert_eq!(
        accessibility["state"],
        if accessibility_granted {
            "available"
        } else {
            "action_required"
        }
    );
    assert_eq!(
        input["state"],
        match input["detail"]["status"].as_str() {
            Some("granted") => "available",
            Some("denied") => "action_required",
            Some("not_determined") => "deferred",
            status => panic!("unexpected input monitoring status: {status:?}"),
        }
    );
    assert_eq!(accessibility["required"], true);
    assert_eq!(input["required"], true);
    assert_eq!(accessibility["detail"]["platform"], "macos");
    assert!(value.get("permissions").is_none());
    assert!(value.get("missing_required").is_none());
    assert!(value.get("settings_pane").is_none());
    if accessibility_granted && input_granted {
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(value["ok"], true);
    } else {
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(value["ok"], false);
    }

    let human = command(&config, &store)
        .arg("doctor")
        .output()
        .expect("doctor human output");
    assert!(matches!(human.status.code(), Some(0 | 3)));
    assert!(
        String::from_utf8_lossy(&human.stdout)
            .contains("COLLECTOR HEALTH  status_missing\nCOLLECTOR FAILURES -")
    );
}

#[test]
fn doctor_rejects_orphaned_heartbeat_as_stopped_without_changing_exit_or_fix() {
    let fixture = Fixture::populated();

    let stopped = fixture
        .command()
        .args(["doctor", "--fix", "--json"])
        .output()
        .expect("stopped doctor JSON");
    assert_eq!(stopped.status.code(), Some(0));
    let report: serde_json::Value =
        serde_json::from_slice(&stopped.stdout).expect("stopped doctor report");
    assert_eq!(report["ok"], true);
    assert!(report["capabilities"].is_object());
    assert_eq!(report["health"]["state"], "stopped");
    assert_eq!(report["health"]["degraded"], serde_json::json!({}));
    assert_eq!(
        report["health"]["collector_failures"],
        serde_json::json!({ "eventtap": 1 })
    );

    let stopped_human = fixture
        .command()
        .arg("doctor")
        .output()
        .expect("stopped doctor human output");
    assert_eq!(stopped_human.status.code(), Some(0));
    let stopped_human = String::from_utf8_lossy(&stopped_human.stdout);
    assert!(stopped_human.contains("COLLECTOR HEALTH  stopped"));
    assert!(stopped_human.contains("COLLECTOR FAILURES\n  eventtap: 1"));
    assert!(
        stopped_human
            .trim_end()
            .ends_with("Run `zanei start` to begin recording.")
    );
}

#[test]
fn doctor_reports_unreadable_collector_status_without_overwriting_the_store() {
    let fixture = Fixture::empty();
    let corrupt_header = b"not a sqlite store\n";
    fs::write(&fixture.store, corrupt_header).expect("corrupt doctor fixture store header");

    let json = fixture
        .command()
        .args(["doctor", "--json"])
        .output()
        .expect("unreadable doctor JSON");
    assert_eq!(json.status.code(), Some(0));
    let report: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("unreadable doctor report");
    assert_eq!(report["health"]["state"], "status_unreadable");
    assert_eq!(report["health"]["degraded"], serde_json::Value::Null);
    assert_eq!(
        report["health"]["collector_failures"],
        serde_json::Value::Null
    );
    assert!(report["health"]["status_error"].as_str().is_some());

    let human = fixture
        .command()
        .arg("doctor")
        .output()
        .expect("unreadable doctor human output");
    assert_eq!(human.status.code(), Some(0));
    let human = String::from_utf8_lossy(&human.stdout);
    assert!(human.contains("COLLECTOR HEALTH  status_unreadable"));
    assert!(human.contains("  status:"));
    assert!(human.contains("COLLECTOR FAILURES -"));
    assert_eq!(
        fs::read(&fixture.store).expect("preserved unreadable doctor store"),
        corrupt_header
    );
}

#[test]
fn setup_codex_print_shows_user_skill_and_writes_nothing() {
    let fixture = Fixture::populated();
    let project = fixture.directory.path().join("project");
    fs::create_dir(&project).expect("project");
    let home = TempDir::new().expect("home tempdir");
    let skill = home.path().join(".codex/skills/zanei/SKILL.md");
    let mut command = fixture.command();
    command.current_dir(&project).env("HOME", home.path());
    let output = command
        .args(["setup", "--agent", "codex", "--print"])
        .output()
        .expect("setup output");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(&skill.display().to_string()));
    assert!(stdout.contains("---\nname: zanei\n"));
    assert!(stdout.contains("zanei timeline --since 2h --format md"));
    assert!(stdout.contains("zanei config set capture.text_content true"));
    assert!(stdout.contains("zanei stop && zanei start"));
    assert!(stdout.contains("codex mcp add zanei -- zanei mcp"));
    assert!(!skill.exists());
    assert!(!project.join("AGENTS.md").exists());
    assert!(!home.path().join(".codex/AGENTS.md").exists());
}

#[test]
fn setup_opencode_writes_the_skill_and_leaves_opencode_json_to_the_user() {
    let fixture = Fixture::populated();
    let home = TempDir::new().expect("home tempdir");
    let project = fixture.directory.path().join("opencode-project");
    fs::create_dir(&project).expect("project");
    let opencode_config = project.join("opencode.json");
    fs::write(&opencode_config, r#"{"theme":"existing"}"#).expect("opencode config");

    let mut command = fixture.command();
    command
        .current_dir(&project)
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME");
    let output = command
        .args(["setup", "--agent", "opencode", "--scope", "user"])
        .output()
        .expect("setup output");

    assert!(output.status.success());
    let skill = fs::read_to_string(home.path().join(".config/opencode/skills/zanei/SKILL.md"))
        .expect("opencode skill");
    assert!(skill.contains("zanei timeline --since 2h --format md"));
    assert!(skill.starts_with("---\nname: zanei\n"));
    assert_eq!(
        fs::read_to_string(opencode_config).expect("unchanged opencode config"),
        r#"{"theme":"existing"}"#
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Add this mcp.zanei server entry to your opencode.json:"));
    assert!(stdout.contains(r#""command": ["zanei", "mcp"]"#));
    assert!(!stdout.contains("[mcp command]"));
}

#[test]
fn setup_opencode_installs_the_user_skill_under_xdg_config_home() {
    let fixture = Fixture::populated();
    let home = TempDir::new().expect("home tempdir");
    let xdg = TempDir::new().expect("xdg tempdir");
    let project = fixture.directory.path().join("opencode-xdg-project");
    fs::create_dir(&project).expect("project");

    let mut command = fixture.command();
    command
        .current_dir(&project)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", xdg.path());
    let output = command
        .args(["setup", "--agent", "opencode", "--scope", "user"])
        .output()
        .expect("setup output");

    assert!(output.status.success());
    let skill = fs::read_to_string(xdg.path().join("opencode/skills/zanei/SKILL.md"))
        .expect("opencode skill under XDG_CONFIG_HOME");
    assert!(skill.contains("zanei timeline --since 2h --format md"));
    // The fallback location must stay untouched, or opencode would never find the skill.
    assert!(!home.path().join(".config").exists());
}

#[test]
fn setup_pi_writes_the_skill_for_the_requested_scope_and_registers_no_mcp() {
    let fixture = Fixture::populated();
    let home = TempDir::new().expect("home tempdir");
    let project = fixture.directory.path().join("pi-project");
    fs::create_dir(&project).expect("project");

    let mut command = fixture.command();
    command.current_dir(&project).env("HOME", home.path());
    let output = command
        .args(["setup", "--agent", "pi", "--scope", "user"])
        .output()
        .expect("setup output");

    assert!(output.status.success());
    let skill =
        fs::read_to_string(home.path().join(".pi/agent/skills/zanei/SKILL.md")).expect("pi skill");
    assert!(skill.contains("zanei timeline --since 2h --format md"));
    assert!(skill.starts_with("---\nname: zanei\n"));
    assert!(!project.join(".pi").exists());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("pi does not support MCP"));
    assert!(!stdout.contains("[manual setup]"));
    assert!(!stdout.contains("[mcp command]"));
}

#[test]
fn record_non_tty_path_exits_without_creating_a_store() {
    let directory = TempDir::new().expect("record fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("must-not-exist.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("config");
    command(&config, &store)
        .args(["record", "--stream"])
        .write_stdin("")
        .assert()
        .success();
    assert!(!store.exists());
}

#[test]
fn daemon_exits_cleanly_on_sigint_and_sigterm() {
    for signal in ["INT", "TERM"] {
        assert_daemon_shutdown(signal);
    }
}

#[test]
fn second_recorder_for_the_same_store_is_rejected_by_the_owner_lock() {
    let directory = TempDir::new().expect("daemon ownership fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("daemon config");
    let mut owner = spawn_foreground_daemon(&config, &store);
    wait_for_daemon_ready(&mut owner, &store);

    let output = command(&config, &store)
        .args(["start", "--foreground"])
        .output()
        .expect("second recorder output");

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains(&format!(
        "another recorder owns this store (pid {})",
        owner.id()
    )));
    assert_eq!(owner.try_wait().expect("poll first recorder"), None);
    signal_child(&mut owner, "TERM");
    assert!(wait_for_child(&mut owner).success());
}

#[test]
fn daemon_hot_reloads_retention_purges_immediately_and_reports_the_active_value() {
    let directory = TempDir::new().expect("retention reload fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(
        &config,
        "[capture]\nsources = []\n\n[output]\nretention_hours = 48\n",
    )
    .expect("initial daemon config");
    let mut child = spawn_foreground_daemon(&config, &store);
    wait_for_daemon_ready(&mut child, &store);

    let now = OffsetDateTime::now_utc();
    let expired = normalize(
        RawEvent {
            observed_at: None,
            source: "macos.workspace".to_owned(),
            event_type: "app.launch".to_owned(),
            app: App {
                name: "ExpiredFixture".to_owned(),
                bundle_id: Some("com.example.ExpiredFixture".to_owned()),
                pid: Some(42),
            },
            window: None,
            element: None,
            data: EventData::AppLaunch(EmptyData::default()),
            capture_context: Default::default(),
        },
        now - time::Duration::hours(2),
        1,
    )
    .expect("normalize expired fixture")
    .event;
    StoreWriter::open_with_key(&store, Some(&read_key(&key_file_for(&store))))
        .and_then(|mut writer| writer.append(&expired))
        .expect("store expired fixture");

    fs::write(
        &config,
        "[capture]\nsources = []\n\n[output]\nretention_hours = 1\n",
    )
    .expect("reload daemon config");
    let deadline = Instant::now() + DAEMON_STARTUP_TIMEOUT;
    loop {
        if let Ok(reader) = open_store(&store) {
            let applied = reader
                .status()
                .is_ok_and(|status| status.running && status.retention_hours == Some(1));
            let purged = reader
                .oldest_event_ts()
                .is_ok_and(|oldest| oldest.is_none());
            if applied && purged {
                break;
            }
        }
        if let Some(status) = child.try_wait().expect("poll daemon reload") {
            panic!("daemon exited before retention reload completed: {status}");
        }
        if Instant::now() >= deadline {
            stop_child(&mut child);
            panic!("retention reload did not complete within {DAEMON_STARTUP_TIMEOUT:?}");
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }

    signal_child(&mut child, "TERM");
    assert!(wait_for_child(&mut child).success());
}

#[test]
fn stop_terminates_only_the_foreground_instance_owning_the_selected_store() {
    let directory = TempDir::new().expect("targeted stop fixture");
    let config = directory.path().join("config.toml");
    let first_store = directory.path().join("first.sqlite");
    let second_store = directory.path().join("second.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("daemon config");
    let mut first = spawn_foreground_daemon(&config, &first_store);
    let mut second = spawn_foreground_daemon(&config, &second_store);
    wait_for_daemon_ready(&mut first, &first_store);
    wait_for_daemon_ready(&mut second, &second_store);

    let status_output = command(&config, &first_store)
        .args(["status", "--json"])
        .output()
        .expect("selected recorder status");
    assert!(status_output.status.success());
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_output.stdout).expect("selected recorder status JSON");
    assert_eq!(status_json["state"], "running");
    assert_eq!(status_json["running"], true);
    assert_eq!(status_json["mode"], "foreground");
    assert!(
        status_json["instance"]
            .as_str()
            .is_some_and(|instance| instance.starts_with(&format!("{}@", first.id())))
    );

    let output = command(&config, &first_store)
        .arg("stop")
        .output()
        .expect("targeted stop output");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(wait_for_child(&mut first).success());
    assert_eq!(second.try_wait().expect("poll other recorder"), None);
    let other_status = open_store(&second_store)
        .and_then(|reader| reader.status())
        .expect("other recorder status");
    assert_eq!(other_status.pid, Some(i64::from(second.id())));
    assert!(other_status.running);

    signal_child(&mut second, "TERM");
    assert!(wait_for_child(&mut second).success());
}

fn assert_daemon_shutdown(signal: &str) {
    let directory = TempDir::new().expect("daemon fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("daemon config");
    let mut child = ProcessCommand::new(env!("CARGO_BIN_EXE_zanei"))
        .env(STORE_KEY_FILE_ENV, key_file_for(&store))
        .arg("--config")
        .arg(&config)
        .arg("--store")
        .arg(&store)
        .arg("__daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start foreground daemon");

    wait_for_daemon_ready(&mut child, &store);
    signal_child(&mut child, signal);

    let status = wait_for_child(&mut child);
    assert!(
        status.success(),
        "daemon failed after SIG{signal}: {status}"
    );
    assert_eq!(
        open_store(&store)
            .expect("daemon store reader")
            .status()
            .expect("daemon status")
            .pid,
        None
    );
}

/// The key file the recorder and the test share for stores under `store`'s directory.
fn key_file_for(store: &Path) -> std::path::PathBuf {
    let directory = store.parent().expect("store directory");
    let key_file = directory.join("store.key");
    if key_file.exists() {
        key_file
    } else {
        write_key_file(directory)
    }
}

fn open_store(store: &Path) -> Result<StoreReader, zanei_core::store::StoreError> {
    StoreReader::open_with_key(store, Some(&read_key(&key_file_for(store))))
}

fn spawn_foreground_daemon(config: &Path, store: &Path) -> Child {
    ProcessCommand::new(env!("CARGO_BIN_EXE_zanei"))
        .env(STORE_KEY_FILE_ENV, key_file_for(store))
        .arg("--config")
        .arg(config)
        .arg("--store")
        .arg(store)
        .args(["start", "--foreground"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start foreground daemon")
}

fn signal_child(child: &mut Child, signal: &str) {
    let status = ProcessCommand::new("/bin/kill")
        .args([format!("-{signal}"), child.id().to_string()])
        .status()
        .expect("signal daemon");
    if !status.success() {
        stop_child(child);
        panic!("failed to send SIG{signal}: {status}");
    }
}

fn wait_for_daemon_ready(child: &mut Child, store: &Path) {
    let deadline = Instant::now() + DAEMON_STARTUP_TIMEOUT;
    loop {
        if store.exists()
            && open_store(store)
                .and_then(|reader| reader.status())
                .is_ok_and(|status| status.pid.is_some())
        {
            return;
        }
        if let Some(status) = child.try_wait().expect("poll daemon startup") {
            panic!("daemon exited before its heartbeat was ready: {status}");
        }
        if Instant::now() >= deadline {
            stop_child(child);
            panic!("daemon heartbeat was not ready within {DAEMON_STARTUP_TIMEOUT:?}");
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
}

fn wait_for_child(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + DAEMON_SHUTDOWN_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().expect("poll daemon shutdown") {
            return status;
        }
        if Instant::now() >= deadline {
            stop_child(child);
            panic!("daemon did not exit within {DAEMON_SHUTDOWN_TIMEOUT:?}");
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
}

fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn command(config: &Path, store: &Path) -> Command {
    let mut command = Command::cargo_bin("zanei").expect("zanei binary");
    command
        .env(STORE_KEY_FILE_ENV, key_file_for(store))
        .arg("--config")
        .arg(config)
        .arg("--store")
        .arg(store);
    command
}

#[test]
fn status_reports_a_locked_store_when_the_key_is_missing_or_wrong() {
    let fixture = Fixture::populated();
    let missing_key = fixture.directory.path().join("missing.key");
    let output = fixture
        .command()
        .env(STORE_KEY_FILE_ENV, &missing_key)
        .args(["status", "--json"])
        .output()
        .expect("status output");
    assert_eq!(output.status.code(), Some(1));
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    assert_eq!(value["state"], "store_locked");
    assert_eq!(value["running"], false);
    assert_eq!(value["store"]["encryption"], "sqlcipher");
    assert!(
        value["degraded"]["store"]
            .as_str()
            .expect("store degradation reason")
            .contains("key")
    );
    assert!(!missing_key.exists(), "readers must never create a key");

    let other_directory = fixture.directory.path().join("other");
    fs::create_dir_all(&other_directory).expect("other key directory");
    let other_key = write_key_file(&other_directory);
    let query = fixture
        .command()
        .env(STORE_KEY_FILE_ENV, &other_key)
        .args(["query", "--since", "1h"])
        .output()
        .expect("query output");
    assert_eq!(query.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&query.stderr).contains("does not decrypt"));

    let doctor = fixture
        .command()
        .env(STORE_KEY_FILE_ENV, &missing_key)
        .args(["doctor", "--json"])
        .output()
        .expect("doctor output");
    let value: serde_json::Value = serde_json::from_slice(&doctor.stdout).expect("doctor JSON");
    assert_eq!(value["store_key"]["state"], "missing");

    let intact = fixture.open_reader().status().expect("store is untouched");
    assert_eq!(intact.events_captured, KNOWN_EVENT_TYPES.len() as u64);
    assert_eq!(
        StoreFormat::probe(&fixture.store).expect("probe"),
        StoreFormat::Encrypted
    );
}

#[test]
fn export_sqlite_writes_a_plaintext_snapshot_any_sqlite_client_can_open() {
    let fixture = Fixture::populated();
    let out = fixture.directory.path().join("snapshot.sqlite");
    let exported = fixture
        .command()
        .args(["export", "--since", "1h", "--format", "sqlite", "--out"])
        .arg(&out)
        .output()
        .expect("export output");
    assert!(exported.status.success());
    assert!(String::from_utf8_lossy(&exported.stdout).contains("plaintext SQLite snapshot"));

    assert_eq!(
        StoreFormat::probe(&out).expect("probe snapshot"),
        StoreFormat::Plaintext
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&out)
            .expect("snapshot metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let events = StoreReader::open(&out)
        .expect("snapshot opens without a key")
        .query(
            &QueryFilter {
                types: vec!["*".to_owned()],
                ..QueryFilter::default()
            },
            48,
        )
        .expect("snapshot events");
    assert_eq!(events.events.len(), KNOWN_EVENT_TYPES.len());

    let via_cli = command(&fixture.config, &out)
        .args(["query", "--since", "1h", "--format", "json"])
        .output()
        .expect("query the snapshot through the CLI");
    assert!(via_cli.status.success());
    assert!(String::from_utf8_lossy(&via_cli.stdout).contains("app.launch"));

    let refused = fixture
        .command()
        .args(["export", "--format", "sqlite", "--out"])
        .arg(&out)
        .output()
        .expect("refused export output");
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("already exists"));
    let usage = fixture
        .command()
        .args(["export", "--format", "sqlite"])
        .output()
        .expect("usage error output");
    assert_eq!(usage.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&usage.stderr).contains("--out is required"));
    assert_eq!(
        StoreFormat::probe(&fixture.store).expect("probe source"),
        StoreFormat::Encrypted
    );
}

#[test]
fn recorder_refuses_an_encrypted_store_without_its_key_and_creates_none() {
    let fixture = Fixture::populated();
    let missing_key = fixture.directory.path().join("missing.key");
    let output = fixture
        .process_command()
        .env(STORE_KEY_FILE_ENV, &missing_key)
        .arg("__daemon")
        .stdin(Stdio::null())
        .output()
        .expect("run the recorder");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no key for it is available"));
    assert!(
        !missing_key.exists(),
        "the recorder must not generate a key for an encrypted store"
    );
    assert_eq!(
        StoreFormat::probe(&fixture.store).expect("probe"),
        StoreFormat::Encrypted
    );
    assert_eq!(
        fixture
            .open_reader()
            .status()
            .expect("store untouched")
            .events_captured,
        KNOWN_EVENT_TYPES.len() as u64
    );
}

#[test]
fn foreground_daemon_sets_a_plaintext_store_aside_and_keeps_reading_it() {
    let directory = TempDir::new().expect("set-aside fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("daemon config");
    let legacy = normalize(
        RawEvent {
            observed_at: None,
            source: "macos.workspace".to_owned(),
            event_type: "app.launch".to_owned(),
            app: App {
                name: "LegacyFixture".to_owned(),
                bundle_id: Some("com.example.LegacyFixture".to_owned()),
                pid: Some(42),
            },
            window: None,
            element: None,
            data: EventData::AppLaunch(EmptyData::default()),
            capture_context: Default::default(),
        },
        OffsetDateTime::now_utc() - time::Duration::minutes(5),
        1,
    )
    .expect("normalize legacy fixture")
    .event;
    StoreWriter::open(&store)
        .and_then(|mut writer| {
            writer.append(&legacy)?;
            // An indefinite pause must survive the upgrade.
            writer.write_daemon_state(&DaemonState {
                events_captured: 1,
                ..DaemonState::default()
            })?;
            writer.set_paused_until(Some(PAUSE_INDEFINITE))
        })
        .expect("paused plaintext legacy store");
    // A 0.2.x store created with the default umask: readable by other accounts.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&store, fs::Permissions::from_mode(0o644))
            .expect("loosen the legacy store");
    }

    let mut child = spawn_foreground_daemon(&config, &store);
    wait_for_daemon_ready(&mut child, &store);

    assert_eq!(
        StoreFormat::probe(&store).expect("probe new store"),
        StoreFormat::Encrypted
    );
    let retired: Vec<_> = fs::read_dir(directory.path())
        .expect("list fixture directory")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("store.sqlite.plaintext-")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm")
        })
        .collect();
    assert_eq!(
        retired.len(),
        1,
        "the previous store is kept under a timestamped name"
    );
    assert_eq!(
        StoreFormat::probe(&retired[0]).expect("probe retired"),
        StoreFormat::Plaintext
    );

    let merged = open_store(&store)
        .expect("open new store")
        .query(&QueryFilter::default(), 48)
        .expect("merged events");
    assert_eq!(merged.events, vec![legacy]);
    let query = command(&config, &store)
        .args(["query", "--since", "1h", "--format", "json"])
        .output()
        .expect("query output");
    assert!(query.status.success());
    assert!(String::from_utf8_lossy(&query.stdout).contains("LegacyFixture"));
    let status = command(&config, &store)
        .args(["status", "--json"])
        .output()
        .expect("status output");
    assert!(status.status.success());
    let value: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(value["state"], "running");
    assert_eq!(
        value["paused"], true,
        "the pause carried over to the new store"
    );
    assert_eq!(value["store"]["encryption"], "sqlcipher");
    assert_eq!(
        value["store"]["retired_plaintext"][0],
        fs::canonicalize(&retired[0])
            .expect("canonical retired path")
            .display()
            .to_string(),
        "status lists the set-aside store by its real path"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&store)
            .expect("store metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let retired_mode = fs::metadata(&retired[0])
            .expect("retired metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(retired_mode, 0o600, "the set-aside store is owner-only too");
    }

    command(&config, &store)
        .args(["purge", "--all", "--quiet"])
        .assert()
        .success();
    assert!(
        !retired[0].exists(),
        "purge --all removes the set-aside store"
    );

    signal_child(&mut child, "TERM");
    assert!(wait_for_child(&mut child).success());
}

#[test]
fn purge_covers_set_aside_stores_even_without_a_live_store() {
    let fixture = Fixture::populated();
    // Simulate a crash between setting the plaintext store aside and creating
    // the encrypted replacement: only the set-aside file remains.
    let retired = set_aside_store_path(&fixture.store, 1);
    StoreWriter::open(&retired)
        .and_then(|mut writer| {
            writer.append(
                &normalize(
                    RawEvent {
                        observed_at: None,
                        source: "macos.workspace".to_owned(),
                        event_type: "app.launch".to_owned(),
                        app: App {
                            name: "Leftover".to_owned(),
                            bundle_id: None,
                            pid: None,
                        },
                        window: None,
                        element: None,
                        data: EventData::AppLaunch(EmptyData::default()),
                        capture_context: Default::default(),
                    },
                    OffsetDateTime::now_utc() - time::Duration::minutes(5),
                    1,
                )
                .expect("normalize leftover event")
                .event,
            )
        })
        .expect("set-aside store");
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", fixture.store.display()));
    }
    assert!(!fixture.store.exists());

    let output = fixture
        .command()
        .args(["purge", "--all", "--quiet"])
        .output()
        .expect("purge output");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!retired.exists(), "purge --all removes the set-aside store");
    assert!(
        !fixture.store.exists(),
        "purge must not create a live store"
    );
}

#[test]
fn recorder_retries_state_adoption_after_a_crash_before_it_completed() {
    // The state after a crash between creating the encrypted store and adopting
    // the previous store's state: a paused set-aside file next to a live store
    // that has never recorded.
    let directory = TempDir::new().expect("adoption fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("daemon config");
    let retired = set_aside_store_path(&store, 1);
    StoreWriter::open(&retired)
        .and_then(|writer| {
            writer.write_daemon_state(&DaemonState {
                events_dropped: 3,
                ..DaemonState::default()
            })?;
            writer.set_paused_until(Some(PAUSE_INDEFINITE))
        })
        .expect("paused set-aside store");
    // The crash also came before the set-aside store was made owner-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&retired, fs::Permissions::from_mode(0o644))
            .expect("loosen the set-aside store");
    }
    StoreWriter::open_with_key(&store, Some(&read_key(&key_file_for(&store))))
        .expect("fresh encrypted store");

    let mut child = spawn_foreground_daemon(&config, &store);
    wait_for_daemon_ready(&mut child, &store);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&retired)
            .expect("retired metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "every start restricts the set-aside stores");
    }
    let status = command(&config, &store)
        .args(["status", "--json"])
        .output()
        .expect("status output");
    let value: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(
        value["paused"], true,
        "the pause is adopted on the next start"
    );
    assert_eq!(value["events_dropped"], 3);

    // Adoption happens once per live store: a resume survives a normal
    // shutdown and restart while the set-aside store is still next to it.
    command(&config, &store).arg("resume").assert().success();
    signal_child(&mut child, "TERM");
    assert!(wait_for_child(&mut child).success());
    let mut child = spawn_foreground_daemon(&config, &store);
    wait_for_daemon_ready(&mut child, &store);
    let restarted = open_store(&store).and_then(|reader| reader.status());
    signal_child(&mut child, "TERM");
    assert!(wait_for_child(&mut child).success());
    assert!(
        !restarted.expect("status after restart").pause_requested,
        "a restart re-applied the set-aside store's pause"
    );
}

#[test]
fn start_paused_survives_adopting_an_unpaused_set_aside_store() {
    let directory = TempDir::new().expect("adoption fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("daemon config");
    let retired = set_aside_store_path(&store, 1);
    StoreWriter::open(&retired)
        .and_then(|writer| {
            writer.write_daemon_state(&DaemonState {
                events_dropped: 3,
                ..DaemonState::default()
            })
        })
        .expect("unpaused set-aside store");
    StoreWriter::open_with_key(&store, Some(&read_key(&key_file_for(&store))))
        .expect("fresh encrypted store");

    let mut child = ProcessCommand::new(env!("CARGO_BIN_EXE_zanei"))
        .env(STORE_KEY_FILE_ENV, key_file_for(&store))
        .arg("--config")
        .arg(&config)
        .arg("--store")
        .arg(&store)
        .args(["start", "--foreground", "--paused"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start paused foreground daemon");
    wait_for_daemon_ready(&mut child, &store);

    let status = open_store(&store).and_then(|reader| reader.status());
    signal_child(&mut child, "TERM");
    assert!(wait_for_child(&mut child).success());
    let status = status.expect("status after adoption");
    assert!(
        status.pause_requested,
        "adoption erased the pause requested for this start"
    );
    assert_eq!(status.events_dropped, 3, "the rest of the state is adopted");
}

#[cfg(unix)]
#[test]
fn symlinked_store_keeps_its_link_and_owner_only_companions() {
    let directory = TempDir::new().expect("symlink fixture");
    let config = directory.path().join("config.toml");
    let target = directory.path().join("real.sqlite");
    let store = directory.path().join("store.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("daemon config");
    StoreWriter::open(&target).expect("plaintext target store");
    std::os::unix::fs::symlink(&target, &store).expect("symlink to the store");

    let mut child = spawn_foreground_daemon(&config, &store);
    wait_for_daemon_ready(&mut child, &store);

    assert!(
        fs::symlink_metadata(&store)
            .expect("link metadata")
            .file_type()
            .is_symlink(),
        "the configured path stays a link"
    );
    assert_eq!(
        StoreFormat::probe(&target).expect("probe target"),
        StoreFormat::Encrypted,
        "the link points at the new encrypted store"
    );
    let retired: Vec<_> = fs::read_dir(directory.path())
        .expect("list fixture directory")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .starts_with("real.sqlite.plaintext-")
        })
        .collect();
    assert!(
        !retired.is_empty(),
        "the set-aside file sits next to the real target"
    );
    use std::os::unix::fs::PermissionsExt;
    for name in ["real.sqlite", "real.sqlite-wal", "real.sqlite-shm"] {
        let path = directory.path().join(name);
        let mode = fs::metadata(&path)
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "{name} must be owner-only");
    }

    signal_child(&mut child, "TERM");
    assert!(wait_for_child(&mut child).success());
}

#[test]
fn recorder_starts_despite_a_set_aside_store_it_cannot_purge() {
    let directory = TempDir::new().expect("damaged retired fixture");
    let config = directory.path().join("config.toml");
    let store = directory.path().join("store.sqlite");
    fs::write(&config, "[capture]\nsources = []\n").expect("daemon config");
    StoreWriter::open_with_key(&store, Some(&read_key(&key_file_for(&store))))
        .expect("healthy encrypted store");
    let retired = damaged_set_aside_store(&store, 1);

    let mut child = spawn_foreground_daemon(&config, &store);
    wait_for_daemon_ready(&mut child, &store);

    let status = command(&config, &store)
        .args(["status", "--json"])
        .output()
        .expect("status output");
    let value: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(
        value["state"], "running",
        "the damaged file must not stop the recorder: {value}"
    );
    assert!(
        value["degraded"]["retired_store"]
            .as_str()
            .unwrap_or_default()
            .contains("plaintext-"),
        "status reports the file: {value}"
    );
    assert!(
        retired.exists(),
        "the damaged file is left for the user to inspect"
    );

    signal_child(&mut child, "TERM");
    assert!(wait_for_child(&mut child).success());
}

#[test]
fn initialization_signals_are_handled_before_store_ownership_is_published() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    for (signal, valid_key) in [("INT", true), ("TERM", true), ("TERM", false)] {
        let directory = TempDir::new().expect("blocked initialization fixture");
        let config = directory.path().join("config.toml");
        let store = directory.path().join("store.sqlite");
        let key_fifo = directory.path().join("blocked.key");
        fs::write(&config, "[capture]\nsources = []\n").expect("config");
        assert!(
            ProcessCommand::new("/usr/bin/mkfifo")
                .args(["-m", "600"])
                .arg(&key_fifo)
                .status()
                .expect("key FIFO")
                .success()
        );
        let mut child = ProcessCommand::new(env!("CARGO_BIN_EXE_zanei"))
            .env(STORE_KEY_FILE_ENV, &key_fifo)
            .arg("--config")
            .arg(&config)
            .arg("--store")
            .arg(&store)
            .arg("__daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start blocked daemon");
        let deadline = Instant::now() + DAEMON_STARTUP_TIMEOUT;
        // A nonblocking writer opens only once the recorder has reached its key read,
        // after publishing ownership but before opening SQLite or starting collectors.
        let mut key_writer = loop {
            match fs::OpenOptions::new()
                .write(true)
                .custom_flags(
                    rustix::fs::OFlags::NONBLOCK
                        .bits()
                        .try_into()
                        .expect("nonblocking flag"),
                )
                .open(&key_fifo)
            {
                Ok(writer) => break writer,
                Err(error)
                    if error.raw_os_error() == Some(rustix::io::Errno::NXIO.raw_os_error()) => {}
                Err(error) => {
                    stop_child(&mut child);
                    panic!("open key FIFO: {error}");
                }
            }
            if Instant::now() >= deadline || child.try_wait().expect("startup status").is_some() {
                stop_child(&mut child);
                panic!("recorder did not reach blocked initialization");
            }
            thread::sleep(PROCESS_POLL_INTERVAL);
        };
        signal_child(&mut child, signal);
        let key = if valid_key {
            "ab".repeat(32)
        } else {
            "invalid-key".to_owned()
        };
        let released = key_writer.write_all(key.as_bytes());
        drop(key_writer);
        let status = wait_for_child(&mut child);
        assert!(
            released.is_ok(),
            "daemon must remain alive while initialization is blocked"
        );
        assert_eq!(
            status.success(),
            valid_key,
            "initialization result after SIG{signal}: {status}"
        );
        assert!(
            status.code().is_some(),
            "signal must not terminate the recorder"
        );
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.path().join("store.sqlite.lock"))
            .expect("ownership file");
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .expect("initialization exit must release ownership");
        if valid_key {
            let key = zanei_core::store::StoreKey::from_hex(&key).expect("fixture key");
            let status = StoreReader::open_with_key(&store, Some(&key))
                .expect("stopped store")
                .status()
                .expect("stopped status");
            assert_eq!(status.pid, None);
            assert_eq!(status.heartbeat_at, None);
        } else {
            assert!(
                !store.exists(),
                "failed key loading must not create a store"
            );
        }
    }
}
