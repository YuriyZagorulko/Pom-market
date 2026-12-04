//! Single supervisor process. The lock file stores a PID, and `flock` is released by the
//! kernel when the process dies (including SIGKILL), so a stale PID does not block restart.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use std::os::unix::io::AsRawFd;

#[derive(Debug)]
pub struct SingletonLock {
    file: File,
    path: PathBuf,
}

impl Drop for SingletonLock {
    fn drop(&mut self) {
        let _ = write_pid(&self.file, 0);
        let _ = flock(&self.file, libc::LOCK_UN);
    }
}

pub fn acquire_singleton_lock(path: &Path) -> Result<SingletonLock, String> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|err| format!("open lock {}: {err}", path.display()))?;
    if !flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
        let pid = read_pid(&file);
        return Err(busy_message(path, pid));
    }
    if let Some(pid) = read_pid(&file) {
        if pid != 0
            && pid != std::process::id()
            && pid_alive(pid)
            && process_looks_like_supervisor(pid)
        {
            let _ = flock(&file, libc::LOCK_UN);
            return Err(format!(
                "another capture supervisor instance is running (pid {pid}, lock {})",
                path.display()
            ));
        }
    }
    write_pid(&file, std::process::id())?;
    Ok(SingletonLock {
        file,
        path: path.to_path_buf(),
    })
}

fn busy_message(path: &Path, pid: Option<u32>) -> String {
    match pid {
        Some(pid) if pid != 0 && pid_alive(pid) => format!(
            "another capture supervisor instance is running (pid {pid}, lock {})",
            path.display()
        ),
        Some(pid) if pid != 0 => format!(
            "capture supervisor lock is busy after a stale pid {pid} ({})",
            path.display()
        ),
        _ => format!("capture supervisor lock is busy ({})", path.display()),
    }
}

fn flock(file: &File, flags: i32) -> bool {
    let rc = unsafe { libc::flock(file.as_raw_fd(), flags) };
    rc == 0
}

pub(crate) fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

pub(crate) fn process_looks_like_supervisor(pid: u32) -> bool {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    cmdline_is_supervisor(&String::from_utf8_lossy(&bytes))
}

pub(crate) fn cmdline_is_supervisor(cmdline: &str) -> bool {
    cmdline.contains("pom-capture-supervisor") || cmdline.contains("capture_supervisor")
}

fn read_pid(file: &File) -> Option<u32> {
    let mut file = file.try_clone().ok()?;
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = String::new();
    file.read_to_string(&mut buf).ok()?;
    let pid = buf.trim().parse().ok()?;
    if pid == 0 {
        None
    } else {
        Some(pid)
    }
}

fn write_pid(file: &File, pid: u32) -> Result<(), String> {
    let mut file = file.try_clone().map_err(|err| err.to_string())?;
    file.seek(SeekFrom::Start(0))
        .map_err(|err| err.to_string())?;
    file.set_len(0).map_err(|err| err.to_string())?;
    writeln!(file, "{pid}").map_err(|err| err.to_string())?;
    let _ = file.sync_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn cmdline_marker_detects_supervisor_binary() {
        assert!(cmdline_is_supervisor("pom-capture-supervisor"));
        assert!(cmdline_is_supervisor(
            "/usr/local/bin/pom-capture-supervisor\0"
        ));
        assert!(!cmdline_is_supervisor("/bin/sleep"));
        assert!(!cmdline_is_supervisor(""));
    }

    #[test]
    fn dead_pid_lock_is_replaced() {
        let path = std::env::temp_dir().join(format!(
            "pom-sup-stale-{}-{}.lock",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "999999\n").unwrap();
        let lock = acquire_singleton_lock(&path).expect("stale pid must be reclaimable");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&std::process::id().to_string()), "{text}");
        drop(lock);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn corrupt_lock_file_is_replaced() {
        let path = std::env::temp_dir().join(format!(
            "pom-sup-bad-{}-{}.lock",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "not-a-pid\n").unwrap();
        let lock = acquire_singleton_lock(&path).expect("corrupt lock must be reclaimable");
        drop(lock);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unrelated_live_pid_does_not_block_restart() {
        let path = std::env::temp_dir().join(format!(
            "pom-sup-reuse-{}-{}.lock",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_file(&path);
        let mut sleep = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sleep");
        std::fs::write(&path, format!("{}\n", sleep.id())).unwrap();
        let lock = acquire_singleton_lock(&path)
            .expect("pid reuse of a non-supervisor must not block startup");
        drop(lock);
        let _ = sleep.kill();
        let _ = sleep.wait();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn singleton_lock_child_holder() {
        let Ok(path) = std::env::var("POM_TEST_HOLD_LOCK") else {
            return;
        };
        let lock = acquire_singleton_lock(Path::new(&path)).expect("child holds lock");
        let ready = format!("{path}.ready");
        let mut file = std::fs::File::create(&ready).unwrap();
        writeln!(file, "{}", std::process::id()).unwrap();
        std::thread::sleep(Duration::from_secs(60));
        drop(lock);
    }

    #[test]
    fn live_holder_is_rejected_and_stale_pid_is_reclaimed_after_kill() {
        let dir = std::env::temp_dir().join(format!("pom-sup-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("supervisor.lock");
        let ready = dir.join("supervisor.lock.ready");
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(&exe)
            .arg("singleton_lock_child_holder")
            .env("POM_TEST_HOLD_LOCK", &path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn lock holder");
        let started = Instant::now();
        while !ready.exists() {
            if started.elapsed() > Duration::from_secs(8) {
                let _ = child.kill();
                panic!("child did not acquire the lock");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let err =
            acquire_singleton_lock(&path).expect_err("live holder must block a second supervisor");
        assert!(err.contains("another capture supervisor"), "{err}");
        child.kill().expect("kill holder");
        let _ = child.wait();
        let lock = acquire_singleton_lock(&path)
            .expect("dead holder leaves a stale pid that must be reclaimed");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&std::process::id().to_string()), "{text}");
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
