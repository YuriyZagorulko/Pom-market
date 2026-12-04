//! Host HDD preflight (fail-closed; no directory creation).

use std::path::Path;
use std::process::Command;

use crate::clob_capture::MARKER_NAME;

#[derive(Clone, Debug, serde::Serialize)]
pub struct HddStatus {
    pub ok: bool,
    pub stage: Option<String>,
    pub error: Option<String>,
}

pub fn check_host_hdd(
    disk_uuid: &str,
    host_mount: &Path,
    host_data: &Path,
    disk_source: Option<&str>,
    script: Option<&Path>,
) -> HddStatus {
    if let Some(script) = script {
        if script.is_file() {
            let output = Command::new(script).output();
            match output {
                Ok(out) if out.status.success() => {
                    return HddStatus {
                        ok: true,
                        stage: None,
                        error: None,
                    };
                }
                Ok(out) => {
                    let err = String::from_utf8_lossy(&out.stderr);
                    return HddStatus {
                        ok: false,
                        stage: Some("hdd_preflight".into()),
                        error: Some(err.trim().to_string()),
                    };
                }
                Err(err) => {
                    return HddStatus {
                        ok: false,
                        stage: Some("hdd_preflight".into()),
                        error: Some(err.to_string()),
                    };
                }
            }
        }
    }
    check_findmnt(disk_uuid, host_mount, host_data, disk_source)
}

fn check_findmnt(
    disk_uuid: &str,
    host_mount: &Path,
    host_data: &Path,
    disk_source: Option<&str>,
) -> HddStatus {
    let mount = host_mount.to_string_lossy();
    let out = Command::new("findmnt")
        .args(["-n", "-o", "UUID,FSTYPE,SOURCE,TARGET", "--target"])
        .arg(&*mount)
        .output();
    let Ok(output) = out else {
        return fail("hdd_preflight", "findmnt is unavailable");
    };
    if !output.status.success() {
        return fail("hdd_preflight", &format!("mount is not available: {mount}"));
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let mut parts = line.split_whitespace();
    let seen_uuid = parts.next().unwrap_or("");
    let fstype = parts.next().unwrap_or("");
    let source = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if !seen_uuid.eq_ignore_ascii_case(disk_uuid) {
        return fail(
            "hdd_preflight",
            &format!("uuid is {seen_uuid}, expected {disk_uuid}"),
        );
    }
    if fstype != "ext4" {
        return fail(
            "hdd_preflight",
            &format!("filesystem is {fstype}, expected ext4"),
        );
    }
    if let Some(expected) = disk_source {
        if source != expected {
            return fail(
                "hdd_preflight",
                &format!("source is {source}, expected {expected}"),
            );
        }
    }
    if target != mount {
        return fail(
            "hdd_preflight",
            &format!("target is {target}, expected {mount}"),
        );
    }
    if !host_data.is_dir() {
        return fail(
            "hdd_preflight",
            &format!("capture directory missing: {}", host_data.display()),
        );
    }
    let marker = host_data.join(MARKER_NAME);
    if !marker.is_file() {
        return fail(
            "hdd_preflight",
            &format!("marker missing: {}", marker.display()),
        );
    }
    let data = host_data.to_string_lossy();
    let data_out = Command::new("findmnt")
        .args(["-n", "-o", "UUID,SOURCE,TARGET", "--target"])
        .arg(&*data)
        .output();
    let Ok(data_output) = data_out else {
        return fail("hdd_preflight", "findmnt data target failed");
    };
    if !data_output.status.success() {
        return fail("hdd_preflight", &format!("{data} is not a mount point"));
    }
    HddStatus {
        ok: true,
        stage: None,
        error: None,
    }
}

fn fail(stage: &str, msg: &str) -> HddStatus {
    HddStatus {
        ok: false,
        stage: Some(stage.into()),
        error: Some(msg.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_marker_fails() {
        let dir = std::env::temp_dir().join(format!("hdd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let status = check_findmnt("00000000-0000-0000-0000-000000000001", &dir, &dir, None);
        assert!(!status.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn script_failure_is_hdd_preflight() {
        let dir = std::env::temp_dir().join(format!("hdd-script-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fail.sh");
        std::fs::write(&script, "#!/bin/sh\necho uuid mismatch >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        let status = check_host_hdd("any", &dir, &dir, None, Some(&script));
        assert!(!status.ok);
        assert_eq!(status.stage.as_deref(), Some("hdd_preflight"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
