use serde_json::{Value, json};
use time::OffsetDateTime;
use zanei_core::config::{FilterConfig, RedactorKind, ScopedFilterConfig};
use zanei_core::normalize::{CONTENT_SNAPSHOT_SAFETY_MAX_BYTES, TEXT_FIELD_MAX_BYTES, normalize};
use zanei_core::privacy::PrivacyFilter;
use zanei_core::schema::{
    App, CallId, ContentSnapshotCutoff, ContentSnapshotData, ContentSnapshotLine,
    ContentSnapshotTrigger, Event, EventData, KNOWN_EVENT_TYPES, RECOGNIZED_TEXT_SOURCE, RawEvent,
    RgbColor, TranscriptSegmentData, TranscriptSide, Window, WindowFraction,
};

const CALL_ID: &str = "call_01JD0000000000000000000000";
const EVENT_SCHEMA: &str = include_str!("../../../docs/public/schema/event.schema.json");

#[test]
fn every_event_type_matches_the_json_schema_and_round_trips() {
    let validator = validator();
    let fixtures = fixtures();

    assert_eq!(fixtures.len(), KNOWN_EVENT_TYPES.len());
    for fixture in fixtures {
        assert_acceptance(&validator, fixture.event_type, &fixture.valid, true);
        assert_acceptance(
            &validator,
            &format!("invalid {} payload", fixture.event_type),
            &fixture.invalid,
            false,
        );

        let event: Event = serde_json::from_value(fixture.valid.clone())
            .unwrap_or_else(|error| panic!("{} did not deserialize: {error}", fixture.event_type));
        let encoded = serde_json::to_value(&event)
            .unwrap_or_else(|error| panic!("{} did not serialize: {error}", fixture.event_type));
        assert_eq!(
            encoded, fixture.valid,
            "{} changed on round-trip",
            fixture.event_type
        );
    }
}

