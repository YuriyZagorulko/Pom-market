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
        // The capture compose reads `${POM_CAPTURE_IMAGE:-${POM_BACKEND_IMAGE}}`; both name
        // the image capture must run, so a stale process value cannot pick another one.
        cmd.env("POM_CAPTURE_IMAGE", &image);
        cmd.env("POM_BACKEND_IMAGE", image);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())
}

/// Production capture compose interpolates `${POM_CAPTURE_IMAGE:-${POM_BACKEND_IMAGE:?...}}`.
/// The dev compose file does not.
pub fn compose_requires_backend_image(compose_file: &Path) -> bool {
    std::fs::read_to_string(compose_file)
        .map(|text| text.contains("POM_BACKEND_IMAGE") || text.contains("POM_CAPTURE_IMAGE"))
        .unwrap_or(false)
}

pub fn resolve_pom_backend_image(cfg: &DockerConfig) -> Result<String, String> {
    lookup_backend_image(cfg).ok_or_else(|| {
        "POM_BACKEND_IMAGE is required to start clob-capture. Set it in the supervisor environment or in the repo .env passed via --env-file. Capture starts with --no-build --pull never and will not build or pull an image.".into()
    })
}

/// Release identity of the capture image. `POM_CAPTURE_IMAGE` in the repo `.env` is the
/// capture pin: a backend deploy leaves it on the image capture already runs, and only a
/// deploy that recreates capture moves it. Without a pin, capture follows
/// `POM_BACKEND_IMAGE` (the behaviour before the pin existed). The repo `.env`
/// (`--env-file`) is read first on every call: the cutover rewrites it, while the supervisor's process environment is
/// fixed when systemd started it and goes stale after a deploy. Before this order a
/// long-running supervisor passed the previous release's `POM_BACKEND_IMAGE` to compose
/// (the process variable overrides `--env-file` interpolation) and compared the running
/// container with the previous release's digest.
fn lookup_backend_image(cfg: &DockerConfig) -> Option<String> {
    if let Some(value) = env_assignment(&cfg.env_file, "POM_CAPTURE_IMAGE") {
        return Some(value);
    }
    if let Some(value) = env_assignment(&cfg.env_file, "POM_BACKEND_IMAGE") {
        return Some(value);
    }
    match &cfg.backend_image_env {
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
    }
}

/// Where a value of the expected release identity came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedImage {
    /// OCI image config digest (`docker image inspect --format '{{.Id}}'` on the classic
    /// image store).
    pub config_digest: Option<String>,
    /// Registry manifest digest. With the containerd image store, `docker inspect` of a
    /// container reports this one as `.Image`.
    pub manifest_digest: Option<String>,
    /// `capture_pin`, `env_file` or `process_env`.
    pub source: &'static str,
}

fn process_var(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The release the capture container should run, read fresh from the repo `.env` and only
/// then from the process environment.
pub fn expected_backend_identity(cfg: &DockerConfig) -> ExpectedImage {
    // The capture pin, when the cutover wrote one, is what capture is expected to run.
    if env_assignment(&cfg.env_file, "POM_CAPTURE_IMAGE").is_some() {
        let config = env_assignment(&cfg.env_file, "POM_CAPTURE_IMAGE_CONFIG_DIGEST");
        let manifest = env_assignment(&cfg.env_file, "POM_CAPTURE_REGISTRY_MANIFEST_DIGEST");
        // A pin without digests is an unknown identity, never the backend's: capture runs
        // the pinned image, so comparing it with the backend release would be a false alarm.
        return ExpectedImage {
            config_digest: config,
            manifest_digest: manifest,
            source: "capture_pin",
        };
    }
    let file_config = env_assignment(&cfg.env_file, "POM_BACKEND_IMAGE_CONFIG_DIGEST")
        .or_else(|| env_assignment(&cfg.env_file, "POM_BACKEND_IMAGE_DIGEST"));
    let file_manifest = env_assignment(&cfg.env_file, "POM_REGISTRY_MANIFEST_DIGEST");
    if file_config.is_some() || file_manifest.is_some() {
        return ExpectedImage {
            config_digest: file_config,
            manifest_digest: file_manifest,
            source: "env_file",
        };
    }
    ExpectedImage {
        config_digest: process_var("POM_BACKEND_IMAGE_CONFIG_DIGEST")
            .or_else(|| process_var("POM_BACKEND_IMAGE_DIGEST")),
        manifest_digest: process_var("POM_REGISTRY_MANIFEST_DIGEST"),
        source: "process_env",
    }
}

/// Result of comparing the running capture image with the expected release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageMatch {
    /// `config_digest` or `manifest_digest` when the running image is the release.
    pub matched_by: Option<&'static str>,
    /// True only when both sides are known and the running image is neither digest.
    pub mismatch: bool,
}

