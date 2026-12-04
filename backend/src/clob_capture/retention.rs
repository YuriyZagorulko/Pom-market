//! Crash-recoverable retention for one Parquet segment. Capture files in `capturing`
//! are left untouched. A repack keeps every row at or after the cutoff.

use std::fs;
use std::path::{Path, PathBuf};

use super::parquet::{load_part, store_part, PartRow};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAction {
    Delete,
    Repack { cutoff_ms: i64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileEffect {
    Skipped {
        reason: &'static str,
    },
    Deleted {
        bytes: u64,
        resumed: bool,
    },
    Repacked {
        bytes: u64,
        rows: u64,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        sha256: String,
        resumed: bool,
    },
}

pub fn execute(
    path: &Path,
    status: &str,
    action: FileAction,
    free_bytes: u64,
    free_floor: u64,
) -> Result<FileEffect, String> {
    if status == "capturing" {
        return Ok(FileEffect::Skipped {
            reason: "segment is still capturing",
        });
    }
    if let Some(effect) = resume(path)? {
        return Ok(effect);
    }
    if !path.exists() {
        return Ok(FileEffect::Deleted {
            bytes: 0,
            resumed: true,
        });
    }
    match action {
        FileAction::Delete => delete_file(path),
        FileAction::Repack { cutoff_ms } => {
            if free_bytes < free_floor {
                return Ok(FileEffect::Skipped {
                    reason: "free space is below the floor, repack needs a second file",
                });
            }
            repack_file(path, cutoff_ms)
        }
    }
}

fn delete_file(path: &Path) -> Result<FileEffect, String> {
    let bytes = fs::metadata(path).map_err(|err| err.to_string())?.len();
    write_journal(path, &format!("deleting {bytes}"))?;
    let retiring = retiring_path(path);
    durable_rename(path, &retiring)?;
    durable_remove(&retiring)?;
    let _ = durable_remove(&journal(path));
    Ok(FileEffect::Deleted {
        bytes,
        resumed: false,
    })
}

fn repack_file(path: &Path, cutoff_ms: i64) -> Result<FileEffect, String> {
    let rows = load_part(path)?;
    let kept: Vec<PartRow> = rows
        .into_iter()
        .filter(|row| {
            row.row
                .exchange_ts_ms
                .map(|ts| ts >= cutoff_ms)
                .unwrap_or(true)
        })
        .collect();
    if kept.is_empty() {
        return delete_file(path);
    }
    let next = next_path(path);
    let (sha, bytes) = store_part(&next, &kept)?;
    write_journal(path, "repack-written")?;
    swap_in(path)?;
    let start_ms = kept.iter().find_map(|row| row.row.exchange_ts_ms);
    let end_ms = kept.iter().rev().find_map(|row| row.row.exchange_ts_ms);
    Ok(FileEffect::Repacked {
        bytes,
        rows: kept.len() as u64,
        start_ms,
        end_ms,
        sha256: sha,
        resumed: false,
    })
}

fn resume(path: &Path) -> Result<Option<FileEffect>, String> {
    let retiring = retiring_path(path);
    if retiring.exists() {
        let bytes = fs::metadata(&retiring)
            .map_err(|err| err.to_string())?
            .len();
        durable_remove(&retiring)?;
        let _ = durable_remove(&journal(path));
        return Ok(Some(FileEffect::Deleted {
            bytes,
            resumed: true,
        }));
    }
    let stage = fs::read_to_string(journal(path)).unwrap_or_default();
    if let Some(bytes) = deleting_bytes(&stage) {
        if !path.exists() {
            let _ = durable_remove(&journal(path));
            return Ok(Some(FileEffect::Deleted {
                bytes,
                resumed: true,
            }));
        }
    }
    if stage.trim() == "repack-written" || stage.trim() == "repack-swapped" {
        swap_in(path)?;
    }
    Ok(None)
}

fn swap_in(path: &Path) -> Result<(), String> {
    let next = next_path(path);
    let old = old_path(path);
    if next.exists() && path.exists() {
        durable_rename(path, &old)?;
        write_journal(path, "repack-swapped")?;
    }
    if next.exists() && !path.exists() {
        durable_rename(&next, path)?;
    }
    let _ = durable_remove(&old);
    let _ = durable_remove(&journal(path));
    Ok(())
}

fn write_journal(path: &Path, text: &str) -> Result<(), String> {
    let journal = journal(path);
    fs::write(&journal, text).map_err(|err| err.to_string())?;
    fs::File::open(&journal)
        .and_then(|file| file.sync_all())
        .map_err(|err| err.to_string())?;
    crate::clob_capture::parquet::sync_parent(&journal)
}

fn durable_rename(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to).map_err(|err| err.to_string())?;
    crate::clob_capture::parquet::sync_parent(to)
}

fn durable_remove(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    fs::remove_file(path).map_err(|err| err.to_string())?;
    crate::clob_capture::parquet::sync_parent(path)
}

fn deleting_bytes(stage: &str) -> Option<u64> {
    let stage = stage.trim();
    let mut parts = stage.split_whitespace();
    if parts.next() != Some("deleting") {
        return None;
    }
    Some(
        parts
            .next()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
    )
}

fn journal(path: &Path) -> PathBuf {
    path.with_extension("journal")
}
fn next_path(path: &Path) -> PathBuf {
    path.with_extension("next")
}
fn old_path(path: &Path) -> PathBuf {
    path.with_extension("old")
}
fn retiring_path(path: &Path) -> PathBuf {
    path.with_extension("deleting")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob_capture::logic::CapturedRow;
    use crate::clob_capture::parquet::{store_part, PartRow};

    fn row(ts: i64, token: &str) -> PartRow {
        PartRow {
            ordinal: ts,
            received_at_us: ts,
            session_id: "s".into(),
            row: CapturedRow {
                event_kind: "last_trade_price".into(),
                exchange_ts_ms: Some(ts),
                condition_id: Some("0xabc".into()),
                token_id: Some(token.into()),
                price_raw: Some("0.40".into()),
                size_raw: Some("2".into()),
                side: Some("BUY".into()),
                source_hash: Some("h".into()),
                best_bid_raw: None,
                best_ask_raw: None,
                bids_json: None,
                asks_json: None,
                tick_size_raw: None,
                detail_raw: None,
                raw_payload: "{}".into(),
            },
        }
    }

    fn sample(dir: &Path) -> PathBuf {
        let path = dir.join("part.parquet");
        store_part(
            &path,
            &[row(1_000, "yes"), row(50_000, "yes"), row(90_000, "yes")],
        )
        .unwrap();
        path
    }

    #[test]
    fn capturing_and_low_space_do_not_touch_the_file() {
        let dir = std::env::temp_dir().join(format!("retain-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = sample(&dir);
        let before = std::fs::read(&path).unwrap();
        let skipped = execute(&path, "capturing", FileAction::Delete, 0, 0).unwrap();
        assert!(matches!(skipped, FileEffect::Skipped { .. }));
        let held = execute(
            &path,
            "complete",
            FileAction::Repack { cutoff_ms: 10_000 },
            10,
            100,
        )
        .unwrap();
        assert!(matches!(held, FileEffect::Skipped { reason } if reason.contains("floor")));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn repack_keeps_the_boundary_and_delete_survives_a_crash() {
        let dir = std::env::temp_dir().join(format!("retain-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = sample(&dir);
        let effect = execute(
            &path,
            "complete",
            FileAction::Repack { cutoff_ms: 50_000 },
            10_000,
            100,
        )
        .unwrap();
        let FileEffect::Repacked { rows, start_ms, .. } = effect else {
            panic!("repack")
        };
        assert_eq!(rows, 2);
        assert_eq!(start_ms, Some(50_000));
        let loaded = load_part(&path).unwrap();
        assert!(loaded
            .iter()
            .all(|row| row.row.exchange_ts_ms.unwrap() >= 50_000));
        let size = std::fs::metadata(&path).unwrap().len();
        std::fs::rename(&path, retiring_path(&path)).unwrap();
        std::fs::write(journal(&path), "deleting").unwrap();
        let resumed = execute(&path, "complete", FileAction::Delete, 10_000, 100).unwrap();
        assert_eq!(
            resumed,
            FileEffect::Deleted {
                bytes: size,
                resumed: true
            }
        );
        let again = execute(&path, "complete", FileAction::Delete, 10_000, 100).unwrap();
        assert_eq!(
            again,
            FileEffect::Deleted {
                bytes: 0,
                resumed: true
            }
        );
        assert!(!path.exists());
        assert!(!retiring_path(&path).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn kept_times(path: &Path) -> Vec<i64> {
        load_part(path)
            .unwrap()
            .iter()
            .filter_map(|row| row.row.exchange_ts_ms)
            .collect()
    }

    #[test]
    fn repack_crash_stages_keep_a_readable_file_and_do_not_drop_the_boundary() {
        let stages = [
            "before-journal",
            "written-both",
            "swapped-journal",
            "renamed-before-journal",
        ];
        for stage in stages {
            let dir =
                std::env::temp_dir().join(format!("retain-crash-{stage}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = sample(&dir);
            let original = std::fs::read(&path).unwrap();
            let filtered = {
                let rows = load_part(&path).unwrap();
                let kept: Vec<_> = rows
                    .into_iter()
                    .filter(|row| row.row.exchange_ts_ms.unwrap() >= 50_000)
                    .collect();
                let next = next_path(&path);
                store_part(&next, &kept).unwrap();
                next
            };
            match stage {
                "before-journal" => {
                    std::fs::remove_file(&filtered).unwrap();
                }
                "written-both" => {
                    std::fs::write(journal(&path), "repack-written").unwrap();
                }
                "swapped-journal" => {
                    std::fs::rename(&path, old_path(&path)).unwrap();
                    std::fs::write(journal(&path), "repack-swapped").unwrap();
                }
                "renamed-before-journal" => {
                    std::fs::rename(&path, old_path(&path)).unwrap();
                    std::fs::write(journal(&path), "repack-written").unwrap();
                }
                _ => unreachable!(),
            }
            let effect = execute(
                &path,
                "complete",
                FileAction::Repack { cutoff_ms: 50_000 },
                10_000,
                100,
            )
            .unwrap();
            assert!(path.exists(), "{stage}");
            let times = kept_times(&path);
            assert!(times.iter().all(|ts| *ts >= 50_000), "{stage} {times:?}");
            assert!(times.contains(&50_000), "{stage}");
            assert!(
                !next_path(&path).exists() && !old_path(&path).exists() && !journal(&path).exists(),
                "{stage}"
            );
            if stage == "before-journal" {
                assert_ne!(std::fs::read(&path).unwrap(), original);
            }
            let _ = effect;
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn parallel_repack_and_delete_leave_one_readable_result() {
        let dir = std::env::temp_dir().join(format!("retain-parallel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = sample(&dir);
        let reader = std::fs::File::open(&path).unwrap();
        std::thread::scope(|scope| {
            let left = scope.spawn(|| {
                execute(
                    &path,
                    "complete",
                    FileAction::Repack { cutoff_ms: 50_000 },
                    10_000,
                    100,
                )
            });
            let right = scope.spawn(|| {
                execute(
                    &path,
                    "complete",
                    FileAction::Repack { cutoff_ms: 50_000 },
                    10_000,
                    100,
                )
            });
            let _ = left.join().unwrap();
            let _ = right.join().unwrap();
        });
        assert!(path.exists());
        let times = kept_times(&path);
        assert!(
            times.iter().all(|ts| *ts >= 50_000) && times.contains(&50_000),
            "{times:?}"
        );
        let _ = reader;
        std::thread::scope(|scope| {
            let left = scope.spawn(|| execute(&path, "complete", FileAction::Delete, 10_000, 100));
            let right = scope.spawn(|| execute(&path, "complete", FileAction::Delete, 10_000, 100));
            let left = left.join().unwrap();
            let right = right.join().unwrap();
            assert!(left.is_ok() || right.is_ok());
        });
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
