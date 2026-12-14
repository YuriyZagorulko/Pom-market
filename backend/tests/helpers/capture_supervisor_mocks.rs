#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

pub struct MockDocker {
    pub docker_bin: PathBuf,
    pub compose_file: PathBuf,
    pub log: PathBuf,
    pub root: PathBuf,
}

impl MockDocker {
    pub fn with_slow_up(tag: &str, delay_ms: u64) -> Self {
        let mut mock = Self::new(tag);
        let docker_bin = mock.docker_bin.clone();
        let root = mock.root.clone();
        let log = mock.log.clone();
        let delay = delay_ms;
        let mut script = fs::File::create(&docker_bin).unwrap();
        writeln!(
            script,
            r#"#!/bin/sh
LOG="{}"
echo "$@" >> "$LOG"
if echo "$@" | grep -q ' ps -q clob-capture'; then
  if [ -f "{}/container-running" ]; then echo fakeid; fi
  exit 0
fi
if echo "$@" | grep -q 'inspect'; then
  if [ -f "{}/container-running" ]; then echo true; else echo false; fi
  exit 0
fi
if echo "$@" | grep -q ' up '; then
  sleep {}
  touch "{}/container-running"
  exit 0
fi
if echo "$@" | grep -q ' stop '; then
  rm -f "{}/container-running"
  exit 0
fi
exit 0
"#,
            log.display(),
            root.display(),
            root.display(),
            (delay as f64) / 1000.0,
            root.display(),
            root.display()
        )
        .unwrap();
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&docker_bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&docker_bin, perms).unwrap();
        }
        mock
    }

    /// `inspect` / `ps` fail until the failure marker is removed (simulates Docker API blip).
    pub fn with_transient_inspect_failure(tag: &str) -> Self {
        let mut mock = Self::new(tag);
        let fail = mock.root.join("docker-inspect-fail");
        fs::write(&fail, "1").unwrap();
        let docker_bin = mock.docker_bin.clone();
        let root = mock.root.clone();
        let log = mock.log.clone();
        let mut script = fs::File::create(&docker_bin).unwrap();
        writeln!(
            script,
            r#"#!/bin/sh
LOG="{}"
FAIL="{}"
echo "$@" >> "$LOG"
if [ -f "$FAIL" ] && echo "$@" | grep -qE 'inspect| ps '; then
  echo "cannot connect to docker daemon" >&2
  exit 1
fi
if echo "$@" | grep -q ' ps -q clob-capture'; then
  if [ -f "{}/container-running" ]; then echo fakeid; fi
  exit 0
fi
if echo "$@" | grep -q 'inspect'; then
  if [ -f "{}/container-running" ]; then echo true; else echo false; fi
  exit 0
fi
if echo "$@" | grep -q ' up '; then
  rm -f "$FAIL"
  touch "{}/container-running"
  exit 0
fi
if echo "$@" | grep -q ' stop '; then
  rm -f "{}/container-running"
  exit 0
fi
exit 0
"#,
            log.display(),
            fail.display(),
            root.display(),
            root.display(),
            root.display(),
            root.display()
        )
        .unwrap();
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&docker_bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&docker_bin, perms).unwrap();
        }
        mock
    }

    pub fn clear_transient_docker_failure(&self) {
        let _ = fs::remove_file(self.root.join("docker-inspect-fail"));
    }

    pub fn count_compose_up(&self) -> usize {
        self.calls().matches(" up ").count()
    }

    pub fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("cap-sup-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let log = root.join("calls.log");
        fs::write(&log, "").unwrap();
        let docker_bin = root.join("mock-docker");
        let compose_file = root.join("docker-compose.capture.yml");
        fs::write(
            &compose_file,
            "services:\n  clob-capture:\n    image: scratch\n",
        )
        .unwrap();
        let mut script = fs::File::create(&docker_bin).unwrap();
        writeln!(
            script,
            r#"#!/bin/sh
LOG="{}"
echo "$@" >> "$LOG"
if echo "$@" | grep -q ' ps -q clob-capture'; then
  if [ -f "{}/container-running" ]; then
    echo fakeid
    exit 0
  fi
  exit 0
fi
if echo "$@" | grep -q 'inspect'; then
  if [ -f "{}/container-running" ]; then
    echo true
    exit 0
  fi
  echo false
  exit 0
fi
if echo "$@" | grep -q ' up '; then
  touch "{}/container-running"
  exit 0
fi
if echo "$@" | grep -q ' stop '; then
  rm -f "{}/container-running"
  exit 0
fi
exit 0
"#,
            log.display(),
            root.display(),
            root.display(),
            root.display(),
            root.display()
        )
        .unwrap();
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&docker_bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&docker_bin, perms).unwrap();
        }
        Self {
            docker_bin,
            compose_file,
            log,
            root,
        }
    }

    pub fn calls(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    pub fn set_running(&self, running: bool) {
        let marker = self.root.join("container-running");
        if running {
            fs::write(marker, "1").unwrap();
        } else {
            let _ = fs::remove_file(marker);
        }
    }
}

