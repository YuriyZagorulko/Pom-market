//! Storage budget types and a path-ordered planner kept for its tests.
//! The recorder's retention is `compact::retain_within`: it orders parts by ingest
//! sequence and retires a part from the catalog before its seal and parquet go.

use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFile {
    pub path: PathBuf,
    pub bytes: u64,
    pub protected: bool,
    pub sealed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Budget {
    pub max_bytes: u64,
    pub min_free_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pressure {
    pub used_bytes: u64,
    pub over_budget: bool,
    pub free_below_floor: bool,
    pub delete: Vec<PathBuf>,
}

pub fn plan(files: &[StoredFile], budget: &Budget, free_bytes: u64) -> Pressure {
    let used_bytes: u64 = files.iter().map(|file| file.bytes).sum();
    let mut delete = Vec::new();
    let mut running = used_bytes;
    if running > budget.max_bytes {
        let mut candidates: Vec<&StoredFile> = files
            .iter()
            .filter(|file| file.sealed && !file.protected)
            .collect();
        candidates.sort_by(|left, right| left.path.cmp(&right.path));
        for file in candidates {
            if running <= budget.max_bytes {
                break;
            }
            delete.push(file.path.clone());
            running = running.saturating_sub(file.bytes);
        }
    }
    Pressure {
        used_bytes,
        over_budget: used_bytes > budget.max_bytes,
        free_below_floor: free_bytes < budget.min_free_bytes,
        delete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unset_byte_limit_deletes_nothing() {
        let files = vec![StoredFile {
            path: PathBuf::from("part-000001.parquet"),
            bytes: 1_000_000,
            protected: false,
            sealed: true,
        }];
        let pressure = plan(
            &files,
            &Budget {
                max_bytes: u64::MAX,
                min_free_bytes: 0,
            },
            u64::MAX,
        );
        assert!(!pressure.over_budget);
        assert!(pressure.delete.is_empty());
    }

    #[test]
    fn an_active_replay_file_is_not_deleted_even_when_over_budget() {
        let files = vec![
            StoredFile {
                path: PathBuf::from("capture_v2/date=2026-01-01/shard=00/part-000001.parquet"),
                bytes: 80,
                protected: true,
                sealed: true,
            },
            StoredFile {
                path: PathBuf::from("capture_v2/date=2026-01-02/shard=00/part-000001.parquet"),
                bytes: 50,
                protected: false,
                sealed: true,
            },
            StoredFile {
                path: PathBuf::from("capture_v2/date=2026-01-03/shard=00/part-000001.parquet.tmp"),
                bytes: 40,
                protected: false,
                sealed: false,
            },
        ];
        let pressure = plan(
            &files,
            &Budget {
                max_bytes: 100,
                min_free_bytes: 10,
            },
            5,
        );
        assert!(pressure.over_budget);
        assert!(pressure.free_below_floor);
        assert_eq!(pressure.delete.len(), 1);
        assert!(pressure.delete[0].ends_with("date=2026-01-02/shard=00/part-000001.parquet"));
        assert!(pressure.used_bytes == 170);
    }
}
