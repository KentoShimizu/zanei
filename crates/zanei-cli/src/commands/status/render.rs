use std::fmt::Display;

use zanei_core::OcrFallback;
use zanei_core::meeting::{
    MeetingAction, MeetingAvailability, MeetingReport, MeetingState, MeetingUnavailable,
};

use super::model::{CaptureScopeReport, StatusReport, StoreWriteState};
use crate::commands::human_text::sanitize_human_text;

pub(super) fn print_human(report: &StatusReport) {
    print!("{}", render_human(report));
}

pub(super) fn render_human(report: &StatusReport) -> String {
    let mut lines = vec![
        format!("STATE             {}", report.state.as_str()),
        format!("PAUSED            {}", display_optional(report.paused)),
        format!(
            "STORED PAUSE      {}",
            display_optional(report.paused_persisted)
        ),
        format!(
            "SINCE             {}",
            display_optional(report.since.as_deref())
        ),
        format!(
            "INSTANCE          {}",
            display_optional(report.instance.as_deref())
        ),
        format!(
            "MODE              {}",
            display_optional(report.mode.as_deref())
        ),
        format!(
            "EVENTS CAPTURED   {}",
            display_optional(report.events_captured)
        ),
        format!(
            "EVENTS DROPPED    {}",
            display_optional(report.events_dropped)
        ),
        format!(
            "LAST EVENT        {}",
            display_optional(report.last_event_ts.as_deref())
        ),
        format!("HEARTBEAT         {}", heartbeat_text(report)),
        format!(
            "STORE WRITES      {}",
            report
                .store_write_state
                .map_or("-", StoreWriteState::as_str)
        ),
        format!(
            "STORE             {}{}",
            report.store.path,
            match report.store.encryption {
                Some("sqlcipher") => " (encrypted)",
                Some(_) => " (plaintext; the recorder encrypts it on its next start)",
                None => "",
            }
        ),
    ];
    lines.extend(report.store.retired_plaintext.iter().map(|retired| {
        format!("PREVIOUS STORE    {retired} (plaintext; read until it ages out of retention)")
    }));
    lines.push(capture_setting(
        "TEXT CONTENT      ",
        report.capture.text_content,
        &report.capture.text_scope,
        "capture.text_content",
    ));
    let mut content_snapshot = capture_setting(
        "CONTENT SNAPSHOT  ",
        report.capture.content_snapshot,
        &report.capture.snapshot_scope,
        "capture.content_snapshot",
    );
    if report.capture.content_snapshot {
        content_snapshot.push_str(", ocr: ");
        content_snapshot.push_str(report.capture.ocr.map_or("unknown", ocr_text));
    }
    lines.push(content_snapshot);
    lines.push(format!(
        "MEETING           {}",
        report
            .meeting
            .as_ref()
            .map_or_else(|| "-".to_owned(), meeting_text)
    ));
    lines.push(format!("PERMISSIONS OK    {}", report.permissions_ok));
    match &report.collector_failures {
        None => lines.push("COLLECTOR FAILURES -".to_owned()),
        Some(failures) if failures.is_empty() => {
            lines.push("COLLECTOR FAILURES none".to_owned());
        }
        Some(failures) => {
            lines.push("COLLECTOR FAILURES".to_owned());
            lines.extend(failures.iter().map(|(component, count)| {
                format!("  {}: {count}", sanitize_human_text(component))
            }));
        }
    }
    if report.degraded.is_empty() {
        lines.push("DEGRADED          false".to_owned());
    } else {
        lines.push("DEGRADED          true".to_owned());
        lines.extend(report.degraded.iter().map(|(component, reason)| {
            format!(
                "  {}: {}",
                sanitize_human_text(component),
                sanitize_human_text(reason)
            )
        }));
    }
    format!("{}\n", lines.join("\n"))
}

fn display_optional<T: Display>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

fn heartbeat_text(report: &StatusReport) -> String {
    report.heartbeat_freshness.map_or_else(
        || "-".to_owned(),
        |freshness| {
            format!(
                "{}{}",
                freshness.as_str(),
                report
                    .heartbeat_age_s
                    .map(|age| format!(" ({age}s old)"))
                    .unwrap_or_default()
            )
        },
    )
}

fn capture_setting(
    label: &str,
    enabled: bool,
    scope: &CaptureScopeReport,
    config_key: &str,
) -> String {
    if enabled {
        format!("{label}on (apps: {}, sites: {})", scope.apps, scope.sites)
    } else {
        format!("{label}off (opt-in: zanei config set {config_key} true)")
    }
}

const fn ocr_text(state: OcrFallback) -> &'static str {
    match state {
        OcrFallback::On => "on",
        OcrFallback::Off => "off (Screen Recording not granted)",
        OcrFallback::Unavailable => "unavailable (macOS 14+)",
    }
}

fn meeting_text(report: &MeetingReport) -> String {
    let availability = match &report.availability {
        MeetingAvailability::Available => "available".to_owned(),
        MeetingAvailability::ActionRequired(actions) => format!(
            "action required ({}; run `zanei meeting prepare`)",
            actions
                .iter()
                .map(|action| match action {
                    MeetingAction::Microphone => "microphone",
                    MeetingAction::AudioCapture => "system audio",
                    MeetingAction::SpeechModel => "speech model",
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        MeetingAvailability::Unavailable(reason) => format!(
            "unavailable ({})",
            match reason {
                MeetingUnavailable::OsTooOld => "macOS 26+",
                MeetingUnavailable::NoAppleSilicon => "Apple silicon",
                MeetingUnavailable::LocaleUnsupported => "meeting.locale is not supported",
                MeetingUnavailable::SourceOff => "opt-in: add transcript to capture.sources",
                MeetingUnavailable::HelperUnavailable => "zanei-meeting helper unavailable",
            }
        ),
    };
    let state = match &report.state {
        MeetingState::Idle => "idle".to_owned(),
        MeetingState::AwaitingConsent { call_id, app, .. } => format!(
            "awaiting consent for a call in {} ({call_id})",
            sanitize_human_text(&app.name)
        ),
        MeetingState::Recording { call_id, app, .. } => format!(
            "transcribing a call in {} ({call_id})",
            sanitize_human_text(&app.name)
        ),
    };
    format!("{availability}, {state}")
}
