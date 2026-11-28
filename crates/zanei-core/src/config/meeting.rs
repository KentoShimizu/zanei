use serde::{Deserialize, Serialize};

use super::ConfigError;
use super::validation::{domains, nonempty_unique};

/// Call apps listened to by default, by bundle identifier: Zoom, Microsoft Teams, Slack, Webex.
const DEFAULT_CALL_APPS: [&str; 4] = [
    "us.zoom.xos",
    "com.microsoft.teams2",
    "com.tinyspeck.slackmacgap",
    "Cisco-Systems.Spark",
];
/// Meeting sites listened to by default in Chrome and Safari; subdomains are included.
const DEFAULT_CALL_SITES: [&str; 4] = [
    "meet.google.com",
    "teams.microsoft.com",
    "teams.live.com",
    "zoom.us",
];

/// Which calls may be offered for transcription. Removing an entry stops offering it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MeetingConfig {
    pub call_apps: Vec<String>,
    pub call_sites: Vec<String>,
    /// The speech locale, such as `ja-JP`. Absent: the first supported macOS preferred language.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

impl Default for MeetingConfig {
    fn default() -> Self {
        Self {
            call_apps: DEFAULT_CALL_APPS.map(str::to_owned).to_vec(),
            call_sites: DEFAULT_CALL_SITES.map(str::to_owned).to_vec(),
            locale: None,
        }
    }
}

impl MeetingConfig {
    pub(super) fn validate(&self) -> Result<(), ConfigError> {
        nonempty_unique("meeting.call_apps", &self.call_apps)?;
        if let Some(app) = self.call_apps.iter().find(|app| !is_bundle_id(app)) {
            return Err(ConfigError::InvalidListValue {
                field: "meeting.call_apps",
                value: app.clone(),
            });
        }
        domains("meeting.call_sites", &self.call_sites)?;
        match &self.locale {
            Some(locale) if !is_locale(locale) => Err(ConfigError::InvalidValue {
                field: "meeting.locale",
                value: locale.clone(),
            }),
            _ => Ok(()),
        }
    }
}

/// Dot-separated segments of ASCII letters, digits, and `-`, as in `us.zoom.xos`. Display names
/// are refused: a call is matched by the app's bundle identifier only.
fn is_bundle_id(value: &str) -> bool {
    value.contains('.')
        && value.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

/// A language subtag of 2–3 letters followed by subtags of 2–8 letters or digits: `ja-JP`, `en-US`.
fn is_locale(value: &str) -> bool {
    let mut subtags = value.split('-');
    let language = subtags.next().unwrap_or_default();
    (2..=3).contains(&language.len())
        && language.bytes().all(|byte| byte.is_ascii_alphabetic())
        && subtags.all(|subtag| {
            (2..=8).contains(&subtag.len())
                && subtag.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

#[cfg(test)]
mod tests {
    use super::super::{CaptureSource, Config, ConfigError};

    #[test]
    fn transcription_is_off_by_default_and_lists_the_default_calls() {
        let config = Config::default();
        assert!(!config.capture.sources.contains(&CaptureSource::Transcript));
        assert!(
            config
                .meeting
                .call_apps
                .iter()
                .any(|app| app == "us.zoom.xos")
        );
        assert!(
            config
                .meeting
                .call_sites
                .iter()
                .any(|site| site == "meet.google.com")
        );
        assert_eq!(config.meeting.locale, None);

        let enabled = Config::from_toml(
            "[capture]\nsources = [\"transcript\"]\n[meeting]\ncall_apps = []\nlocale = \"en-US\"",
        )
        .expect("transcript source with an empty app list");
        assert_eq!(enabled.capture.sources, [CaptureSource::Transcript]);
        assert!(enabled.meeting.call_apps.is_empty());
        assert_eq!(
            enabled.meeting.call_sites,
            Config::default().meeting.call_sites
        );
    }

    #[test]
    fn rejects_display_names_urls_and_malformed_locales() {
        for (input, field) in [
            ("call_apps = [\"zoom.us\", \"Zoom\"]", "meeting.call_apps"),
            ("call_apps = [\"us.zoom..xos\"]", "meeting.call_apps"),
            (
                "call_apps = [\"us.zoom.xos\", \"US.ZOOM.XOS\"]",
                "meeting.call_apps",
            ),
            (
                "call_sites = [\"https://meet.google.com\"]",
                "meeting.call_sites",
            ),
            (
                "call_sites = [\"meet.google.com/abc\"]",
                "meeting.call_sites",
            ),
            ("locale = \"Japanese\"", "meeting.locale"),
            ("locale = \"ja_JP\"", "meeting.locale"),
            ("locale = \"\"", "meeting.locale"),
        ] {
            let result = Config::from_toml(&format!("[meeting]\n{input}"));
            assert!(
                matches!(
                    &result,
                    Err(ConfigError::InvalidListValue { field: rejected, .. }
                        | ConfigError::DuplicateValue { field: rejected, .. }
                        | ConfigError::InvalidValue { field: rejected, .. })
                        if *rejected == field
                ),
                "{input}: {result:?}"
            );
        }
        assert!(Config::from_toml("[meeting]\nunknown = true").is_err());
    }
}
