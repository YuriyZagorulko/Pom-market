//! HTTP control plane for capture supervisor.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::capture_supervisor::config::SupervisorConfig;
use crate::capture_supervisor::db;
use crate::capture_supervisor::docker::{
    self, compose_requires_backend_image, docker_from, resolve_pom_backend_image, ContainerState,
};
use crate::capture_supervisor::hdd;
use crate::capture_supervisor::reconcile::{reconcile_once, ReconcileReport};
use crate::capture_supervisor::resilience::{self, bootstrap_supervisor_db};

#[derive(Clone)]
struct AppState {
    cfg: SupervisorConfig,
    db: Arc<resilience::ResilientDbPool>,
    docker_guard: Arc<Mutex<()>>,
    last_reconcile: Arc<Mutex<Option<ReconcileReport>>>,
    db_transient_streak: Arc<Mutex<u32>>,
}

#[derive(Serialize)]
struct StatusBody {
    supervisor: Value,
    container: String,
    hdd: Value,
    last_reconcile: Option<String>,
    database: Value,
    capture: Option<Value>,
    backend_image: Value,
}

#[derive(Deserialize)]
struct VersionBody {
    supervisor_version: Option<i64>,
}

pub async fn run_server(cfg: SupervisorConfig) -> Result<(), String> {
    let docker_cfg = docker_from(&cfg);
    match resolve_pom_backend_image(&docker_cfg) {
        Ok(image) => {
            tracing::info!(%image, compose = %cfg.compose_file.display(), "capture image for compose")
        }
        Err(err) if compose_requires_backend_image(&cfg.compose_file) => {
            tracing::warn!(error = %err, "capture compose is missing POM_BACKEND_IMAGE");
        }
        Err(_) => {}
    }
    tracing::info!(
        bind = %cfg.bind,
        repo = %cfg.repo_root.display(),
        hdd = %cfg.host_mount.display(),
        "capture supervisor starting"
    );
    let db = bootstrap_supervisor_db(&cfg).await;
    db.clone().spawn_watchdog();
    let state = AppState {
        cfg: cfg.clone(),
        db: db.clone(),
        docker_guard: Arc::new(Mutex::new(())),
        last_reconcile: Arc::new(Mutex::new(None)),
        db_transient_streak: Arc::new(Mutex::new(0)),
    };
    let authed = Router::new()
        .route("/reconcile", post(reconcile))
        .route("/start", post(start))
        .route("/stop", post(stop))
        .route_layer(from_fn_with_state(state.clone(), require_bearer));
    let app = Router::new()
        .route("/health", get(health))
        .route("/status", get(status))
        .merge(authed)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind(&cfg.bind)
        .await
        .map_err(|e| format!("bind {}: {e}", cfg.bind))?;
    tracing::info!(bind = %cfg.bind, "capture supervisor listening");
    let reconcile_cfg = cfg.clone();
    let reconcile_db = db.clone();
    let guard = state.docker_guard.clone();
    let last = state.last_reconcile.clone();
    let streak = state.db_transient_streak.clone();
    let initial_cfg = cfg.clone();
    let initial_db = db.clone();
    let initial_guard = state.docker_guard.clone();
    let initial_last = state.last_reconcile.clone();
    let initial_streak = state.db_transient_streak.clone();
    tokio::spawn(async move {
        let report = run_reconcile_tracked(
            &initial_cfg,
            &initial_db,
            &*initial_guard,
            &initial_last,
            &initial_streak,
        )
        .await;
        if let Some(stage) = report.stage.as_deref() {
            tracing::info!(stage, desired = %report.desired, container = %report.container, "startup reconcile");
        }
    });
    tokio::spawn(async move {
        let period = std::time::Duration::from_secs(reconcile_cfg.reconcile_seconds.max(5));
        loop {
            tokio::time::sleep(period).await;
            let report =
                run_reconcile_tracked(&reconcile_cfg, &reconcile_db, &*guard, &last, &streak).await;
            if report.error.is_some() {
                tracing::warn!(
                    stage = report.stage.as_deref().unwrap_or("unknown"),
                    error = report.error.as_deref().unwrap_or(""),
                    "periodic reconcile incomplete"
                );
            }
        }
    });
    axum::serve(listener, app)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn run_reconcile_tracked(
    cfg: &SupervisorConfig,
    db: &Arc<resilience::ResilientDbPool>,
    docker_guard: &Mutex<()>,
    last_reconcile: &Arc<Mutex<Option<ReconcileReport>>>,
    streak: &Arc<Mutex<u32>>,
) -> ReconcileReport {
    let _ = db.ensure_healthy().await;
    let pool = db.pool().await;
    let report = reconcile_once(cfg, &pool, docker_guard).await;
    if report.stage.as_deref() == Some("database") {
        let mut s = streak.lock().await;
        *s += 1;
    } else if report.error.is_none() {
        let mut s = streak.lock().await;
        *s = 0;
    }
    *last_reconcile.lock().await = Some(report.clone());
    report
}

async fn require_bearer(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let auth = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let expected = format!("Bearer {}", state.cfg.token);
    if auth != expected {
        return Err(ApiError::unauthorized());
    }
    Ok(next.run(request).await)
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    let db = match state.db.ping().await {
        Ok(()) => "ok",
        Err(err) => {
            if resilience::is_transient_db_error(&err) {
                "degraded"
            } else {
                "error"
            }
        }
    };
    let streak = *state.db_transient_streak.lock().await;
    let last = state.last_reconcile.lock().await.clone();
    Json(json!({
        "status": if db == "ok" { "ok" } else { "degraded" },
        "database": db,
        "database_reconnects": state.db.reconnect_count(),
        "transient_db_failures": streak,
        "last_reconcile_stage": last.as_ref().and_then(|r| r.stage.clone()),
        "last_reconcile_error": last.as_ref().and_then(|r| r.error.clone()),
    }))
}

async fn status(State(state): State<AppState>) -> Json<StatusBody> {
    let _ = state.db.ensure_healthy().await;
    let pool = state.db.pool().await;
    let db_status = if state.db.ping().await.is_ok() {
        "ok"
    } else {
        "degraded"
    };
    let sup = db::load_state(&pool).await.ok();
    let docker_cfg = docker_from(&state.cfg);
    let container = match docker::container_state_async(&docker_cfg).await {
        Ok(ContainerState::Running) => "running",
        Ok(ContainerState::Stopped) => "stopped",
        Ok(ContainerState::Absent) => "absent",
        Err(_) => "unknown",
    }
    .to_string();
    let hdd = hdd::check_host_hdd(
        &state.cfg.disk_uuid,
        &state.cfg.host_mount,
        &state.cfg.host_data_dir,
        state.cfg.disk_source.as_deref(),
        state.cfg.hdd_script.as_deref(),
    );
    let capture = db::load_capture_health(&pool).await.ok().map(|row| {
        json!({
            "connection_status": row.connection_status,
            "last_heartbeat_at": row.last_heartbeat_at,
            "last_event_at": row.last_event_at,
            "subscribed_markets": row.subscribed_markets,
            "subscribed_tokens": row.subscribed_tokens,
            "events_today": row.events_today,
            "parquet_bytes": row.parquet_bytes,
            "degraded": row.degraded,
            "disk_warning": row.disk_warning,
            "detail": row.detail,
        })
    });
    let last_reconcile = sup
        .as_ref()
        .and_then(|s| s.supervisor_last_reconcile_at.map(|t| t.to_rfc3339()));
    let running_image = docker::capture_container_image_id_async(&docker_cfg)
        .await
        .ok()
        .flatten();
    let expected_digest = std::env::var("POM_BACKEND_IMAGE_DIGEST")
        .ok()
        .filter(|s| !s.is_empty());
    let mismatch = match (expected_digest.as_deref(), running_image.as_deref()) {
        (Some(expected), Some(running)) => expected != running,
        _ => false,
    };
    Json(StatusBody {
        supervisor: json!({
            "desired": sup.as_ref().map(|s| s.supervisor_desired.clone()).unwrap_or_else(|| "unknown".into()),
            "version": sup.as_ref().map(|s| s.supervisor_version).unwrap_or(0),
            "operation": sup.as_ref().map(|s| s.supervisor_operation.clone()).unwrap_or_default(),
            "last_error": sup.as_ref().and_then(|s| s.supervisor_last_error.clone()),
            "last_error_stage": sup.as_ref().and_then(|s| s.supervisor_last_error_stage.clone()),
        }),
        container,
        hdd: json!({ "ok": hdd.ok, "error": hdd.error, "stage": hdd.stage }),
        last_reconcile,
        database: json!({ "status": db_status, "reconnects": state.db.reconnect_count() }),
        capture,
        backend_image: json!({
            "expected_digest": expected_digest,
            "running_container_image": running_image,
            "digest_mismatch": mismatch,
        }),
    })
}

async fn reconcile(State(state): State<AppState>) -> Json<ReconcileReport> {
    Json(
        run_reconcile_tracked(
            &state.cfg,
            &state.db,
            &*state.docker_guard,
            &state.last_reconcile,
            &state.db_transient_streak,
        )
        .await,
    )
}

async fn start(
    State(state): State<AppState>,
    body: Option<Json<VersionBody>>,
) -> Result<Json<ReconcileReport>, ApiError> {
    let min_ver = body.and_then(|b| b.supervisor_version);
    let pool = state.db.pool().await;
    let sup = db::load_state(&pool).await.map_err(ApiError::bad)?;
    if let Some(v) = min_ver {
        if sup.supervisor_version < v {
            return Err(ApiError::conflict("stale supervisor_version"));
        }
    }
    if sup.supervisor_desired != "running" {
        return Err(ApiError::conflict("supervisor_desired is not running"));
    }
    Ok(Json(
        run_reconcile_tracked(
            &state.cfg,
            &state.db,
            &*state.docker_guard,
            &state.last_reconcile,
            &state.db_transient_streak,
        )
        .await,
    ))
}

async fn stop(
    State(state): State<AppState>,
    body: Option<Json<VersionBody>>,
) -> Result<Json<ReconcileReport>, ApiError> {
    let min_ver = body.and_then(|b| b.supervisor_version);
    let pool = state.db.pool().await;
    let sup = db::load_state(&pool).await.map_err(ApiError::bad)?;
    if let Some(v) = min_ver {
        if sup.supervisor_version < v {
            return Err(ApiError::conflict("stale supervisor_version"));
        }
    }
    if sup.supervisor_desired != "stopped" {
        return Err(ApiError::conflict("supervisor_desired is not stopped"));
    }
    Ok(Json(
        run_reconcile_tracked(
            &state.cfg,
            &state.db,
            &*state.docker_guard,
            &state.last_reconcile,
            &state.db_transient_streak,
        )
        .await,
    ))
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }
    fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: msg.into(),
        }
    }
    fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: "unauthorized".into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}
