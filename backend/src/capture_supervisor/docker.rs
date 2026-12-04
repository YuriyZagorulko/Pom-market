//! Fixed docker compose invocations for clob-capture only.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[derive(Clone, Debug)]
pub struct DockerConfig {
    pub bin: String,
    pub project: String,
    pub compose_file: PathBuf,
    pub stop_timeout: u32,
    pub project_directory: PathBuf,
    pub env_file: PathBuf,
    /// Overrides the process environment when resolving `POM_BACKEND_IMAGE`.
    /// `Some("")` means the variable is unset (tests). `None` reads the process environment.
    pub backend_image_env: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContainerState {
    Running,
    Stopped,
    Absent,
}

/// Image ID (sha256:…) of the running clob-capture container, if any.
pub fn capture_container_image_id(cfg: &DockerConfig) -> Result<Option<String>, String> {
    let output = compose(cfg, &["ps", "-q", "clob-capture"])?;
    if !output.status.success() {
        return Ok(None);
    }
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if id.is_empty() {
        return Ok(None);
    }
    let ps = Command::new(&cfg.bin)
        .args(["inspect", "-f", "{{.Image}}", &id])
        .output()
        .map_err(|e| e.to_string())?;
    if !ps.status.success() {
        return Ok(None);
    }
    let image = String::from_utf8_lossy(&ps.stdout).trim().to_string();
    if image.is_empty() {
        Ok(None)
    } else {
        Ok(Some(image))
    }
}

pub async fn capture_container_image_id_async(
    cfg: &DockerConfig,
) -> Result<Option<String>, String> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || capture_container_image_id(&cfg))
        .await
        .map_err(|e| e.to_string())?
}

pub fn container_state(cfg: &DockerConfig) -> Result<ContainerState, String> {
    let output = compose(cfg, &["ps", "-q", "clob-capture"])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("docker compose ps failed: {}", stderr.trim()));
    }
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if id.is_empty() {
        return Ok(ContainerState::Absent);
    }
    let ps = Command::new(&cfg.bin)
        .args(["inspect", "-f", "{{.State.Running}}", &id])
        .output()
        .map_err(|e| e.to_string())?;
    if !ps.status.success() {
        return Ok(ContainerState::Absent);
    }
    let running = String::from_utf8_lossy(&ps.stdout).trim() == "true";
    Ok(if running {
        ContainerState::Running
    } else {
        ContainerState::Stopped
    })
}

pub fn compose_up(cfg: &DockerConfig) -> Result<(), String> {
    if compose_requires_backend_image(&cfg.compose_file) {
        resolve_pom_backend_image(cfg)?;
    }
    let output = compose(cfg, up_args(&cfg.compose_file))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "docker compose up failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

pub async fn container_state_async(cfg: &DockerConfig) -> Result<ContainerState, String> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || container_state(&cfg))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn compose_up_async(cfg: &DockerConfig) -> Result<(), String> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || compose_up(&cfg))
        .await
        .map_err(|e| e.to_string())?
}

pub async fn compose_stop_async(cfg: &DockerConfig) -> Result<(), String> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || compose_stop(&cfg))
        .await
        .map_err(|e| e.to_string())?
}

pub fn compose_stop(cfg: &DockerConfig) -> Result<(), String> {
    let timeout = cfg.stop_timeout.to_string();
    let output = compose(cfg, &["stop", "-t", &timeout, "clob-capture"])?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "docker compose stop failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn compose(cfg: &DockerConfig, args: &[&str]) -> Result<Output, String> {
    if !cfg.compose_file.is_file() {
        return Err(format!(
            "compose file missing: {}",
            cfg.compose_file.display()
        ));
    }
    let mut cmd = Command::new(&cfg.bin);
    cmd.arg("compose");
    if cfg.project_directory.as_os_str().len() > 0 {
        cmd.arg("--project-directory").arg(&cfg.project_directory);
    }
    if cfg.env_file.is_file() {
        cmd.arg("--env-file").arg(&cfg.env_file);
    }
    cmd.arg("-p")
        .arg(&cfg.project)
        .arg("-f")
        .arg(&cfg.compose_file);
    for arg in args {
        cmd.arg(arg);
    }
    if let Some(image) = lookup_backend_image(cfg) {
        cmd.env("POM_BACKEND_IMAGE", image);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())
}

/// Production capture compose interpolates `${POM_BACKEND_IMAGE:?...}`. The dev compose file does not.
pub fn compose_requires_backend_image(compose_file: &Path) -> bool {
    std::fs::read_to_string(compose_file)
        .map(|text| text.contains("POM_BACKEND_IMAGE"))
        .unwrap_or(false)
}

pub fn resolve_pom_backend_image(cfg: &DockerConfig) -> Result<String, String> {
    lookup_backend_image(cfg).ok_or_else(|| {
        "POM_BACKEND_IMAGE is required to start clob-capture. Set it in the supervisor environment or in the repo .env passed via --env-file. Capture starts with --no-build --pull never and will not build or pull an image.".into()
    })
}

fn lookup_backend_image(cfg: &DockerConfig) -> Option<String> {
    let from_process = match &cfg.backend_image_env {
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        None => std::env::var("POM_BACKEND_IMAGE")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()),
    };
    if from_process.is_some() {
        return from_process;
    }
    env_assignment(&cfg.env_file, "POM_BACKEND_IMAGE")
}

