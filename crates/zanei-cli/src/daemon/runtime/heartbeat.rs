//! Daemon heartbeat construction and publication.

use std::collections::BTreeMap;

use time::OffsetDateTime;
use zanei_core::{
    DaemonCapabilities,
    normalize::format_timestamp,
    store::{DaemonState, StoreStatus},
};

use zanei_macos::permission::capture_screen_state;

use super::{ActiveDaemon, DaemonError, StoreOwner, merge_collector_failures, probe_permissions};

impl ActiveDaemon<'_> {
    pub(super) fn publish_heartbeat(&mut self) -> Result<(), DaemonError> {
        let capabilities = self.refresh_capabilities();
        self.publish_heartbeat_with_capabilities(capabilities)
    }

    pub(super) fn refresh_capabilities(&mut self) -> Option<DaemonCapabilities> {
        if self.permission_request_worker.is_some() {
            return None;
        }
        match probe_permissions(&self.collectors.required_capabilities()) {
            Ok(capabilities) => {
                self.degraded.remove("permissions");
                // Only the recorder reports Screen Recording: a CLI probe would see the
                // terminal's permission, not Zanei's.
                self.last_capabilities = Some(if self.collectors.captures_content_snapshot() {
                    capabilities.with_capture_screen(capture_screen_state())
                } else {
                    capabilities
                });
            }
            Err(error) => {
                self.degraded
                    .insert("permissions".to_owned(), error.to_string());
            }
        }
        self.last_capabilities.clone()
    }

    pub(super) fn publish_heartbeat_with_capabilities(
        &mut self,
        capabilities: Option<DaemonCapabilities>,
    ) -> Result<(), DaemonError> {
        match self.reader.status() {
            Ok(status) => {
                self.last_status = status;
                self.degraded.remove("store_read");
            }
            Err(error) => {
                self.degraded
                    .insert("store_read".to_owned(), error.to_string());
            }
        }
        let collector_health = self.collectors.health();
        let mut degraded = self.degraded.clone();
        degraded.extend(self.pipeline.degraded()?);
        degraded.extend(collector_health.degraded);
        if let Some(problem) = self.meeting.problem() {
            degraded.insert("meeting".to_owned(), problem.to_owned());
        }
        self.pipeline.heartbeat(DaemonState {
            pid: Some(i64::from(self.owner.pid)),
            started_at: Some(self.owner.started_at.clone()),
            instance_id: Some(self.owner.instance_id.clone()),
            mode: Some(self.owner.mode),
            heartbeat_at: Some(format_timestamp(OffsetDateTime::now_utc())),
            retention_hours: Some(self.active_retention_hours),
            events_captured: self.last_status.events_captured,
            events_dropped: self
                .base_dropped
                .saturating_add(collector_health.dropped)
                .saturating_add(self.pipeline.dropped())
                .saturating_add(self.meeting.dropped()),
            last_event_ts: self.last_status.last_event_ts.clone(),
            degraded,
            collector_failures: merge_collector_failures(
                self.base_collector_failures,
                &collector_health.collector_failures,
            ),
            capabilities: capabilities
                .map(|capabilities| capabilities.with_meeting(self.meeting.report())),
        })
    }
}

pub(super) fn initial_heartbeat(
    owner: &StoreOwner,
    retention_hours: u64,
    status: &StoreStatus,
) -> DaemonState {
    DaemonState {
        pid: Some(i64::from(owner.pid)),
        started_at: Some(owner.started_at.clone()),
        instance_id: Some(owner.instance_id.clone()),
        mode: Some(owner.mode),
        heartbeat_at: Some(format_timestamp(OffsetDateTime::now_utc())),
        retention_hours: Some(retention_hours),
        events_captured: status.events_captured,
        events_dropped: status.events_dropped,
        last_event_ts: status.last_event_ts.clone(),
        degraded: BTreeMap::new(),
        collector_failures: status.collector_failures.clone(),
        capabilities: None,
    }
}
