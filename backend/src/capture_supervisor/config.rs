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
}

impl SupervisorConfig {
    pub fn from_env() -> Result<Self, String> {
        let repo_root = std::env::var("CAPTURE_REPO_ROOT")
            .map(PathBuf::from)
            .or_else(|_| std::env::current_dir().map_err(|e| e.to_string()))?;
        let compose_rel = std::env::var("CAPTURE_COMPOSE_FILE").unwrap_or_else(|_| "docker-compose.capture.yml".into());
        let compose_file = repo_root.join(compose_rel);
        Ok(Self {
            bind: std::env::var("CAPTURE_SUPERVISOR_BIND").unwrap_or_else(|_| "127.0.0.1:9471".into()),
            token: std::env::var("CAPTURE_SUPERVISOR_TOKEN")
                .map_err(|_| "CAPTURE_SUPERVISOR_TOKEN is required".to_string())?,
            database_url: std::env::var("SUPERVISOR_DATABASE_URL")
                .or_else(|_| std::env::var("WORKER_DATABASE_URL"))
                .map_err(|_| "SUPERVISOR_DATABASE_URL or WORKER_DATABASE_URL is required".to_string())?,
            repo_root,
            compose_file,
            compose_project: std::env::var("CAPTURE_COMPOSE_PROJECT").unwrap_or_else(|_| "pom-market-capture".into()),
            reconcile_seconds: std::env::var("CAPTURE_SUPERVISOR_RECONCILE_SECONDS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30),
            docker_bin: std::env::var("CAPTURE_DOCKER_BIN").unwrap_or_else(|_| "docker".into()),
            disk_uuid: std::env::var("CLOB_CAPTURE_DISK_UUID")
                .unwrap_or_else(|_| crate::clob_capture::PRODUCTION_DISK_UUID.into()),
            host_mount: PathBuf::from(
                std::env::var("CLOB_CAPTURE_HOST_MOUNT").unwrap_or_else(|_| crate::clob_capture::PRODUCTION_HOST_MOUNT.into()),
            ),
            host_data_dir: PathBuf::from(
                std::env::var("CLOB_CAPTURE_HOST_DATA").unwrap_or_else(|_| crate::clob_capture::PRODUCTION_HOST_DATA_DIR.into()),
            ),
            disk_source: std::env::var("CLOB_CAPTURE_DISK_SOURCE").ok().filter(|s| !s.is_empty()),
            hdd_script: std::env::var("CAPTURE_HDD_CHECK_SCRIPT").ok().map(PathBuf::from),
        })
    }
}