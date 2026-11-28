use serde::{Deserialize, Serialize};

use super::ConfigError;

/// Call transcription. Every call is offered for consent before anything is transcribed.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MeetingConfig {
    /// The speech locale, such as `ja-JP`. Absent: the first supported macOS preferred language.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

impl MeetingConfig {
    pub(super) fn validate(&self) -> Result<(), ConfigError> {
        match &self.locale {
            Some(locale) if !is_locale(locale) => Err(ConfigError::InvalidValue {
                field: "meeting.locale",
                value: locale.clone(),
            }),
            _ => Ok(()),
        }
    }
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
    use super::super::{Config, ConfigError};

    #[test]
    fn accepts_a_locale_and_rejects_malformed_ones_and_unknown_keys() {
        let config = Config::from_toml("[meeting]\nlocale = \"en-US\"").expect("locale");
        assert_eq!(config.meeting.locale.as_deref(), Some("en-US"));

        for input in [
            "locale = \"Japanese\"",
            "locale = \"ja_JP\"",
            "locale = \"\"",
        ] {
            let result = Config::from_toml(&format!("[meeting]\n{input}"));
            assert!(
                matches!(
                    &result,
                    Err(ConfigError::InvalidValue {
                        field: "meeting.locale",
                        ..
                    })
                ),
                "{input}: {result:?}"
            );
        }
        assert!(Config::from_toml("[meeting]\nunknown = true").is_err());
    }
}
