//! The optional permissions of call transcription in `doctor`'s human output.

use zanei_core::meeting::{MeetingAction, MeetingAvailability};

const GUIDANCE: &str = "\nCall transcription (optional): Zanei needs the microphone and System Audio Recording permissions to transcribe calls. Recording works without them. While Zanei is running, run `zanei meeting prepare` and macOS asks for the ones it has not asked about yet. If no dialog appears, open System Settings → Privacy & Security and switch Zanei ON under Microphone and under Screen & System Audio Recording → System Audio Recording Only.\n";

/// The rows the permission table adds on a Mac that can transcribe. A Mac that cannot, or a
/// recorder that has not reported, shows none: nothing is asked there.
pub(super) fn rows(availability: Option<&MeetingAvailability>) -> String {
    let missing = match availability {
        Some(MeetingAvailability::Available) => &[][..],
        Some(MeetingAvailability::ActionRequired(actions)) => actions.as_slice(),
        Some(MeetingAvailability::Unavailable(_)) | None => return String::new(),
    };
    [
        ("microphone", MeetingAction::Microphone),
        ("system_audio", MeetingAction::AudioCapture),
    ]
    .into_iter()
    .map(|(name, action)| {
        let status = if missing.contains(&action) {
            "not_granted"
        } else {
            "granted"
        };
        format!("{name:<16} {status:<15} optional; call transcription\n")
    })
    .collect()
}

/// How to grant the permissions, when either is missing.
pub(super) fn guidance(availability: Option<&MeetingAvailability>) -> Option<&'static str> {
    let Some(MeetingAvailability::ActionRequired(actions)) = availability else {
        return None;
    };
    actions
        .iter()
        .any(|action| {
            matches!(
                action,
                MeetingAction::Microphone | MeetingAction::AudioCapture
            )
        })
        .then_some(GUIDANCE)
}
