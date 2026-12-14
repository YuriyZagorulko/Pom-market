use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::db::Tx;
use crate::historical_backtest::{refresh_catalog, Catalog, SegmentEntry};

pub async fn plan_archive_purge(
    tx: &mut Tx<'_>,
    root: &Path,
    catalog: &Catalog,
    condition_id: &str,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> Result<Value, String> {
    let capturing: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_segments WHERE condition_id = $1 AND status = 'capturing'",
    )
    .bind(condition_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    if capturing > 0 {
        return Err("capture is still writing segments for this market".into());
    }
    let plan = build_plan(root, catalog, condition_id, from_ms, to_ms)?;
    Ok(plan)
}

pub async fn execute_archive_purge(
    tx: &mut Tx<'_>,
    root: &Path,
    catalog: &Catalog,
    condition_id: &str,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> Result<Value, String> {
    crate::clob_capture::resolve_capture_dir(Some(root))?;
    let mut plan = build_plan(root, catalog, condition_id, from_ms, to_ms)?;
    let blocked = plan["blocked"].as_array().cloned().unwrap_or_default();
    if !blocked.is_empty() {
        return Err(blocked
            .iter()
            .filter_map(|row| row.as_str())
            .collect::<Vec<_>>()
            .join("; "));
    }
    let paths: Vec<String> = plan["files"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("path").and_then(|v| v.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if paths.is_empty() {
        return Ok(json!({ "deleted": 0, "note": "nothing matched" }));
    }
    let v2_root = root.join("v2");
    let mut deleted = 0_u64;
    let mut bytes = 0_u64;
    let mut removed: Vec<String> = Vec::new();
    let mut removed_in_v2: Vec<String> = Vec::new();
    for relative in &paths {
        let parquet = root.join(relative);
        for path in [parquet.clone(), manifest_for(&parquet), seal_for(&parquet)] {
            if !path.is_file() {
                continue;
            }
            let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            fs::remove_file(&path)
                .map_err(|err| format!("failed to remove {}: {err}", path.display()))?;
            bytes = bytes.saturating_add(size);
            deleted += 1;
        }
        if let Some(inside) = relative.strip_prefix("v2/") {
            removed_in_v2.push(inside.to_string());
        }
        removed.push(relative.clone());
    }
    sqlx::query(
        "UPDATE clob_capture_segments SET status = 'deleted', detail = 'purged' WHERE condition_id = $1 AND path = ANY($2)",
    )
    .bind(condition_id)
    .bind(&paths)
    .execute(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    sqlx::query("DELETE FROM clob_capture_segments WHERE condition_id = $1 AND path = ANY($2)")
        .bind(condition_id)
        .bind(&paths)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    match refresh_catalog(root) {
        Ok(_) => {}
        Err(err) => {
            return Err(format!("catalog refresh failed after delete: {err}"));
        }
    }
    // Drop the deleted parts from the published V2 catalog as well: a catalog row whose
    // part is gone would make every V2 read retry and fail. Removing the row is the
    // V2-native operation; no V1 index is restored.
    if !removed_in_v2.is_empty() {
        capture_v2::catalog::publish_removal(&v2_root, &removed_in_v2)
            .map_err(|err| format!("V2 catalog removal failed after delete: {err}"))?;
    }
    plan["applied"] = json!(true);
    plan["deleted_files"] = json!(deleted);
    plan["freed_bytes"] = json!(bytes);
    plan["removed_paths"] = json!(removed);
    Ok(plan)
}

fn build_plan(
    root: &Path,
    catalog: &Catalog,
    condition_id: &str,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> Result<Value, String> {
    let mut blocked = Vec::new();
    let mut files = Vec::new();
    let mut segment_count = 0_u64;
    let mut event_rows = 0_u64;
    let mut planned_bytes = 0_u64;
    let sanitized = sanitize_condition(condition_id);
    let needle = format!("condition={sanitized}");
    for (relative, segment) in &catalog.segments {
        if !segment.manifest_ok || !segment.confirmed {
            continue;
        }
        if !segment.covers_condition(condition_id, &needle) {
            continue;
        }
        if !segment.exclusive_condition(condition_id) {
            blocked.push(format!("{relative} contains multiple markets"));
            continue;
        }
        if !range_overlaps(segment.data_start_ms, segment.data_end_ms, from_ms, to_ms) {
            continue;
        }
        let parquet = root.join(relative);
        if !parquet.starts_with(root) {
            blocked.push(format!("{relative} escapes capture root"));
            continue;
        }
        segment_count += 1;
        event_rows += segment.rows;
        planned_bytes += segment.bytes;
        files.push(json!({
            "path": relative,
            "bytes": segment.bytes,
            "rows": segment.rows,
            "gaps": segment.gaps,
            "start_ms": segment.data_start_ms,
            "end_ms": segment.data_end_ms,
        }));
    }
    Ok(json!({
        "condition_id": condition_id,
        "from_ms": from_ms,
        "to_ms": to_ms,
        "dry_run": true,
        "segment_count": segment_count,
        "event_rows": event_rows,
        "planned_bytes": planned_bytes,
        "files": files,
        "blocked": blocked,
        "note": if blocked.is_empty() { "Preview only until confirm=DELETE is sent with apply=true." } else { "Resolve blocked segments before deleting." },
    }))
}

fn manifest_for(parquet: &Path) -> PathBuf {
    let name = parquet
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("part.parquet");
    let stem = name.trim_end_matches(".parquet");
    parquet.with_file_name(format!("{stem}.manifest.json"))
}

/// Capture V2 seals a part as `<part>.parquet.seal.json`; V1 never used this name, so the
/// helper is harmless for a legacy part.
fn seal_for(parquet: &Path) -> PathBuf {
    crate::clob_capture::v2_seal_path(parquet)
}

fn sanitize_condition(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn range_overlaps(
    start: Option<i64>,
    end: Option<i64>,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
) -> bool {
    if from_ms.is_none() && to_ms.is_none() {
        return true;
    }
    let (Some(start), Some(end)) = (start, end) else {
        return from_ms.is_none() && to_ms.is_none();
    };
    let from = from_ms.unwrap_or(i64::MIN);
    let to = to_ms.unwrap_or(i64::MAX);
    start <= to && end >= from
}

trait SegmentPurge {
    fn covers_condition(&self, condition_id: &str, path_needle: &str) -> bool;
    fn exclusive_condition(&self, condition_id: &str) -> bool;
}

impl SegmentPurge for SegmentEntry {
    fn covers_condition(&self, condition_id: &str, path_needle: &str) -> bool {
        if self.path.contains(path_needle) {
            return true;
        }
        self.contributions
            .iter()
            .any(|row| row.condition_id == condition_id)
    }

    fn exclusive_condition(&self, condition_id: &str) -> bool {
        let ids: BTreeSet<String> = self
            .contributions
            .iter()
            .map(|row| row.condition_id.clone())
            .filter(|id| !id.is_empty())
            .collect();
        if ids.is_empty() {
            return self
                .path
                .contains(&format!("condition={}", sanitize_condition(condition_id)));
        }
        ids.len() == 1 && ids.contains(condition_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_window() {
        assert!(range_overlaps(Some(10), Some(20), Some(15), Some(25)));
        assert!(!range_overlaps(Some(10), Some(20), Some(25), Some(30)));
    }
}
