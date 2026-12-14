//! Align Docker with `supervisor_desired`.

use std::sync::Arc;

use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::Mutex;

use crate::capture_supervisor::config::SupervisorConfig;
use crate::capture_supervisor::db;
use crate::capture_supervisor::docker::{self, ContainerState, DockerConfig};
use crate::capture_supervisor::hdd;

#[derive(Clone, Debug, Serialize)]
pub struct ReconcileReport {
    pub desired: String,
    pub version: i64,
    pub container: String,
    pub hdd_ok: bool,
    pub error: Option<String>,
    pub stage: Option<String>,
}

/// Minimum time between two supervisor restarts of a stuck recorder.
pub const RECORDER_RESTART_BACKOFF_SECS: i64 = 300;

/// Read the recorder's own `status.json` (authoritative), not just the container state.
async fn recorder_assessment(
    cfg: &SupervisorConfig,
    process_alive: bool,
) -> capture_v2::status::Assessment {
    let path = capture_v2::service::v2_dir(&cfg.host_data_dir).join("status.json");
    let now_ms = chrono::Utc::now().timestamp_millis();
    tokio::task::spawn_blocking(move || {
        let status = capture_v2::status::read(&path).ok();
        let mtime_ms = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_millis() as i64);
        capture_v2::status::assess(status.as_ref(), now_ms, Some(process_alive), mtime_ms)
    })
    .await
    .unwrap_or_else(|err| capture_v2::status::Assessment {
        state: capture_v2::status::RecordingState::Error,
        phase: None,
        heartbeat_age_ms: None,
        message_age_ms: None,
        reason: format!("recorder status reader failed: {err}"),
    })
}