/// A running image is the release when it equals either of its two digests. The two
/// digests are never treated as each other: each is compared with its own value.
pub fn match_running_image(expected: &ExpectedImage, running: Option<&str>) -> ImageMatch {
    let Some(running) = running.map(str::trim).filter(|value| !value.is_empty()) else {
        return ImageMatch {
            matched_by: None,
            mismatch: false,
        };
    };
    if expected.config_digest.as_deref() == Some(running) {
        return ImageMatch {
            matched_by: Some("config_digest"),
            mismatch: false,
        };
    }
    if expected.manifest_digest.as_deref() == Some(running) {
        return ImageMatch {
            matched_by: Some("manifest_digest"),
            mismatch: false,
        };
    }
    ImageMatch {
        matched_by: None,
        mismatch: expected.config_digest.is_some() || expected.manifest_digest.is_some(),
    }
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

    fn identity_cfg(dir: &Path, process_image: &str) -> DockerConfig {
        DockerConfig {
            bin: "docker".into(),
            project: "pom-market-capture".into(),
            compose_file: dir.join("docker-compose.capture.yml"),
            stop_timeout: 25,
            project_directory: dir.to_path_buf(),
            env_file: dir.join(".env"),
            backend_image_env: Some(process_image.into()),
        }
    }

    #[test]
    fn the_repo_env_file_wins_over_a_stale_process_image() {
        let dir = std::env::temp_dir().join(format!("cap-dock-fresh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".env"), "POM_BACKEND_IMAGE=pom-market-backend:new\n").unwrap();
        let cfg = identity_cfg(&dir, "pom-market-backend:old");
        assert_eq!(
            lookup_backend_image(&cfg).as_deref(),
            Some("pom-market-backend:new")
        );
        fs::write(dir.join(".env"), "LOG_FORMAT=json\n").unwrap();
        assert_eq!(
            lookup_backend_image(&cfg).as_deref(),
            Some("pom-market-backend:old"),
            "without the key in the file the process value still applies"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expected_identity_is_read_from_the_env_file_on_every_call() {
        let dir = std::env::temp_dir().join(format!("cap-dock-ident-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = identity_cfg(&dir, "");
        let config = format!("sha256:{}", "a".repeat(64));
        let manifest = format!("sha256:{}", "b".repeat(64));
        fs::write(
            dir.join(".env"),
            format!("POM_BACKEND_IMAGE_CONFIG_DIGEST={config}\nPOM_REGISTRY_MANIFEST_DIGEST={manifest}\n"),
        )
        .unwrap();
        let first = expected_backend_identity(&cfg);
        assert_eq!(first.source, "env_file");
        assert_eq!(first.config_digest.as_deref(), Some(config.as_str()));
        assert_eq!(first.manifest_digest.as_deref(), Some(manifest.as_str()));
        let next = format!("sha256:{}", "c".repeat(64));
        fs::write(dir.join(".env"), format!("POM_BACKEND_IMAGE_DIGEST={next}\n")).unwrap();
        let second = expected_backend_identity(&cfg);
        assert_eq!(second.config_digest.as_deref(), Some(next.as_str()));
        assert_eq!(second.manifest_digest, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_capture_pin_wins_over_the_backend_release() {
        let dir = std::env::temp_dir().join(format!("cap-dock-pin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = identity_cfg(&dir, "pom-market-backend:process");
        let backend = format!("sha256:{}", "a".repeat(64));
        let pinned = format!("sha256:{}", "d".repeat(64));
        let pinned_manifest = format!("sha256:{}", "e".repeat(64));
        fs::write(
            dir.join(".env"),
            format!(
                "POM_BACKEND_IMAGE=pom-market-backend:new\nPOM_BACKEND_IMAGE_CONFIG_DIGEST={backend}\n\
                 POM_CAPTURE_IMAGE=pom-market-backend:old\nPOM_CAPTURE_IMAGE_CONFIG_DIGEST={pinned}\n\
                 POM_CAPTURE_REGISTRY_MANIFEST_DIGEST={pinned_manifest}\n"
            ),
        )
        .unwrap();
        assert_eq!(
            lookup_backend_image(&cfg).as_deref(),
            Some("pom-market-backend:old")
        );
        let expected = expected_backend_identity(&cfg);
        assert_eq!(expected.source, "capture_pin");
        assert_eq!(expected.config_digest.as_deref(), Some(pinned.as_str()));
        assert_eq!(
            expected.manifest_digest.as_deref(),
            Some(pinned_manifest.as_str())
        );
        assert!(!match_running_image(&expected, Some(&pinned_manifest)).mismatch);
        assert!(match_running_image(&expected, Some(&backend)).mismatch);

        // A pin without digests: unknown identity, not the backend's.
        fs::write(
            dir.join(".env"),
            format!(
                "POM_BACKEND_IMAGE_CONFIG_DIGEST={backend}\nPOM_CAPTURE_IMAGE=pom-market-backend:old\n"
            ),
        )
        .unwrap();
        let expected = expected_backend_identity(&cfg);
        assert_eq!(expected.source, "capture_pin");
        assert_eq!(expected.config_digest, None);
        assert!(!match_running_image(&expected, Some(&pinned)).mismatch);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_up_passes_the_capture_pin_to_both_image_variables() {
        let dir = std::env::temp_dir().join(format!("cap-dock-pinup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-docker");
        let log = dir.join("calls.log");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"CAPTURE=$POM_CAPTURE_IMAGE BACKEND=$POM_BACKEND_IMAGE\" >> \"{}\"\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(
            dir.join("docker-compose.capture.yml"),
            "services:\n  clob-capture:\n    image: ${POM_CAPTURE_IMAGE:-${POM_BACKEND_IMAGE:?x}}\n",
        )
        .unwrap();
        fs::write(
            dir.join(".env"),
            "POM_BACKEND_IMAGE=pom-market-backend:new\nPOM_CAPTURE_IMAGE=pom-market-backend:old\n",
        )
        .unwrap();
        let mut cfg = identity_cfg(&dir, "pom-market-backend:new");
        cfg.bin = script.to_string_lossy().into();
        compose_up(&cfg).unwrap();
        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.contains("CAPTURE=pom-market-backend:old BACKEND=pom-market-backend:old"),
            "{calls}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn running_image_matches_config_or_manifest_digest_and_nothing_else() {
        let config = format!("sha256:{}", "a".repeat(64));
        let manifest = format!("sha256:{}", "b".repeat(64));
        let other = format!("sha256:{}", "c".repeat(64));
        let expected = ExpectedImage {
            config_digest: Some(config.clone()),
            manifest_digest: Some(manifest.clone()),
            source: "env_file",
        };
        let classic = match_running_image(&expected, Some(&config));
        assert_eq!(classic.matched_by, Some("config_digest"));
        assert!(!classic.mismatch);
        let containerd = match_running_image(&expected, Some(&manifest));
        assert_eq!(containerd.matched_by, Some("manifest_digest"));
        assert!(!containerd.mismatch);
        let stale = match_running_image(&expected, Some(&other));
        assert_eq!(stale.matched_by, None);
        assert!(stale.mismatch, "a previous release must still be reported");
        let no_container = match_running_image(&expected, None);
        assert!(!no_container.mismatch);
        let config_only = ExpectedImage {
            config_digest: Some(config.clone()),
            manifest_digest: None,
            source: "process_env",
        };
        assert!(match_running_image(&config_only, Some(&manifest)).mismatch);
        let unknown = ExpectedImage {
            config_digest: None,
            manifest_digest: None,
            source: "process_env",
        };
        assert!(!match_running_image(&unknown, Some(&other)).mismatch);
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
