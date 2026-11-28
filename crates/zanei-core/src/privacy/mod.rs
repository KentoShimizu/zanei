//! Capture-time filtering and free-text redaction.

mod capture_policy;
mod matcher;
mod paired;
mod redactor;

use crate::config::FilterConfig;
use crate::normalize::{NormalizedEvent, PolicySelectors, enforce_size_limits};
use crate::schema::{App, Element, Event, EventData};

pub use capture_policy::{CaptureDeniedReason, CapturePolicyDecision, evaluate_capture_policy};
pub use matcher::{BUILT_IN_EXCLUDED_APP_NAMES, BUILT_IN_EXCLUDED_BUNDLE_IDS};
pub use paired::{PairedUses, UseKey};

use matcher::{app_is_allowed, domain_matches, extract_url_host, host_is_allowed};
use redactor::redact_event;

/// Bundle identity of the supported Chrome browser.
pub const CHROME_BUNDLE_ID: &str = "com.google.Chrome";

/// Selects one of the three independently configured privacy scopes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrivacyScope {
    AllEvents,
    TextContent,
    ContentSnapshot,
}

#[derive(Clone, Debug)]
pub struct PrivacyFilter {
    config: FilterConfig,
}

/// An ephemeral persistence candidate. Selectors are never serialized into stored events.
#[derive(Clone, Debug)]
pub struct PendingEvent {
    event: Event,
    selectors: PolicySelectors,
}

impl PendingEvent {
    #[must_use]
    pub fn event(&self) -> &Event {
        &self.event
    }

    #[must_use]
    pub fn into_event(self) -> Event {
        self.event
    }

    /// Serialized event bytes plus retained selector strings, including shared URLs.
    pub fn retained_bytes(&self) -> Result<usize, serde_json::Error> {
        Ok(serde_json::to_vec(&self.event)?.len() + self.selectors.retained_bytes())
    }
}

impl PrivacyFilter {
    pub fn new(config: FilterConfig) -> Self {
        Self { config }
    }

    /// Applies the capture-time privacy boundary to an immediately consumed event.
    pub fn process(&self, normalized: NormalizedEvent) -> Option<Event> {
        self.process_pending(normalized)
            .map(PendingEvent::into_event)
    }

    /// Retains only filtered content and the original selectors needed for policy reload.
    pub fn process_pending(&self, normalized: NormalizedEvent) -> Option<PendingEvent> {
        self.reprocess(PendingEvent {
            event: normalized.event,
            selectors: normalized.selectors,
        })
    }

    /// Tightens a pending event without restoring its original body or redacted metadata.
    pub fn reprocess(&self, pending: PendingEvent) -> Option<PendingEvent> {
        let PendingEvent {
            mut event,
            selectors,
        } = pending;
        let app = &selectors.app;
        if !app_is_allowed_for(PrivacyScope::AllEvents, app, &self.config) {
            return None;
        }
        if let Some(policy) = &self.config.capture_policy
            && evaluate_capture_policy(
                policy,
                app,
                selectors.title.as_deref(),
                selectors.url.as_deref(),
            ) != CapturePolicyDecision::Allow
        {
            return None;
        }
        let host = selectors.url.as_deref().and_then(extract_url_host);
        // The optional evaluator owns URL-unavailable behavior, matching native capture.
        // Known hosts still obey every explicit legacy site rule. Standalone stays fail-closed.
        let unavailable_allowed = self.config.capture_policy.is_some() && host.is_none();
        let site_allowed = |scope| {
            unavailable_allowed
                || website_scope_is_allowed(scope, app, host.as_deref(), &self.config)
        };
        let global_host_allowed = site_allowed(PrivacyScope::AllEvents);
        if event.event_type.starts_with("browser.")
            && (!global_host_allowed || host.is_none() && !unavailable_allowed)
        {
            return None;
        }
        // An app's use of audio input on a page the site rules exclude is not recorded;
        // its stop goes with it (see `PairedUses`).
        if matches!(event.data, EventData::AudioInputStart(_))
            && host.is_some()
            && !global_host_allowed
        {
            return None;
        }
        if !global_host_allowed
            || !app_is_allowed_for(PrivacyScope::TextContent, app, &self.config)
            || !site_allowed(PrivacyScope::TextContent)
        {
            suppress_text_content(&mut event.data, &mut event.element);
        }
        if event.event_type.starts_with("content.")
            && (!app_is_allowed_for(PrivacyScope::ContentSnapshot, app, &self.config)
                || !site_allowed(PrivacyScope::ContentSnapshot))
        {
            return None;
        }
        event = redact_event(event, &self.config.redactors);
        enforce_size_limits(&mut event);
        Some(PendingEvent { event, selectors })
    }

