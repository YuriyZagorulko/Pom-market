//! Fail-closed check for the capture HDD. The process never creates the marker
//! and never substitutes another directory.

use std::path::{Path, PathBuf};

pub const MARKER_NAME: &str = ".pommarket_hdd_mounted";
pub const PRODUCTION_DISK_UUID: &str = "2074496e-f50e-431a-a74d-1abe609ee656";
pub const PRODUCTION_DISK_SOURCE: &str = "/dev/sda1";
pub const PRODUCTION_HOST_MOUNT: &str = "/mnt/pommarket-clob";
pub const PRODUCTION_HOST_DATA_DIR: &str = "/mnt/pommarket-clob/market_capture";
pub const CONTAINER_DATA_DIR: &str = "/data/market_capture";
pub const CAPTURE_UID: u32 = 65534;
pub const CAPTURE_GID: u32 = 65534;

#[derive(Clone, Debug)]
pub struct GuardFacts<'a> {
    pub data_dir: &'a Path,
    pub guard_enabled: bool,
    pub directory_exists: bool,
    pub mountinfo: &'a str,
    pub marker_readable: bool,
    pub fstype: Option<&'a str>,
    pub uuid: Option<&'a str>,
    pub expected_uuid: Option<&'a str>,
}

pub fn evaluate(facts: GuardFacts<'_>) -> Result<(), String> {
    if !facts.directory_exists {
        return Err("capture data directory is unavailable".into());
    }
    if !facts.guard_enabled {
        return Ok(());
    }
    if !is_mount_point(facts.mountinfo, facts.data_dir) {
        return Err("capture data directory is not a mount point".into());
    }
    if !facts.marker_readable {
        return Err("capture HDD marker .pommarket_hdd_mounted is missing".into());
    }
    match facts.fstype {
        Some("ext4") => {}
        Some(other) => return Err(format!("capture filesystem is {other}, ext4 is required")),
        None => return Err("capture filesystem type is unknown".into()),
    }
    let Some(expected) = facts.expected_uuid else {
        return Ok(());
    };
    match facts.uuid {
        Some(uuid) if uuid.eq_ignore_ascii_case(expected) => Ok(()),
        Some(uuid) => Err(format!(
            "capture disk uuid {uuid} does not match {expected}"
        )),
        None => Err("capture disk uuid is unknown".into()),
    }
}

pub fn is_mount_point(mountinfo: &str, data_dir: &Path) -> bool {
    let wanted = normalize(data_dir);
    mountinfo
        .lines()
        .any(|line| mount_point(line).is_some_and(|point| normalize(Path::new(point)) == wanted))
}

pub fn fstype_of(mountinfo: &str, data_dir: &Path) -> Option<String> {
    let wanted = normalize(data_dir);
    mountinfo.lines().find_map(|line| {
        let point = mount_point(line)?;
        if normalize(Path::new(point)) != wanted {
            return None;
        }
        let rest = line.split(" - ").nth(1)?;
        rest.split_whitespace().next().map(str::to_string)
    })
}

fn mount_point(line: &str) -> Option<&str> {
    line.split_whitespace().nth(4)
}

fn normalize(path: &Path) -> String {
    path.to_string_lossy().trim_end_matches('/').to_string()
}

pub fn require_data_dir_from(
    dir: Option<&str>,
    guard_enabled: bool,
    mountinfo: &str,
) -> Result<PathBuf, String> {
    let Some(raw) = dir.map(str::trim).filter(|value| !value.is_empty()) else {
        return Err("CLOB_CAPTURE_DATA_DIR is required".into());
    };
    let data_dir = PathBuf::from(raw);
    let marker = data_dir.join(MARKER_NAME);
    let fstype = fstype_of(mountinfo, &data_dir);
    evaluate(GuardFacts {
        data_dir: &data_dir,
        guard_enabled,
        directory_exists: data_dir.is_dir(),
        mountinfo,
        marker_readable: marker.is_file(),
        fstype: fstype.as_deref(),
        uuid: None,
        expected_uuid: None,
    })?;
    if marker.exists() && !marker.is_file() {
        return Err("capture HDD marker is not a file".into());
    }
    Ok(data_dir)
}

