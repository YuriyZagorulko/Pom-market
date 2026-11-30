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
use sqlx::PgPool;
use tokio::sync::Mutex;

use crate::capture_supervisor::config::SupervisorConfig;
use crate::capture_supervisor::db;
use crate::capture_supervisor::docker::{self, docker_from, ContainerState};
use crate::capture_supervisor::hdd;
use crate::capture_supervisor::reconcile::{reconcile_once, ReconcileReport};

#[derive(Clone)]
struct AppState {
    cfg: SupervisorConfig,
    pool: PgPool,
    docker_guard: Arc<Mutex<()>>,
}

#[derive(Serialize)]
struct StatusBody {
    supervisor: Value,
    container: String,
    hdd: Value,
    last_reconcile: Option<String>,
}

#[derive(Deserialize)]
struct VersionBody {
    supervisor_version: Option<i64>,
}

pub async fn run_server(cfg: SupervisorConfig) -> Result<(), String> {
    let pool = crate::db::connect(&cfg.database_url).await.map_err(|e| e.to_string())?;
    let state = AppState {
        cfg: cfg.clone(),
        pool: pool.clone(),
        docker_guard: Arc::new(Mutex::new(())),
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
    let reconcile_pool = pool.clone();
    let guard = state.docker_guard.clone();
    let initial_cfg = cfg.clone();
    let initial_pool = pool.clone();
    let initial_guard = state.docker_guard.clone();
    tokio::spawn(async move {
        let _ = reconcile_once(&initial_cfg, &initial_pool, &initial_guard).await;
    });
    tokio::spawn(async move {
        let period = std::time::Duration::from_secs(reconcile_cfg.reconcile_seconds);
        loop {
            tokio::time::sleep(period).await;
            let _ = reconcile_once(&reconcile_cfg, &reconcile_pool, &guard).await;
        }
    });
    axum::serve(listener, app).await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn require_bearer(State(state): State<AppState>, request: Request, next: Next) -> Result<Response, ApiError> {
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

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn status(State(state): State<AppState>) -> Result<Json<StatusBody>, ApiError> {
    let sup = db::load_state(&state.pool).await.map_err(ApiError::bad)?;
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
    Ok(Json(StatusBody {
        supervisor: json!({
            "desired": sup.supervisor_desired,
            "version": sup.supervisor_version,
            "operation": sup.supervisor_operation,
            "last_error": sup.supervisor_last_error,
            "last_error_stage": sup.supervisor_last_error_stage,
        }),
        container,
        hdd: json!({ "ok": hdd.ok, "error": hdd.error, "stage": hdd.stage }),
        last_reconcile: sup.supervisor_last_reconcile_at.map(|t| t.to_rfc3339()),
    }))
}

async fn reconcile(State(state): State<AppState>) -> Result<Json<ReconcileReport>, ApiError> {
    Ok(Json(reconcile_once(&state.cfg, &state.pool, &state.docker_guard).await))
}

async fn start(
    State(state): State<AppState>,
    body: Option<Json<VersionBody>>,
) -> Result<Json<ReconcileReport>, ApiError> {
    let min_ver = body.and_then(|b| b.supervisor_version);
    let sup = db::load_state(&state.pool).await.map_err(ApiError::bad)?;
    if let Some(v) = min_ver {
        if sup.supervisor_version < v {
            return Err(ApiError::conflict("stale supervisor_version"));
        }
    }
    if sup.supervisor_desired != "running" {
        return Err(ApiError::conflict("supervisor_desired is not running"));
    }
    Ok(Json(reconcile_once(&state.cfg, &state.pool, &state.docker_guard).await))
}

async fn stop(
    State(state): State<AppState>,
    body: Option<Json<VersionBody>>,
) -> Result<Json<ReconcileReport>, ApiError> {
    let min_ver = body.and_then(|b| b.supervisor_version);
    let sup = db::load_state(&state.pool).await.map_err(ApiError::bad)?;
    if let Some(v) = min_ver {
        if sup.supervisor_version < v {
            return Err(ApiError::conflict("stale supervisor_version"));
        }
    }
    if sup.supervisor_desired != "stopped" {
        return Err(ApiError::conflict("supervisor_desired is not stopped"));
    }
    Ok(Json(reconcile_once(&state.cfg, &state.pool, &state.docker_guard).await))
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