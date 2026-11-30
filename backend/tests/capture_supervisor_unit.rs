use pommarket::capture_supervisor::{recording_phase, RecordingPhase};
use pommarket::capture_supervisor::hdd::check_host_hdd;
use pommarket::clob_capture::Health;
use std::path::PathBuf;

#[test]
fn recording_phase_requires_subscription_when_targets_exist() {
    let health = Health {
        connection_status: "live".into(),
        last_heartbeat_at: Some(chrono::Utc::now()),
        last_event_at: None,
        subscribed_markets: 1,
        subscribed_tokens: 0,
        events_today: 0,
        parquet_bytes: 0,
        gap_count: 0,
        degraded: false,
        disk_warning: false,
        token_sync: serde_json::json!({}),
        detail: None,
    };
    assert_eq!(
        recording_phase(&health, true, 2, 0),
        RecordingPhase::Connecting
    );
}

#[test]
fn recording_phase_ignores_lifetime_gap_count_when_not_degraded() {
    let health = Health {
        connection_status: "live".into(),
        last_heartbeat_at: Some(chrono::Utc::now()),
        last_event_at: Some(chrono::Utc::now()),
        subscribed_markets: 18,
        subscribed_tokens: 36,
        events_today: 1000,
        parquet_bytes: 1_000_000,
        gap_count: 68_779,
        degraded: false,
        disk_warning: false,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    assert_eq!(
        recording_phase(&health, true, 36, 0),
        RecordingPhase::RecordingActive
    );
}

#[test]
fn recording_phase_degraded_when_open_gaps() {
    let health = Health {
        connection_status: "live".into(),
        last_heartbeat_at: Some(chrono::Utc::now()),
        last_event_at: Some(chrono::Utc::now()),
        subscribed_markets: 1,
        subscribed_tokens: 2,
        events_today: 0,
        parquet_bytes: 0,
        gap_count: 0,
        degraded: false,
        disk_warning: false,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    assert_eq!(
        recording_phase(&health, true, 2, 1),
        RecordingPhase::Degraded
    );
}

#[test]
fn hdd_missing_mount_fails_closed() {
    let status = check_host_hdd(
        "00000000-0000-0000-0000-DEADBEEF0001",
        &PathBuf::from("/mnt/definitely-not-pom-capture-hdd"),
        &PathBuf::from("/mnt/definitely-not-pom-capture-hdd/data"),
        None,
        None,
    );
    assert!(!status.ok);
    assert_eq!(status.stage.as_deref(), Some("hdd_preflight"));
}