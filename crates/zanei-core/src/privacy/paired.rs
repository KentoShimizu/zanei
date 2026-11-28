//! Pairs each `audio_input.stop` with the start this boundary admitted.
//!
//! A stop carries no window and no page, so the filters cannot judge it as they judged its
//! start. Instead a stop is stored exactly when it closes a start that was admitted for
//! storage, or one the store already holds; any other stop is dropped.

use std::collections::BTreeSet;

use super::{PendingEvent, PrivacyFilter};
use crate::normalize::NormalizedEvent;
use crate::schema::{App, EventData};

/// One app's use of audio input, as starts and stops pair it: by bundle identifier,
/// else by name.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum UseKey {
    Bundle(String),
    Name(String),
}

impl UseKey {
    #[must_use]
    pub fn of(app: &App) -> Self {
        app.bundle_id
            .clone()
            .map_or_else(|| Self::Name(app.name.clone()), Self::Bundle)
    }
}

/// The uses whose start was admitted for storage and whose stop has not been yet.
#[derive(Debug, Default)]
pub struct PairedUses {
    open: BTreeSet<UseKey>,
}

impl PairedUses {
    /// Starts from the uses the store records as open.
    pub fn new<'a>(open: impl IntoIterator<Item = &'a App>) -> Self {
        Self {
            open: open.into_iter().map(UseKey::of).collect(),
        }
    }

    /// Applies `filter` to a new event, pairing a stop with its admitted start.
    pub fn admit(
        &mut self,
        filter: &PrivacyFilter,
        normalized: NormalizedEvent,
    ) -> Option<PendingEvent> {
        let key = UseKey::of(&normalized.event.app);
        match normalized.event.data {
            EventData::AudioInputStart(_) => {
                let admitted = filter.process_pending(normalized)?;
                self.open.insert(key);
                Some(admitted)
            }
            EventData::AudioInputStop(_) => self.open.remove(&key).then_some(PendingEvent {
                event: normalized.event,
                selectors: normalized.selectors,
            }),
            _ => filter.process_pending(normalized),
        }
    }

    /// Applies a replacement `filter` to admitted events not yet stored, in the order they
    /// were admitted. A start the replacement drops takes its stop with it.
    pub fn readmit(
        &mut self,
        filter: &PrivacyFilter,
        events: Vec<PendingEvent>,
    ) -> Vec<PendingEvent> {
        let mut dropped_starts = BTreeSet::new();
        events
            .into_iter()
            .filter_map(|pending| {
                let key = UseKey::of(&pending.event.app);
                match pending.event.data {
                    EventData::AudioInputStart(_) => {
                        let kept = filter.reprocess(pending);
                        if kept.is_some() {
                            dropped_starts.remove(&key);
                        } else {
                            self.open.remove(&key);
                            dropped_starts.insert(key);
                        }
                        kept
                    }
                    EventData::AudioInputStop(_) => {
                        (!dropped_starts.remove(&key)).then_some(pending)
                    }
                    _ => filter.reprocess(pending),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::config::FilterConfig;
    use crate::normalize::NormalizedEvent;
    use crate::schema::{App, EmptyData, Event, EventData, Redaction};

    use super::{PairedUses, PrivacyFilter};

    fn event(name: &str, start: bool) -> NormalizedEvent {
        let data = if start {
            EventData::AudioInputStart(EmptyData {})
        } else {
            EventData::AudioInputStop(EmptyData {})
        };
        let event = Event {
            version: 5,
            id: String::new(),
            ts: String::new(),
            mono_ns: 0,
            source: "macos.coreaudio".to_owned(),
            event_type: data.event_type().to_owned(),
            app: App {
                name: name.to_owned(),
                bundle_id: None,
                pid: Some(1),
            },
            window: None,
            element: None,
            data,
            redaction: Redaction {
                applied: false,
                rules: Vec::new(),
            },
        };
        NormalizedEvent::new(event, Default::default())
    }

    fn excluding(name: &str) -> PrivacyFilter {
        PrivacyFilter::new(FilterConfig {
            exclude_apps: vec![name.to_owned()],
            ..FilterConfig::default()
        })
    }

    fn kept(events: &[Option<super::PendingEvent>]) -> Vec<String> {
        events
            .iter()
            .flatten()
            .map(|pending| {
                format!(
                    "{} {}",
                    pending.event().event_type,
                    pending.event().app.name
                )
            })
            .collect()
    }

    #[test]
    fn a_stop_is_kept_exactly_when_it_closes_an_admitted_or_stored_start() {
        let restored = App {
            name: "Teams".to_owned(),
            bundle_id: None,
            pid: Some(1),
        };
        let mut uses = PairedUses::new([&restored]);
        let filter = excluding("Excluded");

        let events: Vec<_> = [
            event("Zoom", true),
            event("Zoom", false),
            event("Excluded", true),
            event("Excluded", false),
            event("Teams", false),
            event("Slack", false),
        ]
        .into_iter()
        .map(|event| uses.admit(&filter, event))
        .collect();

        assert_eq!(
            kept(&events),
            [
                "audio_input.start Zoom",
                "audio_input.stop Zoom",
                "audio_input.stop Teams"
            ]
        );
    }

    #[test]
    fn a_start_dropped_by_a_replacement_filter_takes_its_pending_stop_with_it() {
        let mut uses = PairedUses::default();
        let filter = PrivacyFilter::new(FilterConfig::default());
        let admitted: Vec<_> = [
            event("Zoom", true),
            event("Zoom", false),
            event("Slack", true),
        ]
        .into_iter()
        .filter_map(|event| uses.admit(&filter, event))
        .collect();

        let readmitted = uses.readmit(&excluding("Zoom"), admitted);
        let readmitted: Vec<_> = readmitted.into_iter().map(Some).collect();
        assert_eq!(kept(&readmitted), ["audio_input.start Slack"]);

        // Slack's use stays open; a later Zoom stop has no admitted start.
        let filter = excluding("Zoom");
        let later = [
            uses.admit(&filter, event("Slack", false)),
            uses.admit(&filter, event("Zoom", false)),
        ];
        assert_eq!(kept(&later), ["audio_input.stop Slack"]);
    }
}