#[test]
fn schema_and_rust_accept_the_same_boundary_corpus() {
    let validator = validator();
    let valid_launch = envelope("app.launch", json!({}));

    let mut unknown_envelope_field = valid_launch.clone();
    unknown_envelope_field["unexpected"] = json!(true);
    let mut unknown_app_field = valid_launch.clone();
    unknown_app_field["app"]["unexpected"] = json!(true);
    let mut unknown_redaction_field = valid_launch.clone();
    unknown_redaction_field["redaction"]["unexpected"] = json!(true);
    let mut unknown_window_field = envelope("window.focus", json!({}));
    unknown_window_field["window"]["unexpected"] = json!(true);
    let mut unknown_element_field = envelope("ui.focus", json!({ "field_kind": null }));
    unknown_element_field["element"]["unexpected"] = json!(true);
    let mut missing_truncated = valid_launch.clone();
    missing_truncated
        .as_object_mut()
        .expect("envelope object")
        .remove("truncated");
    let mut invalid_timestamp = valid_launch.clone();
    invalid_timestamp["ts"] = json!("not-rfc3339");
    let mut invalid_mono_ns = valid_launch.clone();
    invalid_mono_ns["mono_ns"] = json!(-1);
    let mut maximum_integers = envelope(
        "ui.click",
        json!({ "button": "left", "click_count": u64::MAX }),
    );
    maximum_integers["mono_ns"] = json!(u64::MAX);
    maximum_integers["app"]["pid"] = json!(i64::MAX);
    maximum_integers["window"]["id"] = json!(i64::MIN);
    let mut invalid_ulid = valid_launch.clone();
    invalid_ulid["id"] = json!("evt_Z0000000000000000000000000");
    let unknown_type = envelope("future.event", json!({}));
    let mut content_with_v1 = envelope(
        "content.snapshot",
        json!({ "text": "Visible", "chars": 7, "cutoff": null, "trigger": "settle" }),
    );
    content_with_v1["v"] = json!(1);
    let mut existing_with_v2 = envelope("app.launch", json!({}));
    existing_with_v2["v"] = json!(2);
    let mut existing_with_v4 = envelope("app.launch", json!({}));
    existing_with_v4["v"] = json!(4);
    let mut existing_with_v5 = envelope("app.launch", json!({}));
    existing_with_v5["v"] = json!(5);
    let mut audio_input_with_v1 = envelope("audio_input.start", json!({}));
    audio_input_with_v1["v"] = json!(1);
    let mut audio_input_start_without_window = envelope("audio_input.start", json!({}));
    audio_input_start_without_window["window"] = Value::Null;
    let mut audio_input_start_element = envelope("audio_input.start", json!({}));
    audio_input_start_element["element"] = element();
    let mut audio_input_stop_window = envelope("audio_input.stop", json!({}));
    audio_input_stop_window["window"] = window();
    let segment = json!({ "call_id": CALL_ID, "side": "self", "text": null, "duration_ms": 0 });
    let mut segment_with_window = envelope("transcript.segment", segment.clone());
    segment_with_window["window"] = window();
    let mut segment_with_v1 = envelope("transcript.segment", segment.clone());
    segment_with_v1["v"] = json!(1);
    let mut lowercase_call_id = envelope("transcript.stop", json!({ "reason": "call_ended" }));
    lowercase_call_id["data"]["call_id"] = json!(CALL_ID.to_lowercase());
    let mut overflowing_call_id = lowercase_call_id.clone();
    overflowing_call_id["data"]["call_id"] = json!("call_81JD0000000000000000000000");
    let mut start_without_window = envelope(
        "transcript.start",
        json!({ "call_id": CALL_ID, "locale": "en-US", "site": null }),
    );
    start_without_window["window"] = Value::Null;

    let mut app_activate_without_window = envelope("app.activate", json!({}));
    app_activate_without_window["window"] = Value::Null;
    let mut app_activate_element = envelope("app.activate", json!({}));
    app_activate_element["element"] = element();
    let mut app_launch_window = valid_launch.clone();
    app_launch_window["window"] = window();
    let mut window_without_context = envelope("window.focus", json!({}));
    window_without_context["window"] = Value::Null;
    let mut ui_without_element = envelope("ui.focus", json!({ "field_kind": null }));
    ui_without_element["element"] = Value::Null;
    let mut input_with_element = envelope(
        "input.key",
        json!({
            "kind": "text", "modifiers": [], "count": 1,
            "combo": null, "text": null, "field_kind": null
        }),
    );
    input_with_element["element"] = element();

    let mut duplicate_modifiers = envelope(
        "input.key",
        json!({
            "kind": "shortcut", "modifiers": ["cmd", "cmd"], "count": 1,
            "combo": "cmd+s", "text": null, "field_kind": null
        }),
    );
    duplicate_modifiers["app"]["pid"] = json!(i64::MIN);

    let mut truncated_without_rule = envelope("app.launch", json!({}));
    truncated_without_rule["truncated"] = json!(true);
    let mut rule_without_truncated = envelope("app.launch", json!({}));
    rule_without_truncated["redaction"] = json!({ "applied": true, "rules": ["size_limit"] });
    let null_browser_url = envelope(
        "browser.navigate",
        json!({
            "url": null, "tab_title": "Example",
            "mode": "normal", "transition": null
        }),
    );

    let mut unknown_copy = envelope(
        "clipboard.copy",
        json!({
            "origin": "unknown", "content_kind": "text",
            "size_bytes": null, "text": null
        }),
    );
    unknown_copy["app"] = json!({ "name": "Unknown", "bundle_id": null, "pid": null });
    unknown_copy["window"] = Value::Null;
    let mut attributed_unknown_copy = unknown_copy.clone();
    attributed_unknown_copy["app"] =
        json!({ "name": "Frontmost", "bundle_id": "dev.example.App", "pid": 42 });
    let mut body_on_unknown_copy = unknown_copy.clone();
    body_on_unknown_copy["data"]["text"] = json!("private");

    let cases = [
        ("closed valid envelope", valid_launch, true),
        ("unknown envelope field", unknown_envelope_field, false),
        ("unknown app field", unknown_app_field, false),
        ("unknown redaction field", unknown_redaction_field, false),
        ("unknown window field", unknown_window_field, false),
        ("unknown element field", unknown_element_field, false),
        ("missing truncated", missing_truncated, false),
        ("invalid timestamp", invalid_timestamp, false),
        ("negative u64", invalid_mono_ns, false),
        ("integer boundaries", maximum_integers, true),
        ("ULID overflow", invalid_ulid, false),
        ("unknown event type", unknown_type, false),
        ("content snapshot with v1", content_with_v1, false),
        ("existing event with v2", existing_with_v2, false),
        ("existing event with v4", existing_with_v4, false),
        ("existing event with v5", existing_with_v5, false),
        ("audio input with v1", audio_input_with_v1, false),
        (
            "audio_input.start without window",
            audio_input_start_without_window,
            true,
        ),
        (
            "audio_input.start element",
            audio_input_start_element,
            false,
        ),
        ("audio_input.stop window", audio_input_stop_window, false),
        (
            "transcript.segment withheld text",
            envelope("transcript.segment", segment),
            true,
        ),
        ("transcript.segment window", segment_with_window, false),
        ("transcript.segment with v1", segment_with_v1, false),
        (
            "transcript.start without window",
            start_without_window,
            true,
        ),
        (
            "app.activate without window",
            app_activate_without_window,
            true,
        ),
        ("app.activate element", app_activate_element, false),
        ("app.launch window", app_launch_window, false),
        ("window event without window", window_without_context, false),
        ("ui event without element", ui_without_element, false),
        ("input event with element", input_with_element, false),
        ("duplicate modifiers", duplicate_modifiers, false),
        (
            "truncated without size_limit",
            truncated_without_rule,
            false,
        ),
        (
            "size_limit without truncated",
            rule_without_truncated,
            false,
        ),
        (
            "null browser URL without truncation",
            null_browser_url,
            false,
        ),
        ("unattributed clipboard copy", unknown_copy, true),
        (
            "attributed unknown clipboard copy",
            attributed_unknown_copy,
            false,
        ),
        (
            "body on unknown clipboard copy",
            body_on_unknown_copy,
            false,
        ),
    ];

    for (name, value, expected) in cases {
        assert_acceptance(&validator, name, &value, expected);
    }
}

