//! Capture V2 → `clob_capture_health` mirror.
//!
//! `<capture dir>/v2/status.json` is the authoritative recorder state. The database health
//! row is only a copy of it for the API and the supervisor gate, refreshed by
//! `pom-clob-capture` every few seconds. Before this mirror the binary wrote the row once
//! per session, so a recorder that worked for hours showed a stale heartbeat (Stopped) and
//! the V1-era counters (`last_event_at`, `events_today`, `parquet_bytes`) that no V2 code
//! updated.

use capture_v2::status::{Phase, RecorderStatus};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;

use super::store::Health;

/// The connection status the gate (`capture_supervisor::recording_phase`) reads for a
/// recorder phase.
pub fn v2_connection_status(phase: Phase) -> &'static str {
    match phase {
        Phase::Starting => "starting",
        Phase::Running => "live",
        Phase::Reconnecting => "reconnecting",
        Phase::Stopping => "stopping",
        Phase::Stopped => "stopped",
        Phase::Failed => "error",
        Phase::DiskFull | Phase::IngestError => "degraded",
    }
}

fn at(ms: Option<i64>) -> Option<DateTime<Utc>> {
    ms.and_then(|ms| Utc.timestamp_millis_opt(ms).single())
}

fn clamp_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The health row for one recorder status. Every V2-owned field is overwritten, so a value
/// left by an older recorder (V1 counters, a previous session) never survives a mirror.
/// `subscribed_markets`, `gap_count` and `token_sync` are not known to the recorder and are
/// kept from `previous`.
pub fn health_from_v2_status(
    status: &RecorderStatus,
    session_tokens: usize,
    previous: Option<&Health>,
    now: DateTime<Utc>,
) -> Health {
    let today = now.format("%Y-%m-%d").to_string();
    let events_today = if status.events_day == today {
        clamp_i64(status.events_today)
    } else {
        0
    };
    let subscriptions = if status.subscriptions > 0 {
        status.subscriptions
    } else {
        session_tokens
    };
    let detail = if status.detail.is_empty() {
        format!("capture v2 {}", status.phase.label())
    } else {
        format!("capture v2 {}: {}", status.phase.label(), status.detail)
    };
    Health {
        connection_status: v2_connection_status(status.phase).to_string(),
        // The recorder's own heartbeat, not the time of this copy: a hung recorder must
        // look stale in the database as well.
        last_heartbeat_at: at(status.updated_ms),
        last_event_at: at(status.last_message_ms),
        subscribed_markets: previous.map(|row| row.subscribed_markets).unwrap_or(0),
        subscribed_tokens: i32::try_from(subscriptions).unwrap_or(i32::MAX),
        events_today,
        parquet_bytes: clamp_i64(status.storage_bytes),
        gap_count: previous.map(|row| row.gap_count).unwrap_or(0),
        degraded: matches!(
            status.phase,
            Phase::Reconnecting | Phase::DiskFull | Phase::IngestError | Phase::Failed
        ),
        disk_warning: status.phase == Phase::DiskFull,
        token_sync: previous
            .map(|row| row.token_sync.clone())
            .unwrap_or_else(|| json!([])),
        detail: Some(detail),
    }
}

