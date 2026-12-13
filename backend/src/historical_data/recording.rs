//! One-click recording start/stop (DB desired state + supervisor HTTP).

use chrono::Utc;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::capture_supervisor::{process_running, recording_phase, RecordingPhase};
use crate::clob_capture::{
    desired_tokens, finish_supervisor_operation, health, open_gap_count, request_recording_start,
    request_recording_stop, supervisor_state,
};
use crate::db::{begin_as, Tx};
use crate::historical_data::insert_audit;
use crate::historical_data::supervisor_client::{supervisor_detail, CaptureSupervisorClient};
use crate::historical_data::{insert_recording_event, RecordingEventWrite};

fn start_wait_secs() -> u64 {
    std::env::var("CAPTURE_RECORDING_START_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(90)
}

fn resume_wait_secs() -> u64 {
    std::env::var("CAPTURE_RECORDING_RESUME_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8)
}

fn stop_wait_secs() -> u64 {
    std::env::var("CAPTURE_RECORDING_STOP_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
}

pub async fn start_recording(
    pool: &sqlx::PgPool,
    actor: Uuid,
    client: &CaptureSupervisorClient,
) -> Result<Value, RecordingError> {
    let (version, desired_changed) = {
        let mut tx = begin_as(pool, Some(actor), "admin")
            .await
            .map_err(RecordingError::internal)?;
        let (version, _prefs, desired_changed) = request_recording_start(&mut tx)
            .await
            .map_err(RecordingError::from_store)?;
        insert_audit(
            &mut tx,
            Some(actor),
            "recording_start_requested",
            None,
            json!({ "supervisor_version": version, "desired_changed": desired_changed }),
        )
        .await
        .map_err(RecordingError::internal)?;
        let _ = insert_recording_event(
            &mut tx,
            &RecordingEventWrite {
                event_type: "recording_start_requested".into(),
                outcome: "info",
                summary: Some("Recording start requested".into()),
                detail: json!({ "supervisor_version": version, "desired_changed": desired_changed }),
                duration_ms: None,
                condition_id: None,
                token_id: None,
            },
        )
        .await;
        tx.commit().await.map_err(RecordingError::internal)?;
        (version, desired_changed)
    };
    let report = match client.start(version).await {
        Ok(report) => report,
        Err(err) => {
            return finish_supervisor_unreachable(pool, actor, version, "start", &err).await;
        }
    };
    let wait_secs = if desired_changed {
        start_wait_secs()
    } else {
        resume_wait_secs()
    };
    let phase = if desired_changed && trust_supervisor_report(&report) {
        RecordingPhase::Starting
    } else {
        wait_start_phase(pool, version, wait_secs).await?
    };
    let process_up = report.container == "running";
    let (audit_action, err, stage) = match phase {
        RecordingPhase::RecordingActive | RecordingPhase::Degraded => {
            ("recording_started", None, None)
        }
        RecordingPhase::Starting | RecordingPhase::Connecting => {
            if !desired_changed && process_up {
                ("recording_started", None, None)
            } else {
                (
                    "recording_started",
                    Some("process up; awaiting subscriptions"),
                    Some("awaiting_active"),
                )
            }
        }
        RecordingPhase::Stopped | RecordingPhase::Stopping | RecordingPhase::Error => {
            if !desired_changed && process_up {
                (
                    "recording_started",
                    Some("capture container running; process not fully active yet"),
                    Some("awaiting_process"),
                )
            } else {
                (
                    "recording_start_failed",
                    Some("capture process did not become active"),
                    Some("start_timeout"),
                )
            }
        }
    };
    let mut tx = begin_as(pool, Some(actor), "admin")
        .await
        .map_err(RecordingError::internal)?;
    finish_supervisor_operation(&mut tx, err, stage)
        .await
        .map_err(RecordingError::from_store)?;
    insert_audit(
        &mut tx,
        Some(actor),
        audit_action,
        None,
        json!({ "supervisor_version": version, "phase": format!("{phase:?}"), "report": supervisor_detail(&report) }),
    )
    .await
    .map_err(RecordingError::internal)?;
    let body = status_snapshot(&mut tx)
        .await
        .map_err(RecordingError::from_store)?;
    tx.commit().await.map_err(RecordingError::internal)?;
    if audit_action == "recording_start_failed" {
        return Err(RecordingError::bad(
            "capture did not reach an active recording state",
        ));
    }
    Ok(body)
}

pub async fn stop_recording(
    pool: &sqlx::PgPool,
    actor: Uuid,
    client: &CaptureSupervisorClient,
) -> Result<Value, RecordingError> {
    let version = {
        let mut tx = begin_as(pool, Some(actor), "admin")
            .await
            .map_err(RecordingError::internal)?;
        let version = request_recording_stop(&mut tx)
            .await
            .map_err(RecordingError::from_store)?;
        insert_audit(
            &mut tx,
            Some(actor),
            "recording_stop_requested",
            None,
            json!({ "supervisor_version": version }),
        )
        .await
        .map_err(RecordingError::internal)?;
        tx.commit().await.map_err(RecordingError::internal)?;
        version
    };
    if let Err(err) = client.stop(version).await {
        return finish_supervisor_unreachable(pool, actor, version, "stop", &err).await;
    }
    let stopped = wait_stop(pool, version, stop_wait_secs()).await?;
    let (audit_action, err, stage) = if stopped {
        ("recording_stopped", None, None)
    } else {
        (
            "recording_stop_failed",
            Some("capture process still reporting heartbeats"),
            Some("stop_timeout"),
        )
    };
    let mut tx = begin_as(pool, Some(actor), "admin")
        .await
        .map_err(RecordingError::internal)?;
    finish_supervisor_operation(&mut tx, err, stage)
        .await
        .map_err(RecordingError::from_store)?;
    insert_audit(
        &mut tx,
        Some(actor),
        audit_action,
        None,
        json!({ "supervisor_version": version }),
    )
    .await
    .map_err(RecordingError::internal)?;
    let body = status_snapshot(&mut tx)
        .await
        .map_err(RecordingError::from_store)?;
    tx.commit().await.map_err(RecordingError::internal)?;
    Ok(body)
}

async fn status_snapshot(tx: &mut Tx<'_>) -> Result<Value, String> {
    let sup = supervisor_state(tx).await?;
    let live = health(tx).await?;
    let targets = desired_tokens(tx).await?.len() as i64;
    let running = process_running(&live);
    let open_gaps = open_gap_count(tx).await?;
    let phase = recording_phase(&live, running, targets, open_gaps);
    Ok(json!({
        "supervisor_desired": sup.supervisor_desired,
        "supervisor_version": sup.supervisor_version,
        "supervisor_operation": sup.supervisor_operation,
        "supervisor_last_error": sup.supervisor_last_error,
        "supervisor_last_error_stage": sup.supervisor_last_error_stage,
        "supervisor_last_reconcile_at": sup.supervisor_last_reconcile_at,
        "recording_phase": serde_json::to_value(phase).unwrap_or(json!("stopped")),
        "target_token_count": targets,
    }))
}

async fn wait_start_phase(
    pool: &sqlx::PgPool,
    expect_version: i64,
    max_secs: u64,
) -> Result<RecordingPhase, RecordingError> {
    let deadline = Utc::now() + chrono::Duration::seconds(max_secs as i64);
    loop {
        let mut tx = begin_as(pool, None, "admin")
            .await
            .map_err(RecordingError::internal)?;
        let sup = supervisor_state(&mut tx)
            .await
            .map_err(RecordingError::from_store)?;
        if sup.supervisor_version != expect_version || sup.supervisor_desired != "running" {
            tx.commit().await.ok();
            return Err(RecordingError::conflict(
                "recording state changed during start",
            ));
        }
        let live = health(&mut tx).await.map_err(RecordingError::from_store)?;
        let targets = desired_tokens(&mut tx)
            .await
            .map_err(RecordingError::from_store)?
            .len() as i64;
        let running = process_running(&live);
        let open_gaps = open_gap_count(&mut tx)
            .await
            .map_err(RecordingError::from_store)?;
        let phase = recording_phase(&live, running, targets, open_gaps);
        tx.commit().await.map_err(RecordingError::internal)?;
        if running {
            if targets == 0
                || matches!(
                    phase,
                    RecordingPhase::RecordingActive | RecordingPhase::Degraded
                )
            {
                return Ok(phase);
            }
        }
        if Utc::now() >= deadline {
            return Ok(if running {
                phase
            } else {
                RecordingPhase::Error
            });
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

async fn wait_stop(
    pool: &sqlx::PgPool,
    expect_version: i64,
    max_secs: u64,
) -> Result<bool, RecordingError> {
    let deadline = Utc::now() + chrono::Duration::seconds(max_secs as i64);
    loop {
        let mut tx = begin_as(pool, None, "admin")
            .await
            .map_err(RecordingError::internal)?;
        let sup = supervisor_state(&mut tx)
            .await
            .map_err(RecordingError::from_store)?;
        if sup.supervisor_version != expect_version {
            tx.commit().await.ok();
            return Ok(true);
        }
        let live = health(&mut tx).await.map_err(RecordingError::from_store)?;
        tx.commit().await.map_err(RecordingError::internal)?;
        if !process_running(&live) {
            return Ok(true);
        }
        if Utc::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

#[derive(Debug)]
pub struct RecordingError {
    pub status: http::StatusCode,
    pub message: String,
}

fn trust_supervisor_report(
    report: &crate::historical_data::supervisor_client::ReconcileReport,
) -> bool {
    std::env::var("CAPTURE_RECORDING_TRUST_SUPERVISOR")
        .ok()
        .as_deref()
        == Some("true")
        && report.container == "running"
        && report.hdd_ok
}

async fn finish_supervisor_unreachable(
    pool: &sqlx::PgPool,
    actor: Uuid,
    version: i64,
    op: &str,
    err: &str,
) -> Result<Value, RecordingError> {
    let mut tx = begin_as(pool, Some(actor), "admin")
        .await
        .map_err(RecordingError::internal)?;
    let msg = format!("supervisor {op} failed: {err}");
    finish_supervisor_operation(&mut tx, Some(&msg), Some("supervisor_unreachable"))
        .await
        .map_err(RecordingError::from_store)?;
    let action = if op == "start" {
        "recording_start_failed"
    } else {
        "recording_stop_failed"
    };
    insert_audit(
        &mut tx,
        Some(actor),
        action,
        None,
        json!({ "supervisor_version": version, "error": err }),
    )
    .await
    .map_err(RecordingError::internal)?;
    tx.commit().await.map_err(RecordingError::internal)?;
    Err(RecordingError::supervisor_down(err.to_string()))
}

impl RecordingError {
    fn bad(msg: impl Into<String>) -> Self {
        Self {
            status: http::StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }
    fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: http::StatusCode::CONFLICT,
            message: msg.into(),
        }
    }
    fn supervisor_down(err: String) -> Self {
        Self {
            status: http::StatusCode::SERVICE_UNAVAILABLE,
            message: format!("capture supervisor unavailable: {err}"),
        }
    }
    fn internal(err: impl std::fmt::Display) -> Self {
        Self {
            status: http::StatusCode::INTERNAL_SERVER_ERROR,
            message: err.to_string(),
        }
    }
    fn from_store(err: String) -> Self {
        if err == "operation_in_progress" {
            Self::conflict(err)
        } else {
            Self::bad(err)
        }
    }
}