#[test]
fn unordered_unique_modifiers_are_accepted_and_normalized() {
    let validator = validator();
    let unordered = envelope(
        "input.key",
        json!({
            "kind": "shortcut",
            "modifiers": ["fn", "ctrl", "opt", "shift", "cmd"],
            "count": 1,
            "combo": "cmd+shift+opt+ctrl+fn+s",
            "text": null,
            "field_kind": null
        }),
    );

    assert!(validator.is_valid(&unordered));
    let mut event: Event =
        serde_json::from_value(unordered).expect("unique modifiers should deserialize");
    let normalized = serde_json::to_value(&event).expect("normalized event should serialize");

    assert_eq!(
        normalized["data"]["modifiers"],
        json!(["cmd", "shift", "opt", "ctrl", "fn"])
    );

    let EventData::InputKey(data) = &mut event.data else {
        panic!("expected input.key data");
    };
    data.modifiers.reverse();
    let error =
        serde_json::to_value(event).expect_err("non-canonical modifiers must not serialize");
    assert!(
        error
            .to_string()
            .contains("modifiers must be sorted and unique")
    );
}

#[test]
fn truncated_browser_url_round_trips_with_the_size_limit_rule() {
    let validator = validator();
    let mut truncated = envelope(
        "browser.navigate",
        json!({
            "url": null, "tab_title": "Example",
            "mode": "normal", "transition": null
        }),
    );
    truncated["truncated"] = json!(true);
    truncated["redaction"] = json!({ "applied": true, "rules": ["size_limit"] });

    assert_acceptance(&validator, "truncated browser URL", &truncated, true);
    let event: Event = serde_json::from_value(truncated.clone()).expect("consistent marker");
    assert!(event.is_truncated());
    assert_eq!(serde_json::to_value(event).expect("round trip"), truncated);
}

#[test]
fn unknown_browser_mode_round_trips_without_becoming_normal() {
    let validator = validator();
    let value = envelope(
        "browser.navigate",
        json!({
            "url": "https://example.com/path", "tab_title": null,
            "mode": "unknown", "transition": "navigate"
        }),
    );

    assert_acceptance(&validator, "unknown browser mode", &value, true);
    let event: Event = serde_json::from_value(value.clone()).expect("unknown mode");
    let EventData::BrowserNavigate(data) = &event.data else {
        panic!("expected browser.navigate");
    };
    assert_eq!(data.mode, zanei_core::schema::BrowserMode::Unknown);
    assert_eq!(serde_json::to_value(event).expect("round trip"), value);
}

#[test]
fn serialization_rejects_mismatched_type_version_pairs() {
    let mut existing: Event =
        serde_json::from_value(envelope("app.launch", json!({}))).expect("existing event");
    existing.version = 2;
    assert!(serde_json::to_value(existing).is_err());

    let mut content: Event = serde_json::from_value(envelope(
        "content.snapshot",
        json!({ "text": "Visible", "chars": 7, "cutoff": null, "trigger": "settle" }),
    ))
    .expect("content event");
    content.version = 1;
    assert!(serde_json::to_value(content).is_err());
}