pub fn catalog_read_only() -> bool {
    std::env::var("CLOB_CAPTURE_CATALOG_READ_ONLY")
        .ok()
        .as_deref()
        == Some("1")
}

fn reject_backtest_collision(data_dir: &Path) -> Result<(), String> {
    let Ok(backtest) = std::env::var("BACKTEST_CACHE_DIR") else {
        return Ok(());
    };
    let backtest = PathBuf::from(backtest.trim());
    if normalize(data_dir) == normalize(&backtest) {
        return Err("CLOB_CAPTURE_DATA_DIR must not equal BACKTEST_CACHE_DIR".into());
    }
    Ok(())
}

pub fn resolve_capture_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let guard_enabled = std::env::var("CLOB_CAPTURE_MOUNT_GUARD").ok().as_deref() == Some("1");
    if !guard_enabled {
        if let Some(path) = explicit {
            reject_backtest_collision(path)?;
            return Ok(path.to_path_buf());
        }
        let raw = std::env::var("CLOB_CAPTURE_DATA_DIR")
            .map_err(|_| "CLOB_CAPTURE_DATA_DIR is required".to_string())?;
        let data_dir = PathBuf::from(raw.trim());
        if !data_dir.is_dir() {
            return Err("capture data directory is unavailable".into());
        }
        reject_backtest_collision(&data_dir)?;
        return Ok(data_dir);
    }
    let mountinfo =
        std::fs::read_to_string("/proc/self/mountinfo").map_err(|err| err.to_string())?;
    let configured = match explicit {
        Some(path) => Some(path.to_string_lossy().into_owned()),
        None => std::env::var("CLOB_CAPTURE_DATA_DIR").ok(),
    };
    let data_dir = require_data_dir_from(configured.as_deref(), true, &mountinfo)?;
    reject_backtest_collision(&data_dir)?;
    confirm_visible_uuid(&data_dir, &mountinfo)?;
    if !catalog_read_only() {
        probe_writable(&data_dir)?;
    }
    Ok(data_dir)
}

/// Creates and removes one probe file. The process uid is the container user,
/// so a failure here means uid 65534 cannot write. No other directory is tried.
pub fn probe_writable(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".pommarket_write_probe-{}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(|_| "capture data directory is not writable".to_string())?;
    drop(file);
    std::fs::remove_file(&probe)
        .map_err(|_| "capture write probe could not be removed".to_string())?;
    if probe.exists() {
        return Err("capture write probe is still present".into());
    }
    Ok(())
}

pub fn uuid_source_matches(link_target: &str, mount_source: &str) -> bool {
    let link_name = Path::new(link_target)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let source_name = Path::new(mount_source)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    !link_name.is_empty() && link_name == source_name
}

pub fn mounted_source(mountinfo: &str, data_dir: &Path) -> Option<String> {
    let wanted = normalize(data_dir);
    mountinfo.lines().find_map(|line| {
        let point = mount_point(line)?;
        if normalize(Path::new(point)) != wanted {
            return None;
        }
        line.split(" - ")
            .nth(1)?
            .split_whitespace()
            .nth(1)
            .map(str::to_string)
    })
}

fn confirm_visible_uuid(data_dir: &Path, mountinfo: &str) -> Result<(), String> {
    let uuid = std::env::var("CLOB_CAPTURE_DISK_UUID")
        .unwrap_or_else(|_| PRODUCTION_DISK_UUID.to_string());
    let link = std::fs::read_link(Path::new("/dev/disk/by-uuid").join(&uuid))
        .map_err(|_| "capture disk uuid is unknown".to_string())?;
    let source = mounted_source(mountinfo, data_dir)
        .ok_or_else(|| "capture disk uuid is unknown".to_string())?;
    let seen = fstype_of(mountinfo, data_dir);
    let matched = uuid_source_matches(&link.to_string_lossy(), &source);
    evaluate(GuardFacts {
        data_dir,
        guard_enabled: true,
        directory_exists: true,
        mountinfo,
        marker_readable: data_dir.join(MARKER_NAME).is_file(),
        fstype: seen.as_deref(),
        uuid: matched.then_some(uuid.as_str()),
        expected_uuid: Some(uuid.as_str()),
    })
}