pub fn hdd_script(root: &Path, ok: bool, message: &str) -> PathBuf {
    let script = root.join(format!("hdd-{}.sh", if ok { "ok" } else { "fail" }));
    if ok {
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    } else {
        fs::write(
            &script,
            format!("#!/bin/sh\necho \"{message}\" >&2\nexit 1\n"),
        )
        .unwrap();
    }
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

pub fn wiremock_report(
    desired: &str,
    container: &str,
    hdd_ok: bool,
    error: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "desired": desired,
        "version": 1,
        "container": container,
        "hdd_ok": hdd_ok,
        "error": error,
        "stage": if hdd_ok { serde_json::Value::Null } else { "hdd_preflight".into() },
    })
}

pub async fn reset_supervisor(pool: &sqlx::PgPool) {
    let mut tx = pommarket::db::begin_as(pool, None, "admin")
        .await
        .expect("admin tx");
    sqlx::query(
        "UPDATE clob_capture_settings SET
            supervisor_desired = 'stopped',
            enabled = false,
            supervisor_version = 0,
            supervisor_operation = 'idle',
            supervisor_last_error = NULL,
            supervisor_last_error_stage = NULL,
            supervisor_last_restart_at = NULL
         WHERE id = 1",
    )
    .execute(&mut *tx)
    .await
    .expect("reset supervisor");
    sqlx::query("DELETE FROM historical_data_audit WHERE action LIKE 'recording_%'")
        .execute(&mut *tx)
        .await
        .ok();
    tx.commit().await.expect("commit reset");
}

pub async fn audit_actions(_pool: &sqlx::PgPool) -> Vec<String> {
    let pool =
        pommarket::db::connect(&std::env::var("APP_DATABASE_URL").expect("APP_DATABASE_URL"))
            .await
            .expect("app pool");
    let mut tx = pommarket::db::begin_as(&pool, None, "admin").await.unwrap();
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT action FROM historical_data_audit ORDER BY created_at ASC")
            .fetch_all(&mut *tx)
            .await
            .unwrap_or_default();
    tx.commit().await.ok();
    rows
}

pub fn assert_no_compose_up(calls: &str) {
    assert!(
        !calls.contains(" up "),
        "docker compose up must not run; log: {calls}"
    );
}

pub fn assert_compose_up_exact(calls: &str) {
    assert!(calls.contains("compose"), "expected compose in {calls}");
    assert!(
        calls.contains("pom-market-capture"),
        "expected project name in {calls}"
    );
    assert!(calls.contains("up"), "expected up in {calls}");
    assert!(
        calls.contains("--no-build"),
        "capture up must not build an image: {calls}"
    );
    assert!(
        calls.contains("--pull"),
        "capture up must set pull policy: {calls}"
    );
    assert!(
        calls.contains("never"),
        "capture up must use --pull never: {calls}"
    );
    assert!(
        calls.contains("clob-capture"),
        "expected service in {calls}"
    );
}