#[test]
fn retained_v2_content_snapshot_round_trips_without_inventing_a_cutoff() {
    let validator = validator();
    let mut legacy = envelope(
        "content.snapshot",
        json!({
            "text": "Visible", "chars": 7,
            "complete": false, "trigger": "settle"
        }),
    );
    legacy["v"] = json!(2);

    assert_acceptance(&validator, "retained v2 content.snapshot", &legacy, true);
    let event: Event = serde_json::from_value(legacy.clone()).expect("deserialize retained v2");
    let EventData::ContentSnapshot(data) = &event.data else {
        panic!("expected content.snapshot");
    };
    assert_eq!(data.cutoff(), None, "v2 has no recorded cutoff reason");
    assert_eq!(data.legacy_complete(), Some(false));
    assert_eq!(
        serde_json::to_value(event).expect("serialize retained v2"),
        legacy
    );
}

#[test]
fn content_snapshot_payload_shape_must_match_its_version_and_source() {
    // Catches mixed versions, a broken `lines` <=> `macos.ocr` invariant, and drift between
    // the schema and the Rust reader for each combination the events reference rejects.
    let validator = validator();
    let current = json!({ "text": "Visible", "chars": 7, "cutoff": null, "trigger": "settle" });
    let legacy = json!({ "text": "Visible", "chars": 7, "complete": true, "trigger": "settle" });
    let (mut lines, mut legacy_lines) = (current.clone(), legacy.clone());
    lines["lines"] = json!([line_json("Visible")]);
    legacy_lines["lines"] = lines["lines"].clone();
    let ocr = RECOGNIZED_TEXT_SOURCE;
    let snapshot = |version: u8, source: &str, data: &Value| {
        let mut value = envelope("content.snapshot", data.clone());
        value["v"] = json!(version);
        value["source"] = json!(source);
        value
    };

    for (name, value) in [
        ("v2 cutoff", snapshot(2, "macos.ax", &current)),
        ("v3 complete", snapshot(3, "macos.ax", &legacy)),
        ("v4 complete", snapshot(4, "macos.ax", &legacy)),
        ("v2 lines", snapshot(2, "macos.ax", &legacy_lines)),
        ("v3 lines", snapshot(3, ocr, &lines)),
        ("v4 ocr without lines", snapshot(4, ocr, &current)),
        ("v4 ax with lines", snapshot(4, "macos.ax", &lines)),
        (
            "v4 other source with lines",
            snapshot(4, "macos.workspace", &lines),
        ),
    ] {
        assert_acceptance(&validator, name, &value, false);
    }
}

#[test]
fn content_snapshot_versions_round_trip_in_their_own_shape() {
    // Catches a v3 event being relabelled, `lines` being dropped or invented, and a
    // size-limited OCR snapshot becoming unreadable.
    let validator = validator();
    let accessibility = envelope(
        "content.snapshot",
        json!({ "text": "Visible", "chars": 7, "cutoff": null, "trigger": "refresh" }),
    );
    let mut retained_v3 = accessibility.clone();
    retained_v3["v"] = json!(3);
    let mut recognized = accessibility.clone();
    recognized["source"] = json!(RECOGNIZED_TEXT_SOURCE);
    recognized["data"] = json!({
        "text": "Hello\nReply", "chars": 11, "cutoff": "bytes", "trigger": "settle",
        "lines": [
            line_json("Hello"),
            { "text": "Reply", "x": 0.0, "y": 1.0, "w": 0.0001, "h": 0.9999, "bg": "#000000", "ink": null }
        ]
    });
    let mut size_limited = recognized.clone();
    size_limited["data"]["lines"] = Value::Null;
    size_limited["truncated"] = json!(true);
    size_limited["redaction"] = json!({ "applied": true, "rules": ["size_limit"] });
    let mut null_lines_without_truncation = size_limited.clone();
    null_lines_without_truncation["truncated"] = json!(false);
    null_lines_without_truncation["redaction"] = json!({ "applied": false, "rules": [] });

    assert_acceptance(
        &validator,
        "null lines without truncation",
        &null_lines_without_truncation,
        false,
    );
    for (name, value) in [
        ("v4 accessibility text", accessibility),
        ("retained v3", retained_v3),
        ("v4 recognized text", recognized),
        ("size-limited lines", size_limited),
    ] {
        assert_acceptance(&validator, name, &value, true);
        let event: Event = serde_json::from_value(value.clone())
            .unwrap_or_else(|error| panic!("{name} did not deserialize: {error}"));
        assert_eq!(
            serde_json::to_value(&event).expect("serialize"),
            value,
            "{name} changed on round-trip"
        );
    }
}