/// Capture V2 storage budget (`CAPTURE_V2_MAX_BYTES`), required on the production HDD.
///
/// With the mount guard on, recording refuses to start until an operator has set an
/// explicit positive budget: without one, V2 retention never deletes a sealed part and the
/// store grows until the disk is full. Development (guard off) may run without a budget.
pub fn capture_v2_storage_budget(
    guard_enabled: bool,
    raw: Option<&str>,
) -> Result<Option<u64>, String> {
    let parsed = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<u64>()
                .ok()
                .filter(|bytes| *bytes > 0)
                .ok_or_else(|| {
                    format!("CAPTURE_V2_MAX_BYTES must be a positive byte count, got {value:?}")
                })
        })
        .transpose()?;
    if guard_enabled && parsed.is_none() {
        return Err(
            "CAPTURE_V2_MAX_BYTES is required on the production capture HDD: set an explicit \
             Capture V2 storage budget before recording is activated"
                .into(),
        );
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    #[test]
    fn production_capture_v2_needs_an_explicit_storage_budget() {
        assert!(super::capture_v2_storage_budget(true, None).is_err());
        assert!(super::capture_v2_storage_budget(true, Some("")).is_err());
        assert!(super::capture_v2_storage_budget(true, Some("0")).is_err());
        assert!(super::capture_v2_storage_budget(true, Some("lots")).is_err());
        assert_eq!(
            super::capture_v2_storage_budget(true, Some("500000000000")).unwrap(),
            Some(500_000_000_000)
        );
        assert_eq!(super::capture_v2_storage_budget(false, None).unwrap(), None);
        assert!(super::capture_v2_storage_budget(false, Some("-1")).is_err());
    }

    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mountinfo(point: &str) -> String {
        format!("36 35 8:1 /market_capture {point} rw - ext4 /dev/sda1 rw\n")
    }

    #[test]
    fn guard_rejects_a_missing_directory_and_does_not_invent_one() {
        let missing = std::env::temp_dir().join(format!("clob-missing-{}", uuid::Uuid::new_v4()));
        let err = evaluate(GuardFacts {
            data_dir: &missing,
            guard_enabled: true,
            directory_exists: false,
            mountinfo: &mountinfo(CONTAINER_DATA_DIR),
            marker_readable: false,
            fstype: Some("ext4"),
            uuid: Some(PRODUCTION_DISK_UUID),
            expected_uuid: Some(PRODUCTION_DISK_UUID),
        })
        .unwrap_err();
        assert!(err.contains("unavailable"));
        assert!(!missing.exists());
    }

    #[test]
    fn guard_rejects_ssd_path_without_a_mount_or_marker() {
        let dir = std::env::temp_dir().join(format!("clob-ssd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = require_data_dir_from(
            Some(dir.to_str().unwrap()),
            true,
            "36 35 8:1 / / rw - ext4 /dev/nvme0n1p5 rw\n",
        )
        .unwrap_err();
        assert!(
            err.contains("mount point") || err.contains("marker") || err.contains("filesystem")
        );
        assert!(!dir.join(MARKER_NAME).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guard_accepts_only_ext4_with_the_production_uuid_and_marker() {
        let dir = std::env::temp_dir().join(format!("clob-ok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(MARKER_NAME);
        std::fs::write(&marker, b"host\n").unwrap();
        let info = mountinfo(dir.to_str().unwrap());
        evaluate(GuardFacts {
            data_dir: &dir,
            guard_enabled: true,
            directory_exists: true,
            mountinfo: &info,
            marker_readable: true,
            fstype: Some("ext4"),
            uuid: Some(PRODUCTION_DISK_UUID),
            expected_uuid: Some(PRODUCTION_DISK_UUID),
        })
        .unwrap();
        let wrong = evaluate(GuardFacts {
            data_dir: &dir,
            guard_enabled: true,
            directory_exists: true,
            mountinfo: &info,
            marker_readable: true,
            fstype: Some("ext4"),
            uuid: Some("00000000-0000-0000-0000-000000000000"),
            expected_uuid: Some(PRODUCTION_DISK_UUID),
        })
        .unwrap_err();
        assert!(wrong.contains("uuid"));
        let not_ext4 = evaluate(GuardFacts {
            data_dir: &dir,
            guard_enabled: true,
            directory_exists: true,
            mountinfo: &info,
            marker_readable: true,
            fstype: Some("ntfs"),
            uuid: Some(PRODUCTION_DISK_UUID),
            expected_uuid: Some(PRODUCTION_DISK_UUID),
        })
        .unwrap_err();
        assert!(not_ext4.contains("ext4"));
        std::fs::remove_file(&marker).unwrap();
        let missing_marker = evaluate(GuardFacts {
            data_dir: &dir,
            guard_enabled: true,
            directory_exists: true,
            mountinfo: &info,
            marker_readable: false,
            fstype: Some("ext4"),
            uuid: Some(PRODUCTION_DISK_UUID),
            expected_uuid: Some(PRODUCTION_DISK_UUID),
        })
        .unwrap_err();
        assert!(missing_marker.contains("marker"));
        assert!(!dir.join(MARKER_NAME).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unguarded_directory_still_must_be_explicit() {
        let err = require_data_dir_from(None, false, "").unwrap_err();
        assert!(err.contains("CLOB_CAPTURE_DATA_DIR"));
        let dir = std::env::temp_dir().join(format!("clob-local-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let resolved = require_data_dir_from(Some(dir.to_str().unwrap()), false, "").unwrap();
        assert_eq!(resolved, dir);
        assert!(!dir.join(MARKER_NAME).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uuid_link_must_name_the_mounted_device() {
        assert!(uuid_source_matches("../../sda1", PRODUCTION_DISK_SOURCE));
        assert!(!uuid_source_matches(
            "../../nvme0n1p5",
            PRODUCTION_DISK_SOURCE
        ));
        assert!(!uuid_source_matches("../../sdc1", PRODUCTION_DISK_SOURCE));
        assert!(!uuid_source_matches("", PRODUCTION_DISK_SOURCE));
    }

    #[test]
    fn a_second_check_sees_a_removed_mount_and_a_read_only_directory() {
        let dir = std::env::temp_dir().join(format!("clob-recheck-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(MARKER_NAME);
        std::fs::write(&marker, b"host\n").unwrap();
        let info = mountinfo(dir.to_str().unwrap());
        evaluate(GuardFacts {
            data_dir: &dir,
            guard_enabled: true,
            directory_exists: true,
            mountinfo: &info,
            marker_readable: true,
            fstype: Some("ext4"),
            uuid: Some(PRODUCTION_DISK_UUID),
            expected_uuid: Some(PRODUCTION_DISK_UUID),
        })
        .unwrap();
        let removed = evaluate(GuardFacts {
            data_dir: &dir,
            guard_enabled: true,
            directory_exists: true,
            mountinfo: "36 35 8:1 / / rw - ext4 /dev/nvme0n1p5 rw\n",
            marker_readable: true,
            fstype: Some("ext4"),
            uuid: Some(PRODUCTION_DISK_UUID),
            expected_uuid: Some(PRODUCTION_DISK_UUID),
        })
        .unwrap_err();
        assert!(removed.contains("mount point"));
        probe_writable(&dir).unwrap();
        assert!(!dir
            .join(format!(".pommarket_write_probe-{}", std::process::id()))
            .exists());
        if unsafe { libc::geteuid() } != 0 {
            let readonly = std::env::temp_dir().join(format!("clob-ro-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&readonly).unwrap();
            std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o555)).unwrap();
            let err = probe_writable(&readonly).unwrap_err();
            assert!(err.contains("not writable"));
            assert!(std::fs::read_dir(&readonly).unwrap().next().is_none());
            std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::remove_dir_all(readonly);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn capture_process_checks_the_disk_on_every_start() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/bin/clob_capture.rs"
        ))
        .unwrap();
        // Capture V2 is the only recorder: the HDD guard runs before the V2 socket starts.
        let resolve = source.find("resolve_capture_dir(None)").expect("guard");
        let recorder = source.find("run_capture_v2(cache, cfg)").expect("socket");
        assert!(resolve < recorder);
        assert!(
            !source.contains("run_drive("),
            "the V1 recorder loop is back"
        );
        let compose = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../docker-compose.capture.yml"
        ))
        .unwrap();
        assert!(compose.contains("restart: \"no\""));
        assert!(compose.contains(&format!("CLOB_CAPTURE_DATA_DIR: {CONTAINER_DATA_DIR}")));
        assert!(compose.contains(&format!("source: {PRODUCTION_HOST_DATA_DIR}")));
        assert!(compose.contains(PRODUCTION_HOST_MOUNT));
        assert!(compose.contains(&format!("target: {CONTAINER_DATA_DIR}")));
        assert!(!compose.contains("BACKTEST_CACHE_DIR"));
        assert!(!compose.contains("/data/clob-capture"));
        assert!(!compose.contains("5320da06-3690-40f7-9731-205db7e129d1"));
    }

    #[test]
    fn catalog_read_only_env_toggle() {
        std::env::remove_var("CLOB_CAPTURE_CATALOG_READ_ONLY");
        assert!(!catalog_read_only());
        std::env::set_var("CLOB_CAPTURE_CATALOG_READ_ONLY", "1");
        assert!(catalog_read_only());
        std::env::remove_var("CLOB_CAPTURE_CATALOG_READ_ONLY");
    }

    #[test]
    fn rejects_backtest_dir_collision() {
        let dir = std::env::temp_dir().join(format!("clob-bt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("BACKTEST_CACHE_DIR", dir.to_string_lossy().to_string());
        let err = reject_backtest_collision(&dir).unwrap_err();
        assert!(err.contains("BACKTEST_CACHE_DIR"));
        std::env::remove_var("BACKTEST_CACHE_DIR");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn api_catalog_mount_in_prod_compose_is_read_only() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        let prod = std::fs::read_to_string(format!("{root}/docker-compose.prod.yml")).unwrap();
        assert!(prod.contains("CLOB_CAPTURE_CATALOG_READ_ONLY: \"1\""));
        assert!(prod.contains("CLOB_CAPTURE_MOUNT_GUARD: \"1\""));
        assert!(prod.contains("read_only: true"));
        assert!(prod.contains("create_host_path: false"));
        assert!(prod.contains("target: /data/market_capture"));
        assert!(!prod.contains("clob-capture:"));
    }

    #[test]
    fn production_compose_keeps_capture_off_the_trading_stack() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        let prod = std::fs::read_to_string(format!("{root}/docker-compose.prod.yml")).unwrap();
        let capture =
            std::fs::read_to_string(format!("{root}/docker-compose.capture.yml")).unwrap();
        assert!(!prod.contains("clob-capture:"));
        assert!(!prod.contains("pom-clob-capture"));
        assert!(prod.contains("command: [\"pom-api\"]"));
        assert!(prod.contains("command: [\"pom-worker\"]"));
        assert!(capture.contains("command: [\"pom-clob-capture\"]"));
        // Capture V2 is the only recorder: there is no recorder switch and no V1
        // archive collector service.
        assert!(!capture.contains("CAPTURE_RECORDER"));
        for retired in ["\"rtds\"", "\"data-api\"", "\"polygon\""] {
            assert!(
                !capture.contains(retired),
                "retired V1 collector {retired} is still defined"
            );
        }
        assert!(capture.contains("CLOB_CAPTURE_MOUNT_GUARD: \"1\""));
        assert!(!capture.contains("pom-api"));
        assert!(!capture.contains("pom-worker"));
        assert!(!capture.contains("depends_on"));
        assert!(capture.contains("user: \"65534:65534\""));
        assert!(capture.contains("restart: \"no\""));
        assert!(capture.contains("create_host_path: false"));
        assert!(capture.contains("CLOB_CAPTURE_MOUNT_GUARD: \"1\""));
        assert!(capture.contains("CLOB_CAPTURE_DISK_UUID: 2074496e-f50e-431a-a74d-1abe609ee656"));
        assert!(capture.contains("source: /dev/disk/by-uuid"));
        assert!(capture.contains("read_only: true"));
        assert!(capture.contains("external: true"));
    }
}
