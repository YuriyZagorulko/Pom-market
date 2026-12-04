use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct SupervisorConfig {
    pub bind: String,
    pub token: String,
    pub database_url: String,
    pub repo_root: PathBuf,
    pub compose_file: PathBuf,
    pub compose_project: String,
    pub reconcile_seconds: u64,
    pub docker_bin: String,
    pub disk_uuid: String,
    pub host_mount: PathBuf,
    pub host_data_dir: PathBuf,
    pub disk_source: Option<String>,
    pub hdd_script: Option<PathBuf>,
    /// Max seconds between PostgreSQL reconnect attempts at supervisor startup.
    pub db_retry_max_interval_secs: u64,
    /// sqlx pool `acquire_timeout` for supervisor DB access.
    pub db_acquire_timeout_secs: u64,
    pub db_max_connections: u32,
}

impl SupervisorConfig {
    pub fn db_acquire_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.db_acquire_timeout_secs.max(5))
    }

    pub fn db_retry_max_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.db_retry_max_interval_secs.clamp(5, 300))
    }

    pub fn db_retry_initial(&self) -> std::time::Duration {
        std::time::Duration::from_millis(500)
    }
}

impl SupervisorConfig {
    pub fn from_env() -> Result<Self, String> {
        let repo_root = std::env::var("CAPTURE_REPO_ROOT")
            .map(PathBuf::from)
            .or_else(|_| std::env::current_dir().map_err(|e| e.to_string()))?;
        let compose_rel = std::env::var("CAPTURE_COMPOSE_FILE")
            .unwrap_or_else(|_| "docker-compose.capture.yml".into());
        let compose_file = repo_root.join(compose_rel);
        Ok(Self {
            bind: std::env::var("CAPTURE_SUPERVISOR_BIND")
                .unwrap_or_else(|_| "127.0.0.1:9471".into()),
            token: {
                let token = std::env::var("CAPTURE_SUPERVISOR_TOKEN")
                    .map_err(|_| "CAPTURE_SUPERVISOR_TOKEN is required".to_string())?;
                if token.trim().is_empty() {
                    return Err("CAPTURE_SUPERVISOR_TOKEN is empty".into());
                }
                token
            },
            database_url: std::env::var("SUPERVISOR_DATABASE_URL")
                .or_else(|_| std::env::var("WORKER_DATABASE_URL"))
                .map_err(|_| {
                    "SUPERVISOR_DATABASE_URL or WORKER_DATABASE_URL is required".to_string()
                })?,
            repo_root,
            compose_file,
            compose_project: std::env::var("CAPTURE_COMPOSE_PROJECT")
                .unwrap_or_else(|_| "pom-market-capture".into()),
            reconcile_seconds: std::env::var("CAPTURE_SUPERVISOR_RECONCILE_SECONDS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
            docker_bin: std::env::var("CAPTURE_DOCKER_BIN").unwrap_or_else(|_| "docker".into()),
            disk_uuid: std::env::var("CLOB_CAPTURE_DISK_UUID")
                .unwrap_or_else(|_| crate::clob_capture::PRODUCTION_DISK_UUID.into()),
            host_mount: PathBuf::from(
                std::env::var("CLOB_CAPTURE_HOST_MOUNT")
                    .unwrap_or_else(|_| crate::clob_capture::PRODUCTION_HOST_MOUNT.into()),
            ),
            host_data_dir: PathBuf::from(
                std::env::var("CLOB_CAPTURE_HOST_DATA")
                    .unwrap_or_else(|_| crate::clob_capture::PRODUCTION_HOST_DATA_DIR.into()),
            ),
            disk_source: std::env::var("CLOB_CAPTURE_DISK_SOURCE")
                .ok()
                .filter(|s| !s.is_empty()),
            hdd_script: std::env::var("CAPTURE_HDD_CHECK_SCRIPT")
                .ok()
                .map(PathBuf::from),
            db_retry_max_interval_secs: std::env::var("CAPTURE_SUPERVISOR_DB_RETRY_MAX_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
            db_acquire_timeout_secs: std::env::var("CAPTURE_SUPERVISOR_DB_ACQUIRE_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
            db_max_connections: std::env::var("CAPTURE_SUPERVISOR_DB_MAX_CONNECTIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5),
        })
    }
}