    /// Redacts an event admitted without the filter's rules, such as a paired stop.
    fn redact(&self, mut pending: PendingEvent) -> PendingEvent {
        pending.event = redact_event(pending.event, &self.config.redactors);
        enforce_size_limits(&mut pending.event);
        pending
    }

    /// Rechecks whether a snapshot may cross the capture-time privacy boundary.
    #[must_use]
    pub fn content_snapshot_is_allowed(&self, app: &App, website_host: Option<&str>) -> bool {
        self.content_snapshot_app_is_allowed(app)
            && website_scope_is_allowed(
                PrivacyScope::ContentSnapshot,
                app,
                website_host,
                &self.config,
            )
    }

    /// Reports whether global and text-content app rules can include `app`.
    #[must_use]
    pub fn text_content_app_is_allowed(&self, app: &App) -> bool {
        app_is_allowed_for(PrivacyScope::TextContent, app, &self.config)
    }

    /// Reports whether global and snapshot-specific app rules can include `app`.
    #[must_use]
    pub fn content_snapshot_app_is_allowed(&self, app: &App) -> bool {
        app_is_allowed_for(PrivacyScope::ContentSnapshot, app, &self.config)
    }
}

/// Applies the shared app matcher for the selected privacy scope.
#[must_use]
pub fn app_is_allowed_for(scope: PrivacyScope, app: &App, config: &FilterConfig) -> bool {
    app_is_allowed(app, &config.include_only_apps, &config.exclude_apps)
        && match scope {
            PrivacyScope::AllEvents => true,
            PrivacyScope::TextContent => app_is_allowed(
                app,
                &config.text_content.include_only_apps,
                &config.text_content.exclude_apps,
            ),
            PrivacyScope::ContentSnapshot => app_is_allowed(
                app,
                &config.content_snapshot.include_only_apps,
                &config.content_snapshot.exclude_apps,
            ),
        }
}

/// Applies the shared host matcher for the selected privacy scope.
///
/// `host` must already have been parsed by [`website_host`]. Missing hosts are denied.
#[must_use]
pub fn host_is_allowed_for(scope: PrivacyScope, host: Option<&str>, config: &FilterConfig) -> bool {
    host.is_some_and(|host| {
        host_is_allowed(
            host,
            &config.include_only_websites,
            &config.exclude_websites,
        ) && match scope {
            PrivacyScope::AllEvents => true,
            PrivacyScope::TextContent => host_is_allowed(
                host,
                &config.text_content.include_only_websites,
                &config.text_content.exclude_websites,
            ),
            PrivacyScope::ContentSnapshot => host_is_allowed(
                host,
                &config.content_snapshot.include_only_websites,
                &config.content_snapshot.exclude_websites,
            ),
        }
    })
}