#[test]
fn content_snapshot_lines_follow_the_published_field_rules() {
    // Catches lowercase or malformed colours, out-of-window boxes, a missing `ink`, or extra
    // line fields reaching the store, and off-grid positions being kept unrounded.
    let validator = validator();
    let recognized = |line: Value| {
        let mut value = envelope(
            "content.snapshot",
            json!({ "text": "Hello", "chars": 5, "cutoff": null, "trigger": "settle", "lines": [line] }),
        );
        value["source"] = json!(RECOGNIZED_TEXT_SOURCE);
        value
    };
    let with = |field: &str, field_value: Value| {
        let mut line = line_json("Hello");
        line[field] = field_value;
        recognized(line)
    };
    let mut missing_ink = line_json("Hello");
    missing_ink.as_object_mut().expect("line").remove("ink");

    let cases = [
        ("lowercase bg", with("bg", json!("#66db6e"))),
        ("short ink", with("ink", json!("#66DB6"))),
        ("x above 1", with("x", json!(1.0001))),
        ("negative w", with("w", json!(-0.1))),
        ("unknown line field", with("confidence", json!(0.5))),
        ("missing ink", recognized(missing_ink)),
    ];
    for (name, value) in cases {
        assert_acceptance(&validator, name, &value, false);
    }

    let off_grid = with("x", json!(0.123_46));
    assert_acceptance(&validator, "off-grid x", &off_grid, true);
    let event: Event = serde_json::from_value(off_grid).expect("off-grid x");
    let encoded = serde_json::to_value(&event).expect("serialize rounded x");
    assert_eq!(encoded["data"]["lines"][0]["x"], json!(0.1235));
}

#[test]
fn recognized_snapshot_redacts_every_line_and_drops_lines_grown_past_the_safety_limit() {
    // Catches secrets surviving in the layout copy of OCR text, and redaction markers growing
    // `lines` into an unbounded row.
    let validator = validator();
    let filter = PrivacyFilter::new(FilterConfig {
        redactors: vec![RedactorKind::Token],
        ..Default::default()
    });
    let normalized = normalized_recognized(vec![recognized_line("key token=abcd1234")]);
    assert_eq!(normalized.event.version, 4);
    let redacted = filter
        .process(normalized)
        .expect("snapshot remains in scope");
    let encoded = serde_json::to_value(&redacted).expect("serialize redacted snapshot");
    assert_eq!(encoded["data"]["text"], "key token=[REDACTED:token]");
    assert_eq!(
        encoded["data"]["lines"][0]["text"],
        "key token=[REDACTED:token]"
    );
    assert_eq!(encoded["redaction"]["rules"], json!(["token"]));

    let email_filter = PrivacyFilter::new(FilterConfig {
        redactors: vec![RedactorKind::Email],
        ..Default::default()
    });
    let mut lines = Vec::new();
    while serialized_len(&lines, "a@b.co a@b.co a@b.co") <= CONTENT_SNAPSHOT_SAFETY_MAX_BYTES {
        lines.push(recognized_line("a@b.co a@b.co a@b.co"));
    }
    lines.pop();
    let normalized = normalized_recognized(lines);
    assert!(!normalized.event.is_truncated(), "fits before redaction");
    let limited = email_filter
        .process(normalized)
        .expect("snapshot remains in scope");
    let encoded = serde_json::to_value(&limited).expect("serialize size-limited snapshot");
    assert_acceptance(
        &validator,
        "size-limited recognized snapshot",
        &encoded,
        true,
    );
    assert_eq!(encoded["data"]["lines"], Value::Null);
    assert!(
        encoded["data"]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("[REDACTED:email]"))
    );
    assert_eq!(encoded["truncated"], true);
    assert_eq!(
        encoded["redaction"]["rules"],
        json!(["size_limit", "email"])
    );
}