pub async fn reconcile_once(
    cfg: &SupervisorConfig,
    pool: &PgPool,
    docker_guard: &Mutex<()>,
) -> ReconcileReport {
    let state = match db::load_state(pool).await {
        Ok(s) => s,
        Err(err) => {
            return ReconcileReport {
                desired: "unknown".into(),
                version: 0,
                container: "unknown".into(),
                hdd_ok: false,
                error: Some(err),
                stage: Some("database".into()),
            };
        }
    };
    let docker_cfg = docker::docker_from(cfg);
    let want_run = state.supervisor_desired == "running";
    let hdd_script = cfg.hdd_script.as_deref();
    let _guard = docker_guard.lock().await;
    let container = match docker::container_state_async(&docker_cfg).await {
        Ok(ContainerState::Running) => "running",
        Ok(ContainerState::Stopped) => "stopped",
        Ok(ContainerState::Absent) => "absent",
        Err(err) => {
            db::note_reconcile_or_warn(pool, Some(&err), Some("docker_inspect")).await;
            return ReconcileReport {
                desired: state.supervisor_desired.clone(),
                version: state.supervisor_version,
                container: "unknown".into(),
                hdd_ok: false,
                error: Some(err),
                stage: Some("docker_inspect".into()),
            };
        }
    };
    if want_run {
        let hdd = hdd::check_host_hdd(
            &cfg.disk_uuid,
            &cfg.host_mount,
            &cfg.host_data_dir,
            cfg.disk_source.as_deref(),
            hdd_script,
        );
        if !hdd.ok {
            let err = hdd
                .error
                .clone()
                .unwrap_or_else(|| "hdd preflight failed".into());
            let stage = hdd.stage.clone().unwrap_or_else(|| "hdd_preflight".into());
            let _ = db::insert_recovery_audit(
                pool,
                "recording_recovery_attempted",
                json!({ "reason": "hdd_preflight", "container": container }),
            )
            .await;
            let _ = db::insert_recovery_audit(
                pool,
                "recording_recovery_failed",
                json!({ "stage": stage, "error": err }),
            )
            .await;
            let _ = db::insert_recording_event_pool(
                pool,
                "storage_unavailable",
                "interrupted",
                Some("HDD preflight failed"),
                json!({ "stage": stage, "error": err }),
            )
            .await;
            db::note_reconcile_or_warn(pool, Some(&err), Some(&stage)).await;
            if container == "running" {
                let _ = docker::compose_stop(&docker_cfg);
            }
            return ReconcileReport {
                desired: state.supervisor_desired,
                version: state.supervisor_version,
                container: container.into(),
                hdd_ok: false,
                error: Some(err),
                stage: Some(stage),
            };
        }
        if container != "running" {
            let fresh = db::load_state(pool).await.unwrap_or(state.clone());
            if fresh.supervisor_desired != "running" {
                db::note_reconcile_or_warn(pool, None, None).await;
                return ReconcileReport {
                    desired: fresh.supervisor_desired,
                    version: fresh.supervisor_version,
                    container: container.into(),
                    hdd_ok: true,
                    error: None,
                    stage: Some("stale_start".into()),
                };
            }
            let _ = db::insert_recovery_audit(
                pool,
                "recording_recovery_attempted",
                json!({ "container_before": container, "version": fresh.supervisor_version }),
            )
            .await;
            // HDD preflight already passed. compose_up uses --no-build --pull never on production files.
            if let Err(err) = docker::compose_up_async(&docker_cfg).await {
                let _ = db::insert_recovery_audit(
                    pool,
                    "recording_recovery_failed",
                    json!({ "stage": "docker_up", "error": err }),
                )
                .await;
                db::note_reconcile_or_warn(pool, Some(&err), Some("docker_up")).await;
                return ReconcileReport {
                    desired: state.supervisor_desired,
                    version: state.supervisor_version,
                    container: container.into(),
                    hdd_ok: true,
                    error: Some(err),
                    stage: Some("docker_up".into()),
                };
            }
            let _ = db::insert_recovery_audit(
                pool,
                "recording_recovery_started",
                json!({ "version": fresh.supervisor_version }),
            )
            .await;
            let _ = db::insert_recording_event_pool(
                pool,
                "recovery_completed",
                "success",
                Some("Capture container restarted after reconcile"),
                json!({ "version": fresh.supervisor_version }),
            )
            .await;
        }
        // The container is up, but a live process is not a recording. `status.json` is the
        // authoritative recorder state (2026-12-14: a recorder could sit failed/stale while
        // the container looked healthy). Restart it, with a backoff between attempts.
        let recorder = recorder_assessment(cfg, true).await;
        if recorder.state == capture_v2::status::RecordingState::Error {
            let backoff = state.supervisor_last_restart_at.and_then(|last| {
                let elapsed = chrono::Utc::now()
                    .signed_duration_since(last)
                    .num_seconds();
                (elapsed < RECORDER_RESTART_BACKOFF_SECS).then_some(elapsed)
            });
            if backoff.is_some() {
                db::note_reconcile_or_warn(pool, Some(&recorder.reason), Some("recorder_backoff"))
                    .await;
                return ReconcileReport {
                    desired: state.supervisor_desired,
                    version: state.supervisor_version,
                    container: "running".into(),
                    hdd_ok: true,
                    error: Some(recorder.reason),
                    stage: Some("recorder_backoff".into()),
                };
            }
            let _ = db::insert_recovery_audit(
                pool,
                "recording_recovery_attempted",
                json!({ "reason": "recorder_error", "detail": &recorder.reason, "container": "running" }),
            )
            .await;
            if let Err(err) = docker::compose_stop_async(&docker_cfg).await {
                let _ = db::insert_recovery_audit(
                    pool,
                    "recording_recovery_failed",
                    json!({ "stage": "docker_stop", "error": err }),
                )
                .await;
                db::note_reconcile_or_warn(pool, Some(&err), Some("recorder_restart")).await;
                return ReconcileReport {
                    desired: state.supervisor_desired,
                    version: state.supervisor_version,
                    container: "stopped".into(),
                    hdd_ok: true,
                    error: Some(err),
                    stage: Some("recorder_restart".into()),
                };
            }
            if let Err(err) = docker::compose_up_async(&docker_cfg).await {
                let _ = db::insert_recovery_audit(
                    pool,
                    "recording_recovery_failed",
                    json!({ "stage": "docker_up", "error": err }),
                )
                .await;
                db::note_reconcile_or_warn(pool, Some(&err), Some("recorder_restart")).await;
                return ReconcileReport {
                    desired: state.supervisor_desired,
                    version: state.supervisor_version,
                    container: "stopped".into(),
                    hdd_ok: true,
                    error: Some(err),
                    stage: Some("recorder_restart".into()),
                };
            }
            let _ = db::note_restart(pool).await;
            let _ = db::insert_recovery_audit(
                pool,
                "recording_recovery_started",
                json!({ "reason": "recorder_error" }),
            )
            .await;
            let _ = db::insert_recording_event_pool(
                pool,
                "recovery_completed",
                "success",
                Some("Capture restarted after recorder error"),
                json!({ "reason": &recorder.reason }),
            )
            .await;
            db::note_reconcile_or_warn(pool, Some(&recorder.reason), Some("recorder_restarted"))
                .await;
            return ReconcileReport {
                desired: state.supervisor_desired,
                version: state.supervisor_version,
                container: "running".into(),
                hdd_ok: true,
                error: Some(recorder.reason),
                stage: Some("recorder_restarted".into()),
            };
        }
        db::note_reconcile_or_warn(pool, None, None).await;
        return ReconcileReport {
            desired: state.supervisor_desired,
            version: state.supervisor_version,
            container: "running".into(),
            hdd_ok: true,
            error: None,
            stage: None,
        };
    }
    if container == "running" {
        let fresh = db::load_state(pool).await.unwrap_or(state.clone());
        if fresh.supervisor_desired != "stopped" {
            db::note_reconcile_or_warn(pool, None, None).await;
            return ReconcileReport {
                desired: fresh.supervisor_desired,
                version: fresh.supervisor_version,
                container: container.into(),
                hdd_ok: false,
                error: None,
                stage: Some("stale_stop".into()),
            };
        }
        if let Err(err) = docker::compose_stop_async(&docker_cfg).await {
            db::note_reconcile_or_warn(pool, Some(&err), Some("docker_stop")).await;
            return ReconcileReport {
                desired: state.supervisor_desired,
                version: state.supervisor_version,
                container: container.into(),
                hdd_ok: false,
                error: Some(err),
                stage: Some("docker_stop".into()),
            };
        }
    }
    db::note_reconcile_or_warn(pool, None, None).await;
    ReconcileReport {
        desired: state.supervisor_desired,
        version: state.supervisor_version,
        container: "stopped".into(),
        hdd_ok: false,
        error: None,
        stage: None,
    }
}
