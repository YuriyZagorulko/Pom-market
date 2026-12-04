use pommarket::capture_supervisor::hdd::check_host_hdd;
use pommarket::capture_supervisor::{
    admin_recording_status, admin_recording_status_label, recording_phase, AdminRecordingStatus,
    RecordingPhase,
};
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
fn process_running_false_when_heartbeat_stale_even_if_ws_connected() {
    let health = Health {
        connection_status: "live".into(),
        last_heartbeat_at: Some(chrono::Utc::now() - chrono::Duration::seconds(120)),
        last_event_at: Some(chrono::Utc::now()),
        subscribed_markets: 18,
        subscribed_tokens: 36,
        events_today: 1000,
        parquet_bytes: 1_000_000,
        gap_count: 0,
        degraded: false,
        disk_warning: false,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    assert!(!pommarket::capture_supervisor::process_running(&health));
    assert_eq!(
        recording_phase(&health, false, 36, 0),
        RecordingPhase::Stopped
    );
}

#[test]
fn reconnecting_with_fresh_heartbeat_is_not_recording_active() {
    let health = Health {
        connection_status: "reconnecting".into(),
        last_heartbeat_at: Some(chrono::Utc::now()),
        last_event_at: Some(chrono::Utc::now()),
        subscribed_markets: 18,
        subscribed_tokens: 36,
        events_today: 0,
        parquet_bytes: 0,
        gap_count: 0,
        degraded: true,
        disk_warning: false,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    assert!(pommarket::capture_supervisor::process_running(&health));
    assert_eq!(
        recording_phase(&health, true, 36, 0),
        RecordingPhase::Degraded
    );
}

#[test]
fn stopped_process_with_stale_live_heartbeat_shows_stopped_phase() {
    let health = Health {
        connection_status: "live".into(),
        last_heartbeat_at: Some(chrono::Utc::now() - chrono::Duration::seconds(300)),
        last_event_at: Some(chrono::Utc::now() - chrono::Duration::seconds(300)),
        subscribed_markets: 18,
        subscribed_tokens: 36,
        events_today: 0,
        parquet_bytes: 100,
        gap_count: 0,
        degraded: false,
        disk_warning: false,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    assert!(!pommarket::capture_supervisor::process_running(&health));
    assert_eq!(
        recording_phase(&health, false, 36, 0),
        RecordingPhase::Stopped
    );
}

#[test]
fn admin_status_marks_reconnecting() {
    let health = pommarket::clob_capture::Health {
        connection_status: "reconnecting".into(),
        last_heartbeat_at: Some(chrono::Utc::now()),
        last_event_at: None,
        subscribed_markets: 1,
        subscribed_tokens: 2,
        events_today: 0,
        parquet_bytes: 0,
        gap_count: 1,
        degraded: true,
        disk_warning: false,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    let phase = recording_phase(&health, true, 2, 1);
    let admin = admin_recording_status(&health, &phase, true, 1, None);
    assert_eq!(admin_recording_status_label(&admin), "reconnecting");
}

#[test]
fn admin_status_storage_unavailable_on_disk_warning() {
    let health = pommarket::clob_capture::Health {
        connection_status: "live".into(),
        last_heartbeat_at: Some(chrono::Utc::now()),
        last_event_at: Some(chrono::Utc::now()),
        subscribed_markets: 1,
        subscribed_tokens: 2,
        events_today: 1,
        parquet_bytes: 1,
        gap_count: 0,
        degraded: false,
        disk_warning: true,
        token_sync: serde_json::json!([]),
        detail: None,
    };
    let phase = RecordingPhase::RecordingActive;
    let admin = admin_recording_status(&health, &phase, true, 0, None);
    assert_eq!(admin, AdminRecordingStatus::StorageUnavailable);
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
