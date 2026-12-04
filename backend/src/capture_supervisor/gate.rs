//! Recording readiness gates (process vs active recording).
//!
//! `Health.gap_count` is a lifetime counter (gaps persisted in segments and reconnect events).
//! Phase gating uses `Health.degraded` and open rows in `clob_capture_gaps`, not cumulative `gap_count`.

use chrono::{DateTime, Utc};

use crate::clob_capture::Health;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingPhase {
    Stopped,
    Starting,
    Connecting,
    RecordingActive,
    Degraded,
    Error,
}

pub fn recording_phase(
    health: &Health,
    process_running: bool,
    target_token_count: i64,
    open_gaps: i64,
) -> RecordingPhase {
    let conn = health.connection_status.as_str();
    if !process_running {
        return RecordingPhase::Stopped;
    }
    if matches!(conn, "stopped" | "idle" | "offline") {
        return RecordingPhase::Starting;
    }
    let heartbeat_fresh = health
        .last_heartbeat_at
        .map(|at: DateTime<Utc>| {
            Utc::now().signed_duration_since(at) <= chrono::Duration::seconds(45)
        })
        .unwrap_or(false);
    if matches!(conn, "reconnecting" | "awaiting_snapshot") {
        if heartbeat_fresh && health.subscribed_tokens > 0 && (health.degraded || open_gaps > 0) {
            return RecordingPhase::Degraded;
        }
        if heartbeat_fresh
            && target_token_count > 0
            && i64::from(health.subscribed_tokens) >= target_token_count
            && health.last_event_at.is_some()
        {
            return RecordingPhase::Degraded;
        }
        return RecordingPhase::Connecting;
    }
    if health.degraded || open_gaps > 0 {
        return RecordingPhase::Degraded;
    }
    let live = matches!(conn, "live" | "resubscribed" | "connected");
    if !live || !heartbeat_fresh {
        return RecordingPhase::Connecting;
    }
    if target_token_count > 0 && health.subscribed_tokens <= 0 {
        return RecordingPhase::Connecting;
    }
    if target_token_count == 0 {
        return RecordingPhase::Starting;
    }
    RecordingPhase::RecordingActive
}

/// Admin-facing status strings (API + UI).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminRecordingStatus {
    RecordingActive,
    Reconnecting,
    Recovering,
    StorageUnavailable,
    RecordingInterrupted,
    RecordingDegraded,
    RecordingFailed,
    Stopped,
    Starting,
    Connecting,
}

pub fn admin_recording_status(
    health: &Health,
    phase: &RecordingPhase,
    process_running: bool,
    open_gaps: i64,
    supervisor_last_error: Option<&str>,
) -> AdminRecordingStatus {
    if health.disk_warning {
        return AdminRecordingStatus::StorageUnavailable;
    }
    if matches!(
        health.connection_status.as_str(),
        "reconnecting" | "awaiting_snapshot"
    ) {
        return AdminRecordingStatus::Reconnecting;
    }
    if !process_running && health.connection_status.as_str() == "offline" {
        return AdminRecordingStatus::Recovering;
    }
    if open_gaps > 0 {
        if matches!(
            phase,
            RecordingPhase::RecordingActive | RecordingPhase::Degraded
        ) {
            return AdminRecordingStatus::RecordingInterrupted;
        }
    }
    match phase {
        RecordingPhase::RecordingActive => AdminRecordingStatus::RecordingActive,
        RecordingPhase::Degraded => AdminRecordingStatus::RecordingDegraded,
        RecordingPhase::Error => AdminRecordingStatus::RecordingFailed,
        RecordingPhase::Stopped => AdminRecordingStatus::Stopped,
        RecordingPhase::Starting => AdminRecordingStatus::Starting,
        RecordingPhase::Connecting => {
            if supervisor_last_error.is_some() {
                AdminRecordingStatus::Recovering
            } else {
                AdminRecordingStatus::Connecting
            }
        }
    }
}

pub fn admin_recording_status_label(status: &AdminRecordingStatus) -> &'static str {
    match status {
        AdminRecordingStatus::RecordingActive => "recording_active",
        AdminRecordingStatus::Reconnecting => "reconnecting",
        AdminRecordingStatus::Recovering => "recovering",
        AdminRecordingStatus::StorageUnavailable => "storage_unavailable",
        AdminRecordingStatus::RecordingInterrupted => "recording_interrupted",
        AdminRecordingStatus::RecordingDegraded => "recording_degraded",
        AdminRecordingStatus::RecordingFailed => "recording_failed",
        AdminRecordingStatus::Stopped => "stopped",
        AdminRecordingStatus::Starting => "starting",
        AdminRecordingStatus::Connecting => "connecting",
    }
}

pub fn process_running(health: &Health) -> bool {
    health
        .last_heartbeat_at
        .map(|at| Utc::now().signed_duration_since(at) <= chrono::Duration::seconds(45))
        .unwrap_or(false)
        && !matches!(
            health.connection_status.as_str(),
            "stopped" | "idle" | "offline"
        )
}
