use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use super::model::is_canonical_ulid;
use super::payload::deserialize_required_nullable;

const CALL_ID_PREFIX: &str = "call_";

/// The recorder's identifier of one call, from detection until the call ends. Every
/// `transcript.*` event, host event, and meeting request names its call with it.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct CallId(String);

#[derive(Debug, thiserror::Error)]
#[error("call id must be call_ followed by a ULID: {0}")]
pub struct InvalidCallId(String);

impl CallId {
    /// A new identifier for a call the recorder has just detected.
    #[must_use]
    pub fn generate() -> Self {
        Self(format!("{CALL_ID_PREFIX}{}", ulid::Ulid::new()))
    }

    pub fn parse(value: &str) -> Result<Self, InvalidCallId> {
        value
            .strip_prefix(CALL_ID_PREFIX)
            .filter(|ulid| is_canonical_ulid(ulid))
            .map(|_| Self(value.to_owned()))
            .ok_or_else(|| InvalidCallId(value.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CallId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for CallId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// Whose speech a segment is: the user's microphone, or the audio the call app played.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptSide {
    #[serde(rename = "self")]
    Myself,
    Others,
}

/// Why the recorder stopped transcribing a call.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptStopReason {
    UserStopped,
    CallEnded,
    Paused,
    Excluded,
    PermissionLost,
    CaptureFailed,
    TranscriberFailed,
    Shutdown,
    /// The recorder exited without stopping; its next start closes the call.
    Interrupted,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptStartData {
    pub call_id: CallId,
    pub locale: String,
    /// The meeting site's host for a call in a browser; never a URL.
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub site: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptSegmentData {
    pub call_id: CallId,
    pub side: TranscriptSide,
    /// Null when a privacy rule withholds text bodies or the text exceeds the size limit.
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub text: Option<String>,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptStopData {
    pub call_id: CallId,
    pub reason: TranscriptStopReason,
}

#[cfg(test)]
mod tests {
    use super::CallId;

    #[test]
    fn call_ids_are_prefixed_ulids() {
        let generated = CallId::generate();
        assert_eq!(
            CallId::parse(generated.as_str()).expect("generated id"),
            generated
        );
        for invalid in [
            "",
            "call_",
            "evt_01JD0000000000000000000000",
            "call_01JD000000000000000000000",
            "call_01JD0000000000000000000000 ",
            "call_01jd0000000000000000000000",
            "call_81JD0000000000000000000000",
            "call_01JD00000000000000000000L0",
            "call_../../etc",
        ] {
            assert!(CallId::parse(invalid).is_err(), "{invalid:?} was accepted");
        }
    }
}