/// Removes optional text bodies while preserving the event and its factual metadata.
pub fn suppress_text_content(data: &mut EventData, element: &mut Option<Element>) {
    if let Some(element) = element {
        element.value = None;
    }
    match data {
        EventData::InputKey(value) => value.text = None,
        EventData::UiValue(value) => value.text = None,
        EventData::ClipboardCopy(value) => {
            value.text = None;
            value.size_bytes = None;
        }
        EventData::ClipboardPaste(value) => {
            value.text = None;
            value.size_bytes = None;
        }
        EventData::TranscriptSegment(value) => value.text = None,
        EventData::ContentSnapshot(_) => {}
        EventData::AppActivate(_)
        | EventData::AppLaunch(_)
        | EventData::AppTerminate(_)
        | EventData::WindowFocus(_)
        | EventData::WindowTitle(_)
        | EventData::UiFocus(_)
        | EventData::UiClick(_)
        | EventData::InputScroll(_)
        | EventData::BrowserNavigate(_)
        | EventData::AudioInputStart(_)
        | EventData::AudioInputStop(_)
        | EventData::TranscriptStart(_)
        | EventData::TranscriptStop(_) => {}
    }
}

/// Applies the configured website rules to an absolute hierarchical URL.
///
/// Invalid or hostless URLs are denied so callers cannot bypass website policy
/// when the URL cannot be classified.
#[must_use]
pub fn website_is_allowed(url: &str, config: &FilterConfig) -> bool {
    let host = extract_url_host(url);
    host_is_allowed_for(PrivacyScope::AllEvents, host.as_deref(), config)
}

/// Whether `host` is one of `domains` or a subdomain of one, as website rules match hosts.
#[must_use]
pub fn host_in_domains(host: &str, domains: &[String]) -> bool {
    domains.iter().any(|domain| domain_matches(host, domain))
}

/// Extracts a normalized host for capture-only website policy context.
#[must_use]
pub fn website_host(url: &str) -> Option<String> {
    extract_url_host(url)
}

fn website_scope_is_allowed(
    scope: PrivacyScope,
    app: &App,
    host: Option<&str>,
    config: &FilterConfig,
) -> bool {
    if !matches!(
        app.bundle_id.as_deref(),
        Some(CHROME_BUNDLE_ID | "com.apple.Safari")
    ) {
        return true;
    }
    host_is_allowed_for(scope, host, config)
}

#[cfg(test)]
mod tests {
    use crate::config::{FilterConfig, RedactorKind};
    use crate::normalize::{URL_TITLE_FIELD_MAX_BYTES, enforce_size_limits};
    use crate::schema::{
        App, BrowserMode, BrowserNavigateData, Event, EventData, Redaction, Window,
    };

    use super::*;

    #[test]
    fn filters_apps_using_bundle_id_before_display_name() {
        let config = FilterConfig {
            include_only_apps: vec!["Safari".to_owned()],
            ..FilterConfig::default()
        };

        assert!(
            PrivacyFilter::new(config)
                .process(normalized(browser_event("https://example.com")))
                .is_none()
        );
    }

    #[test]
    fn built_in_exclusion_cannot_be_overridden_by_include_only() {
        let mut event = browser_event("https://example.com");
        event.app.name = "Different Name".to_owned();
        event.app.bundle_id = Some("com.1password.1password".to_owned());
        let config = FilterConfig {
            include_only_apps: vec!["com.1password.1password".to_owned()],
            exclude_apps: Vec::new(),
            ..FilterConfig::default()
        };

        assert!(
            PrivacyFilter::new(config)
                .process(normalized(event))
                .is_none()
        );
    }

    #[test]
    fn browser_filter_uses_dot_boundary_suffix_matching() {
        let filter = PrivacyFilter::new(FilterConfig {
            exclude_websites: vec!["example.com".to_owned()],
            ..FilterConfig::default()
        });

        for bundle_id in [CHROME_BUNDLE_ID, "com.apple.Safari"] {
            for (url, allowed) in [
                ("https://api.example.com/path", false),
                ("https://evil-example.com", true),
            ] {
                let mut event = browser_event(url);
                event.app.bundle_id = Some(bundle_id.to_owned());
                assert_eq!(filter.process(normalized(event)).is_some(), allowed);
            }
        }
    }