#[test]
fn content_snapshot_redaction_and_independent_size_boundaries_are_preserved() {
    let original = "Contact alice@example.com";
    let filter = PrivacyFilter::new(FilterConfig {
        redactors: vec![RedactorKind::Email],
        ..Default::default()
    });
    let redacted = filter
        .process(normalized_snapshot(original.to_owned(), None))
        .expect("snapshot remains in scope");
    let EventData::ContentSnapshot(data) = redacted.data else {
        panic!("expected content.snapshot");
    };
    assert_eq!(data.text.as_deref(), Some("Contact [REDACTED:email]"));
    assert_eq!(data.chars, original.chars().count() as u64);
    assert_eq!(data.cutoff(), Some(None));
    assert_eq!(redacted.redaction.rules, ["email"]);

    for bytes in [32 * 1024, 32 * 1024 + 1, CONTENT_SNAPSHOT_SAFETY_MAX_BYTES] {
        let cutoff = (bytes > 32 * 1024).then_some(ContentSnapshotCutoff::Bytes);
        let event = normalized_snapshot("x".repeat(bytes), cutoff).event;
        let EventData::ContentSnapshot(data) = &event.data else {
            panic!("expected content.snapshot");
        };
        assert_eq!(data.text.as_ref().map(String::len), Some(bytes));
        assert_eq!(data.chars, bytes as u64);
        assert_eq!(data.cutoff(), Some(cutoff));
        assert!(!event.is_truncated());
    }

    let oversized_bytes = CONTENT_SNAPSHOT_SAFETY_MAX_BYTES + 1;
    let event = normalized_snapshot(
        "x".repeat(oversized_bytes),
        Some(ContentSnapshotCutoff::Bytes),
    )
    .event;
    let EventData::ContentSnapshot(data) = &event.data else {
        panic!("expected content.snapshot");
    };
    assert_eq!(data.text, None);
    assert_eq!(data.chars, oversized_bytes as u64);
    assert_eq!(data.cutoff(), Some(Some(ContentSnapshotCutoff::Bytes)));
    assert!(event.is_truncated());
}

#[test]
fn transcript_text_is_redacted_size_limited_and_withheld_like_other_text_bodies() {
    // Catches a new text body slipping past redaction, the size limit, or text-content filters.
    let redacting = PrivacyFilter::new(FilterConfig {
        redactors: vec![RedactorKind::Email],
        ..Default::default()
    });
    let spoken = redacting
        .process(normalized_segment("mail alice@example.com"))
        .expect("segment in scope");
    let EventData::TranscriptSegment(data) = &spoken.data else {
        panic!("expected transcript.segment");
    };
    assert_eq!(data.text.as_deref(), Some("mail [REDACTED:email]"));
    assert_eq!(spoken.redaction.rules, ["email"]);

    let oversized = redacting
        .process(normalized_segment(&"x".repeat(TEXT_FIELD_MAX_BYTES + 1)))
        .expect("segment in scope");
    let encoded = serde_json::to_value(&oversized).expect("serialize oversized segment");
    assert_acceptance(&validator(), "size-limited segment", &encoded, true);
    assert_eq!(encoded["data"]["text"], Value::Null);
    assert_eq!(encoded["truncated"], true);

    let withholding = PrivacyFilter::new(FilterConfig {
        text_content: ScopedFilterConfig {
            exclude_apps: vec!["us.zoom.xos".to_owned()],
            ..Default::default()
        },
        ..Default::default()
    });
    let withheld = withholding
        .process(normalized_segment("hello"))
        .expect("segment kept without its text");
    let EventData::TranscriptSegment(data) = &withheld.data else {
        panic!("expected transcript.segment");
    };
    assert_eq!(data.text, None);
    assert_eq!(data.side, TranscriptSide::Others);
}

fn normalized_segment(text: &str) -> zanei_core::normalize::NormalizedEvent {
    normalize(
        RawEvent {
            observed_at: None,
            source: "macos.speech".to_owned(),
            event_type: "transcript.segment".to_owned(),
            app: App {
                name: "zoom.us".to_owned(),
                bundle_id: Some("us.zoom.xos".to_owned()),
                pid: Some(42),
            },
            window: None,
            element: None,
            data: EventData::TranscriptSegment(TranscriptSegmentData {
                call_id: CallId::parse(CALL_ID).expect("call id"),
                side: TranscriptSide::Others,
                text: Some(text.to_owned()),
                duration_ms: 1_500,
            }),
            capture_context: Default::default(),
        },
        OffsetDateTime::UNIX_EPOCH,
        1,
    )
    .expect("valid transcript segment")
}

