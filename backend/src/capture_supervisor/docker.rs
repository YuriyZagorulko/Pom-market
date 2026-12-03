//! Fixed docker compose invocations for clob-capture only.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[derive(Clone, Debug)]
pub struct DockerConfig {
    pub bin: String,
    pub project: String,
    pub compose_file: PathBuf,
    pub stop_timeout: u32,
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

pub async fn capture_container_image_id_async(cfg: &DockerConfig) -> Result<Option<String>, String> {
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
    let output = compose(
        cfg,
        &["up", "-d", "--no-deps", "clob-capture"],
    )?;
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
        return Err(format!("compose file missing: {}", cfg.compose_file.display()));
    }
    let mut cmd = Command::new(&cfg.bin);
    cmd.arg("compose")
        .arg("-p")
        .arg(&cfg.project)
        .arg("-f")
        .arg(&cfg.compose_file);
    for arg in args {
        cmd.arg(arg);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())
}

pub fn docker_from(cfg: &crate::capture_supervisor::config::SupervisorConfig) -> DockerConfig {
    DockerConfig {
        bin: cfg.docker_bin.clone(),
        project: cfg.compose_project.clone(),
        compose_file: cfg.compose_file.clone(),
        stop_timeout: 25,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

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
        };
        compose_up(&cfg).unwrap();
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("compose"));
        assert!(calls.contains("pom-market-capture"));
        assert!(calls.contains("up"));
        assert!(calls.contains("clob-capture"));
        let _ = fs::remove_dir_all(&dir);
    }
}