/// The row written when a session starts, before the recorder has written its own status.
/// It clears the counters a previous recorder left behind.
pub fn session_start_health(
    session_tokens: usize,
    previous: Option<&Health>,
    now: DateTime<Utc>,
) -> Health {
    Health {
        connection_status: "starting".into(),
        last_heartbeat_at: Some(now),
        last_event_at: None,
        subscribed_markets: previous.map(|row| row.subscribed_markets).unwrap_or(0),
        subscribed_tokens: i32::try_from(session_tokens).unwrap_or(i32::MAX),
        events_today: 0,
        parquet_bytes: 0,
        gap_count: previous.map(|row| row.gap_count).unwrap_or(0),
        degraded: false,
        disk_warning: false,
        token_sync: previous
            .map(|row| row.token_sync.clone())
            .unwrap_or_else(|| json!([])),
        detail: Some("capture v2 starting".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_supervisor::{process_running, recording_phase, recording_state_label};

    fn status(phase: Phase, now: DateTime<Utc>) -> RecorderStatus {
        let ms = now.timestamp_millis();
        let mut status = RecorderStatus::new(7, ms - 60_000, 4, 32);
        status.phase = phase;
        status.updated_ms = Some(ms - 1_000);
        status.last_message_ms = Some(ms - 2_000);
        status.events_today = 1_234;
        status.events_day = now.format("%Y-%m-%d").to_string();
        status.storage_bytes = 9_999;
        status
    }

    fn v1_leftover(now: DateTime<Utc>) -> Health {
        Health {
            connection_status: "connected".into(),
            last_heartbeat_at: Some(now - chrono::Duration::hours(20)),
            last_event_at: Some(now - chrono::Duration::days(6)),
            subscribed_markets: 18,
            subscribed_tokens: 36,
            events_today: 5_800_000,
            parquet_bytes: 123_456_789,
            gap_count: 3,
            degraded: false,
            disk_warning: false,
            token_sync: json!([{"token": "a"}]),
            detail: Some("capture v2".into()),
        }
    }

    fn state(row: &Health) -> &'static str {
        let running = process_running(row);
        recording_state_label(&recording_phase(row, running, 4, 0))
    }

    #[test]
    fn a_running_recorder_replaces_every_v1_leftover() {
        let now = Utc::now();
        let old = v1_leftover(now);
        let row = health_from_v2_status(&status(Phase::Running, now), 4, Some(&old), now);
        assert_eq!(row.connection_status, "live");
        assert_eq!(row.events_today, 1_234);
        assert_eq!(row.parquet_bytes, 9_999);
        assert_eq!(row.subscribed_tokens, 4);
        assert!(row.last_event_at.unwrap() > now - chrono::Duration::seconds(5));
        assert!(row.last_heartbeat_at.unwrap() > now - chrono::Duration::seconds(5));
        assert_eq!(row.subscribed_markets, 18);
        assert_eq!(row.gap_count, 3);
        assert_eq!(state(&row), "running");
    }

    #[test]
    fn each_recorder_phase_reaches_the_six_operator_states() {
        let now = Utc::now();
        let cases = [
            (Phase::Starting, "starting"),
            (Phase::Running, "running"),
            (Phase::Reconnecting, "degraded"),
            (Phase::Stopping, "stopping"),
            (Phase::Stopped, "stopped"),
            (Phase::Failed, "error"),
            (Phase::DiskFull, "degraded"),
            (Phase::IngestError, "degraded"),
        ];
        for (phase, expected) in cases {
            let row = health_from_v2_status(&status(phase, now), 4, None, now);
            assert_eq!(state(&row), expected, "{phase:?}");
        }
        let disk = health_from_v2_status(&status(Phase::DiskFull, now), 4, None, now);
        assert!(disk.disk_warning);
    }

    #[test]
    fn a_hung_recorder_keeps_its_stale_heartbeat() {
        let now = Utc::now();
        let mut hung = status(Phase::Running, now);
        hung.updated_ms = Some(now.timestamp_millis() - 600_000);
        let row = health_from_v2_status(&hung, 4, None, now);
        assert!(!process_running(&row));
        assert_ne!(state(&row), "running");
    }

    #[test]
    fn a_running_recorder_without_frames_is_degraded() {
        let now = Utc::now();
        let mut quiet = status(Phase::Running, now);
        quiet.last_message_ms = Some(now.timestamp_millis() - 600_000);
        let row = health_from_v2_status(&quiet, 4, None, now);
        assert_eq!(state(&row), "degraded");
    }

    #[test]
    fn yesterdays_counter_is_not_today() {
        let now = Utc::now();
        let mut old_day = status(Phase::Running, now);
        old_day.events_day = "2000-01-01".into();
        let row = health_from_v2_status(&old_day, 4, None, now);
        assert_eq!(row.events_today, 0);
    }

    #[test]
    fn session_start_clears_counters() {
        let now = Utc::now();
        let row = session_start_health(4, Some(&v1_leftover(now)), now);
        assert_eq!(row.last_event_at, None);
        assert_eq!(row.events_today, 0);
        assert_eq!(row.parquet_bytes, 0);
        assert_eq!(state(&row), "starting");
    }
}