fn normalized_snapshot(
    text: String,
    cutoff: Option<ContentSnapshotCutoff>,
) -> zanei_core::normalize::NormalizedEvent {
    let chars = text.chars().count() as u64;
    normalize(
        RawEvent {
            observed_at: None,
            source: "macos.ax".to_owned(),
            event_type: "content.snapshot".to_owned(),
            app: App {
                name: "Example".to_owned(),
                bundle_id: Some("com.example.App".to_owned()),
                pid: Some(42),
            },
            window: Some(Window {
                title: Some("Example window".to_owned()),
                id: Some(7),
            }),
            element: None,
            data: EventData::ContentSnapshot(ContentSnapshotData::new(
                Some(text),
                chars,
                cutoff,
                ContentSnapshotTrigger::Settle,
            )),
            capture_context: Default::default(),
        },
        OffsetDateTime::UNIX_EPOCH,
        1,
    )
    .expect("valid content snapshot")
}

fn normalized_recognized(
    lines: Vec<ContentSnapshotLine>,
) -> zanei_core::normalize::NormalizedEvent {
    let text = lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let chars = text.chars().count() as u64;
    normalize(
        RawEvent {
            observed_at: None,
            source: RECOGNIZED_TEXT_SOURCE.to_owned(),
            event_type: "content.snapshot".to_owned(),
            app: App {
                name: "Example".to_owned(),
                bundle_id: Some("com.example.App".to_owned()),
                pid: Some(42),
            },
            window: Some(Window {
                title: Some("Example window".to_owned()),
                id: Some(7),
            }),
            element: None,
            data: EventData::ContentSnapshot(ContentSnapshotData::recognized(
                Some(text),
                chars,
                None,
                ContentSnapshotTrigger::Settle,
                lines,
            )),
            capture_context: Default::default(),
        },
        OffsetDateTime::UNIX_EPOCH,
        1,
    )
    .expect("valid recognized snapshot")
}

fn recognized_line(text: &str) -> ContentSnapshotLine {
    let fraction = |ratio| WindowFraction::from_ratio(ratio).expect("fraction");
    ContentSnapshotLine {
        text: text.to_owned(),
        x: fraction(0.25),
        y: fraction(0.5),
        w: fraction(0.3333),
        h: fraction(0.02),
        bg: RgbColor {
            red: 0x54,
            green: 0x54,
            blue: 0x54,
        },
        ink: Some(RgbColor {
            red: 0xFF,
            green: 0xFF,
            blue: 0xFF,
        }),
    }
}

fn serialized_len(lines: &[ContentSnapshotLine], next: &str) -> usize {
    let mut candidate = lines.to_vec();
    candidate.push(recognized_line(next));
    serde_json::to_vec(&candidate).expect("lines").len()
}

fn line_json(text: &str) -> Value {
    json!({
        "text": text, "x": 0.66, "y": 0.1234, "w": 0.15, "h": 0.02,
        "bg": "#66DB6E", "ink": "#0A0B0C"
    })
}

fn validator() -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(EVENT_SCHEMA).expect("schema must be JSON");
    jsonschema::draft202012::options()
        .should_validate_formats(true)
        .build(&schema)
        .expect("schema must compile")
}

fn assert_acceptance(validator: &jsonschema::Validator, name: &str, value: &Value, expected: bool) {
    let schema_accepts = validator.is_valid(value);
    let rust_accepts = serde_json::from_value::<Event>(value.clone()).is_ok();
    assert_eq!(
        schema_accepts,
        expected,
        "schema acceptance mismatch for {name}: {:?}",
        validator.iter_errors(value).collect::<Vec<_>>()
    );
    assert_eq!(
        rust_accepts, expected,
        "Rust acceptance mismatch for {name}"
    );
    assert_eq!(
        schema_accepts, rust_accepts,
        "schema and Rust disagree for {name}"
    );
}

struct Fixture {
    event_type: &'static str,
    valid: Value,
    invalid: Value,
}

