//! HTTP client for the capture supervisor control plane.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone)]
pub struct CaptureSupervisorClient {
    base: String,
    token: String,
    http: Client,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SupervisorStatus {
    pub supervisor: SupervisorDbSnap,
    pub container: String,
    pub hdd: Value,
    pub last_reconcile: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SupervisorDbSnap {
    pub desired: String,
    pub version: i64,
    pub operation: String,
    pub last_error: Option<String>,
    pub last_error_stage: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReconcileReport {
    pub desired: String,
    pub version: i64,
    pub container: String,
    pub hdd_ok: bool,
    pub error: Option<String>,
    pub stage: Option<String>,
}

#[derive(Serialize)]
struct VersionBody {
    supervisor_version: i64,
}

impl CaptureSupervisorClient {
    pub fn from_env() -> Option<Self> {
        let base = std::env::var("CAPTURE_SUPERVISOR_URL").ok()?;
        let token = std::env::var("CAPTURE_SUPERVISOR_TOKEN").ok()?;
        if base.trim().is_empty() || token.trim().is_empty() {
            return None;
        }
        let timeout = std::env::var("CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);
        Some(Self {
            base: base.trim_end_matches('/').to_string(),
            token,
            http: Client::builder()
                .timeout(std::time::Duration::from_secs(timeout))
                .build()
                .ok()?,
        })
    }

    pub fn for_test(base: String, token: String) -> Self {
        Self {
            base,
            token,
            http: Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("reqwest client"),
        }
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("Authorization", format!("Bearer {}", self.token))
    }

    pub async fn health(&self) -> Result<(), String> {
        let url = format!("{}/health", self.base);
        self.http
            .get(url)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn status(&self) -> Result<SupervisorStatus, String> {
        let url = format!("{}/status", self.base);
        self.auth(self.http.get(&url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn reconcile(&self, version: i64) -> Result<ReconcileReport, String> {
        self.post_op("/reconcile", version).await
    }

    pub async fn start(&self, version: i64) -> Result<ReconcileReport, String> {
        self.post_op("/start", version).await
    }

    pub async fn stop(&self, version: i64) -> Result<ReconcileReport, String> {
        self.post_op("/stop", version).await
    }

    async fn post_op(&self, path: &str, version: i64) -> Result<ReconcileReport, String> {
        let url = format!("{}{}", self.base, path);
        self.auth(self.http.post(url).json(&VersionBody {
            supervisor_version: version,
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())
    }
}

pub fn supervisor_detail(report: &ReconcileReport) -> Value {
    json!({
        "desired": report.desired,
        "version": report.version,
        "container": report.container,
        "hdd_ok": report.hdd_ok,
        "error": report.error,
        "stage": report.stage,
    })
}