fn env_assignment(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((found, value)) = line.split_once('=') else {
            continue;
        };
        if found.trim() != key {
            continue;
        }
        let value = value.trim().trim_matches('"').trim_matches('\'');
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// Dev compose still has a `build:` section used by local iteration. Every other capture
/// compose file must use the image already present on the host.
fn up_args(compose_file: &Path) -> &'static [&'static str] {
    if compose_file.file_name().and_then(|name| name.to_str())
        == Some("docker-compose.capture.dev.yml")
    {
        &["up", "-d", "--no-deps", "clob-capture"]
    } else {
        &[
            "up",
            "-d",
            "--no-deps",
            "--no-build",
            "--pull",
            "never",
            "clob-capture",
        ]
    }
}

pub fn docker_from(cfg: &crate::capture_supervisor::config::SupervisorConfig) -> DockerConfig {
    DockerConfig {
        bin: cfg.docker_bin.clone(),
        project: cfg.compose_project.clone(),
        compose_file: cfg.compose_file.clone(),
        stop_timeout: 25,
        project_directory: cfg.repo_root.clone(),
        env_file: cfg.repo_root.join(".env"),
        backend_image_env: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::Path;

    #[test]
    fn compose_up_uses_fixed_args() {
        let dir = std::env::temp_dir().join(format!("cap-dock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-docker");
        let log = dir.join("calls.log");
        let mut f = fs::File::create(&script).unwrap();
        writeln!(
            f,
            r#"#!/bin/sh
echo "$@" >> "{}"
if echo "$@" | grep -q ' up '; then exit 0; fi
if echo "$@" | grep -q ' ps '; then exit 0; fi
exit 0
"#,
            log.display()
        )
        .unwrap();
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
        }
        let compose = dir.join("docker-compose.capture.yml");
        fs::write(&compose, "services:\n  clob-capture:\n    image: scratch\n").unwrap();
        let cfg = DockerConfig {
            bin: script.to_string_lossy().into(),
            project: "pom-market-capture".into(),
            compose_file: compose,
            stop_timeout: 25,
            project_directory: dir.clone(),
            env_file: dir.join(".env"),
            backend_image_env: Some(String::new()),
        };
        compose_up(&cfg).unwrap();
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("compose"));
        assert!(calls.contains("--project-directory"));
        assert!(calls.contains("pom-market-capture"));
        assert!(calls.contains("--no-build"));
        assert!(calls.contains("--pull"));
        assert!(calls.contains("never"));
        assert!(calls.contains("up"));
        assert!(calls.contains("--no-deps"));
        assert!(calls.contains("clob-capture"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_up_refuses_missing_backend_image_without_calling_docker() {
        let dir = std::env::temp_dir().join(format!("cap-dock-img-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-docker");
        let log = dir.join("calls.log");
        fs::write(&script, "#!/bin/sh\necho \"$@\" >> \"$0.log\"\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
        }
        let compose = dir.join("docker-compose.capture.yml");
        fs::write(
            &compose,
            "services:\n  clob-capture:\n    image: ${POM_BACKEND_IMAGE:?set POM_BACKEND_IMAGE}\n",
        )
        .unwrap();
        fs::write(dir.join(".env"), "LOG_FORMAT=json\n").unwrap();
        let cfg = DockerConfig {
            bin: script.to_string_lossy().into(),
            project: "pom-market-capture".into(),
            compose_file: compose,
            stop_timeout: 25,
            project_directory: dir.clone(),
            env_file: dir.join(".env"),
            backend_image_env: Some(String::new()),
        };
        let err = compose_up(&cfg).unwrap_err();
        assert!(err.contains("POM_BACKEND_IMAGE"), "{err}");
        assert!(
            !dir.join("mock-docker.log").exists(),
            "docker must not run without POM_BACKEND_IMAGE"
        );
        let _ = log;
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_up_reads_backend_image_from_env_file() {
        let dir = std::env::temp_dir().join(format!("cap-dock-env-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-docker");
        let log = dir.join("calls.log");
        let mut f = fs::File::create(&script).unwrap();
        writeln!(
            f,
            "#!/bin/sh\necho \"$@\" >> \"{}\"\necho \"POM_BACKEND_IMAGE=$POM_BACKEND_IMAGE\" >> \"{}\"\nexit 0\n",
            log.display(),
            log.display()
        )
        .unwrap();
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).unwrap();
        }
        let compose = dir.join("docker-compose.capture.yml");
        fs::write(
            &compose,
            "services:\n  clob-capture:\n    image: ${POM_BACKEND_IMAGE:?set POM_BACKEND_IMAGE}\n",
        )
        .unwrap();
        fs::write(
            dir.join(".env"),
            "POM_BACKEND_IMAGE=pom-market-backend:abc123\n",
        )
        .unwrap();
        let cfg = DockerConfig {
            bin: script.to_string_lossy().into(),
            project: "pom-market-capture".into(),
            compose_file: compose,
            stop_timeout: 25,
            project_directory: dir.clone(),
            env_file: dir.join(".env"),
            backend_image_env: Some(String::new()),
        };
        compose_up(&cfg).unwrap();
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("--env-file"), "{calls}");
        assert!(calls.contains("--no-build"), "{calls}");
        assert!(calls.contains("never"), "{calls}");
        assert!(
            calls.contains("POM_BACKEND_IMAGE=pom-market-backend:abc123"),
            "{calls}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dev_compose_keeps_build_for_local_iteration() {
        let name = Path::new("docker-compose.capture.dev.yml");
        assert_eq!(
            up_args(name),
            &["up", "-d", "--no-deps", "clob-capture"][..]
        );
        assert!(up_args(Path::new("docker-compose.capture.yml")).contains(&"--no-build"));
        assert!(up_args(Path::new("docker-compose.capture.yml")).contains(&"never"));
    }
}