fn fixtures() -> Vec<Fixture> {
    vec![
        fixture("app.activate", json!({}), json!({ "prev_bundle_id": null })),
        fixture("app.launch", json!({}), json!({ "unexpected": true })),
        fixture("app.terminate", json!({}), json!({ "unexpected": true })),
        fixture("window.focus", json!({}), json!({ "unexpected": true })),
        fixture("window.title", json!({ "prev_title": null }), json!({})),
        fixture("ui.focus", json!({ "field_kind": null }), json!({})),
        fixture(
            "ui.click",
            json!({ "button": "left", "click_count": 1 }),
            json!({ "button": "left", "click_count": 0 }),
        ),
        fixture(
            "ui.value",
            json!({ "field_kind": null, "value_len": 0, "text": null }),
            json!({ "field_kind": null, "value_len": -1, "text": null }),
        ),
        fixture(
            "input.key",
            json!({
                "kind": "text", "modifiers": [], "count": 1,
                "combo": null, "text": null, "field_kind": null
            }),
            json!({
                "kind": "text", "modifiers": [], "count": 0,
                "combo": null, "text": null, "field_kind": null
            }),
        ),
        fixture(
            "input.scroll",
            json!({ "direction": "down", "amount": 1.0, "count": 1 }),
            json!({ "direction": "down", "amount": 1.0, "count": 0 }),
        ),
        fixture(
            "browser.navigate",
            json!({
                "url": "https://example.com/path", "tab_title": null,
                "mode": "normal", "transition": "navigate"
            }),
            json!({
                "url": "https://example.com/path", "tab_title": null,
                "mode": "incognito", "transition": null
            }),
        ),
        fixture(
            "clipboard.copy",
            json!({
                "origin": "copy_shortcut", "content_kind": "text",
                "size_bytes": null, "text": null
            }),
            json!({ "content_kind": "text", "size_bytes": null, "text": null }),
        ),
        fixture(
            "clipboard.paste",
            json!({
                "content_kind": "text", "size_bytes": null,
                "text": null, "field_kind": null
            }),
            json!({ "content_kind": "text", "size_bytes": null, "text": null }),
        ),
        fixture(
            "content.snapshot",
            json!({
                "text": "Visible text", "chars": 12,
                "cutoff": null, "trigger": "settle"
            }),
            json!({
                "text": "Visible text", "chars": 12,
                "cutoff": null, "trigger": "unknown"
            }),
        ),
        fixture(
            "audio_input.start",
            json!({}),
            json!({ "unexpected": true }),
        ),
        fixture("audio_input.stop", json!({}), json!({ "unexpected": true })),
        fixture(
            "transcript.start",
            json!({ "call_id": CALL_ID, "locale": "ja-JP", "site": "meet.google.com" }),
            json!({ "call_id": "evt_01JD0000000000000000000000", "locale": "ja-JP", "site": null }),
        ),
        fixture(
            "transcript.segment",
            json!({ "call_id": CALL_ID, "side": "others", "text": "Hello", "duration_ms": 1200 }),
            json!({ "call_id": CALL_ID, "side": "them", "text": "Hello", "duration_ms": 1200 }),
        ),
        fixture(
            "transcript.stop",
            json!({ "call_id": CALL_ID, "reason": "call_ended" }),
            json!({ "call_id": CALL_ID, "reason": "hung_up" }),
        ),
    ]
}

fn fixture(event_type: &'static str, valid_data: Value, invalid_data: Value) -> Fixture {
    Fixture {
        event_type,
        valid: envelope(event_type, valid_data),
        invalid: envelope(event_type, invalid_data),
    }
}

fn envelope(event_type: &str, data: Value) -> Value {
    let mut value = json!({
        "v": match event_type {
            "content.snapshot" => 4,
            "audio_input.start" | "audio_input.stop" | "transcript.start" | "transcript.segment"
            | "transcript.stop" => 5,
            _ => 1,
        },
        "id": format!("evt_{}", ulid::Ulid::new()),
        "ts": "2026-08-16T12:34:56.789Z",
        "mono_ns": 123456789,
        "source": "macos.ax",
        "type": event_type,
        "app": {
            "name": "Example",
            "bundle_id": "com.example.App",
            "pid": 42
        },
        "window": null,
        "element": null,
        "data": data,
        "truncated": false,
        "redaction": { "applied": false, "rules": [] }
    });

    if matches!(
        event_type,
        "app.activate"
            | "window.focus"
            | "window.title"
            | "ui.focus"
            | "ui.click"
            | "ui.value"
            | "input.key"
            | "input.scroll"
            | "browser.navigate"
            | "clipboard.copy"
            | "clipboard.paste"
            | "content.snapshot"
            | "audio_input.start"
            | "transcript.start"
    ) {
        value["window"] = window();
    }
    if matches!(event_type, "ui.focus" | "ui.click" | "ui.value") {
        value["element"] = element();
    }
    value
}

fn window() -> Value {
    json!({ "title": "Example window", "id": 7 })
}

fn element() -> Value {
    json!({ "role": "AXButton", "title": "Example element", "value": null })
}