    #[test]
    fn browser_event_with_malformed_or_hostless_url_is_dropped() {
        let filter = PrivacyFilter::new(FilterConfig::default());
        assert!(
            filter
                .process(normalized(browser_event("not a url")))
                .is_none()
        );
        assert!(
            filter
                .process(normalized(browser_event("file:///private/path")))
                .is_none()
        );
    }

    #[test]
    fn browser_event_without_a_url_after_size_limiting_is_dropped() {
        let mut event = browser_event(&format!(
            "https://example.com/{}",
            "x".repeat(URL_TITLE_FIELD_MAX_BYTES)
        ));
        enforce_size_limits(&mut event);

        assert!(event.is_truncated());
        assert!(
            PrivacyFilter::new(FilterConfig::default())
                .process(normalized(event))
                .is_none()
        );
    }

    #[test]
    fn redaction_runs_only_after_the_event_passes_filters() {
        let filter = PrivacyFilter::new(FilterConfig {
            redactors: vec![RedactorKind::Email],
            ..FilterConfig::default()
        });
        let redacted = filter
            .process(normalized(browser_event(
                "https://example.com/alice@example.com",
            )))
            .expect("event should pass");

        let EventData::BrowserNavigate(data) = redacted.data else {
            panic!("expected browser data");
        };
        assert_eq!(data.url, "https://example.com/[REDACTED:email]");
        assert_eq!(redacted.redaction.rules, ["email"]);
        assert!(redacted.redaction.applied);
    }

    #[test]
    fn app_filter_uses_raw_name_before_redacting_app_name() {
        let raw_app_name = "Mail alice@example.com";
        let filter = PrivacyFilter::new(FilterConfig {
            include_only_apps: vec![raw_app_name.to_owned()],
            redactors: vec![RedactorKind::Email],
            ..FilterConfig::default()
        });
        let mut event = browser_event("https://example.com");
        event.app.name = raw_app_name.to_owned();
        event.app.bundle_id = None;

        let redacted = filter
            .process(normalized(event))
            .expect("raw app name should pass before redaction");

        assert_eq!(redacted.app.name, "Mail [REDACTED:email]");
        assert!(redacted.redaction.applied);
        assert_eq!(redacted.redaction.rules, ["email"]);
    }

    #[test]
    fn redaction_expansion_is_limited_before_the_event_leaves_privacy() {
        let filter = PrivacyFilter::new(FilterConfig {
            redactors: vec![RedactorKind::Email],
            ..FilterConfig::default()
        });
        let mut event = browser_event("https://example.com");
        event.window.as_mut().expect("window").title = Some("a@b.co ".repeat(500));

        let processed = filter
            .process(normalized(event))
            .expect("event should pass");

        assert_eq!(
            processed
                .window
                .as_ref()
                .and_then(|window| window.title.as_ref()),
            None
        );
        assert!(processed.is_truncated());
        assert_eq!(processed.redaction.rules, ["size_limit", "email"]);
    }

    fn browser_event(url: &str) -> Event {
        Event {
            version: 1,
            id: "evt_01J00000000000000000000000".to_owned(),
            ts: "2026-08-16T00:00:00.000Z".to_owned(),
            mono_ns: 1,
            source: "macos.applescript".to_owned(),
            event_type: "browser.navigate".to_owned(),
            app: App {
                name: "Google Chrome".to_owned(),
                bundle_id: Some("com.google.Chrome".to_owned()),
                pid: Some(1),
            },
            window: Some(Window {
                title: Some("Window".to_owned()),
                id: Some(2),
            }),
            element: None,
            data: EventData::BrowserNavigate(BrowserNavigateData {
                url: url.to_owned().into(),
                tab_title: Some("Tab".to_owned()),
                mode: BrowserMode::Normal,
                transition: None,
            }),
            redaction: Redaction {
                applied: false,
                rules: Vec::new(),
            },
        }
    }

    fn normalized(event: Event) -> NormalizedEvent {
        NormalizedEvent::new(event, crate::schema::CaptureContext::default())
    }
}
