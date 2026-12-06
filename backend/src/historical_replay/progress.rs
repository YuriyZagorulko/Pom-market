//! Replay job progress persisted in `gdsm_replay_runs.progress` (jsonb).

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

pub const STAGE_QUEUED: &str = "queued";
pub const STAGE_CLAIMING: &str = "claiming";
pub const STAGE_CATALOG: &str = "catalog_validation";
pub const STAGE_TAPE_SCAN: &str = "tape_metrics_scan";
pub const STAGE_PREP: &str = "dataset_preparation";
pub const STAGE_CHUNK_LOAD: &str = "chunk_loading";
pub const STAGE_ENGINE_INIT: &str = "engine_initialization";
pub const STAGE_HISTORICAL: &str = "historical_processing";
pub const STAGE_GDSM: &str = "gdsm_execution";
pub const STAGE_RESULTS: &str = "results_aggregation";
pub const STAGE_FINALIZE: &str = "finalization";
pub const STAGE_COMPLETED: &str = "completed";
pub const STAGE_FAILED: &str = "failed";

#[derive(Clone, Debug, Default)]
pub struct ProgressInput {
    pub status: String,
    pub current_stage: String,
    pub events_total: Option<u64>,
    pub events_processed: u64,
    pub chunks_total: Option<u64>,
    pub chunks_processed: u64,
    pub total_steps: Option<i64>,
    pub completed_steps: i64,
    pub started_at: Option<DateTime<Utc>>,
    pub elapsed_seconds: Option<u64>,
    pub estimated_remaining_seconds: Option<u64>,
    pub events_per_second: Option<f64>,
    pub memory_used_bytes: Option<u64>,
    pub memory_limit_bytes: Option<u64>,
    pub disk_used_bytes: Option<u64>,
    pub last_checkpoint_at: Option<DateTime<Utc>>,
    pub worker_locked_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    pub partial: bool,
    pub gaps: u64,
    pub last_ts: Option<i64>,
    pub fan_in_segments_total: Option<u64>,
    pub fan_in_segments_merged: Option<u64>,
    pub fan_in_runs_created: Option<u64>,
    pub fan_in_prep_elapsed_seconds: Option<u64>,
    pub fan_in_disk_limit_bytes: Option<u64>,
    pub events_total_is_estimate: bool,
    pub current_operation: Option<String>,
    pub last_progress_at: Option<DateTime<Utc>>,
    pub markets_total: Option<u32>,
    pub markets_completed: Option<u32>,
    pub decisions_evaluated: Option<u64>,
    pub orders_generated: Option<u64>,
    pub orders_filled: Option<u64>,
    pub merges_performed: Option<u64>,
    pub capital_available: Option<String>,
    pub current_market: Option<String>,
    pub current_market_ts: Option<i64>,
    /// Segments whose stored `ok` verdict still matches their size + mtime.
    pub integrity_verified_files: Option<u64>,
    /// Segments with no verdict, or a verdict older than the file's metadata.
    pub integrity_unverified_files: Option<u64>,
    /// Whether the archive has ever been integrity-checked (replay never requires it).
    pub integrity_archive_checked: Option<bool>,
}

pub fn build_progress(input: &ProgressInput) -> Value {
    let progress_percent = progress_percent(input);
    let last_progress_at = input.last_progress_at.unwrap_or_else(Utc::now);
    json!({
        "status": input.status,
        "current_stage": input.current_stage,
        "current_operation": input.current_operation,
        "progress_percent": progress_percent,
        "events_total_is_estimate": input.events_total_is_estimate,
        "events_total": input.events_total,
        "events_processed": input.events_processed,
        "chunks_total": input.chunks_total,
        "chunks_processed": input.chunks_processed,
        "total_steps": input.total_steps,
        "completed_steps": input.completed_steps,
        "started_at": input.started_at.map(|t| t.to_rfc3339()),
        "elapsed_seconds": input.elapsed_seconds,
        "estimated_remaining_seconds": input.estimated_remaining_seconds,
        "events_per_second": input.events_per_second,
        "memory_used_bytes": input.memory_used_bytes,
        "memory_limit_bytes": input.memory_limit_bytes,
        "disk_used_bytes": input.disk_used_bytes,
        "last_checkpoint_at": input.last_checkpoint_at.map(|t| t.to_rfc3339()),
        "last_progress_at": last_progress_at.to_rfc3339(),
        "worker_locked_at": input.worker_locked_at.map(|t| t.to_rfc3339()),
        "markets_total": input.markets_total,
        "markets_completed": input.markets_completed,
        "decisions_evaluated": input.decisions_evaluated,
        "orders_generated": input.orders_generated,
        "orders_filled": input.orders_filled,
        "merges_performed": input.merges_performed,
        "capital_available": input.capital_available,
        "current_market": input.current_market,
        "current_market_ts": input.current_market_ts,
        "integrity_verified_files": input.integrity_verified_files,
        "integrity_unverified_files": input.integrity_unverified_files,
        "integrity_archive_checked": input.integrity_archive_checked,
        "error": input.error,
        "partial": input.partial,
        "gaps": input.gaps,
        "last_ts": input.last_ts,
        // Back-compat fields for older UI/tests
        "events_loaded": input.events_processed,
        "fan_in_prep": fan_in_prep_json(input),
    })
}

fn fan_in_prep_json(input: &ProgressInput) -> Value {
    let Some(total) = input.fan_in_segments_total else {
        return Value::Null;
    };
    json!({
        "segments_total": total,
        "segments_merged": input.fan_in_segments_merged.unwrap_or(0),
        "intermediate_runs_created": input.fan_in_runs_created.unwrap_or(0),
        "elapsed_seconds": input.fan_in_prep_elapsed_seconds,
        "disk_used_bytes": input.disk_used_bytes,
        "disk_limit_bytes": input.fan_in_disk_limit_bytes,
    })
}

pub fn progress_percent(input: &ProgressInput) -> Option<f64> {
    if let (Some(total), done) = (input.total_steps, input.completed_steps) {
        if total > 0 {
            return Some((done as f64 / total as f64).clamp(0.0, 1.0) * 100.0);
        }
    }
    // An event total taken from the catalog index is an estimate: report counts
    // against it, but never present it as a precise completion percentage.
    if input.events_total_is_estimate {
        return None;
    }
    if let (Some(total), done) = (input.events_total, input.events_processed) {
        if total > 0 {
            return Some((done as f64 / total as f64).clamp(0.0, 1.0) * 100.0);
        }
    }
    None
}

pub fn estimate_eta_seconds(
    events_total: Option<u64>,
    events_processed: u64,
    elapsed_seconds: u64,
) -> Option<u64> {
    let total = events_total?;
    if events_processed == 0 || elapsed_seconds == 0 || events_processed >= total {
        return None;
    }
    let rate = events_processed as f64 / elapsed_seconds as f64;
    if rate <= 0.0 {
        return None;
    }
    let remaining = total.saturating_sub(events_processed);
    Some((remaining as f64 / rate).ceil() as u64)
}

pub fn process_rss_bytes() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages = raw.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    let page_size = page_size_bytes();
    Some(pages.saturating_mul(page_size))
}

fn page_size_bytes() -> u64 {
    std::env::var("POM_PAGESIZE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4096)
}

pub fn merge_stored_progress(existing: &Value, built: Value) -> Value {
    let mut merged = built;
    if let Some(obj) = merged.as_object_mut() {
        if obj.get("events_total").and_then(|v| v.as_u64()).is_none() {
            if let Some(v) = existing.get("events_total") {
                obj.insert("events_total".into(), v.clone());
            }
        }
        if obj.get("chunks_total").and_then(|v| v.as_u64()).is_none() {
            if let Some(v) = existing.get("chunks_total") {
                obj.insert("chunks_total".into(), v.clone());
            }
        }
        if obj.get("total_steps").and_then(|v| v.as_i64()).is_none() {
            if let Some(v) = existing.get("total_steps") {
                obj.insert("total_steps".into(), v.clone());
            }
        }
        // Integrity scope counters describe the whole run, not one batch: a later
        // snapshot that does not recompute them must not erase them.
        for key in [
            "integrity_verified_files",
            "integrity_unverified_files",
            "integrity_archive_checked",
        ] {
            let missing = obj.get(key).map(|value| value.is_null()).unwrap_or(true);
            if missing {
                if let Some(value) = existing.get(key) {
                    obj.insert(key.into(), value.clone());
                }
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(stage: &str) -> ProgressInput {
        ProgressInput {
            status: "running".into(),
            current_stage: stage.into(),
            ..ProgressInput::default()
        }
    }

    #[test]
    fn percent_prefers_measured_steps() {
        let mut p = input(STAGE_GDSM);
        p.total_steps = Some(200);
        p.completed_steps = 50;
        p.events_total = Some(1_000);
        p.events_processed = 900;
        assert_eq!(progress_percent(&p), Some(25.0));
    }

    #[test]
    fn percent_never_uses_an_estimate_as_denominator() {
        let mut p = input(STAGE_CATALOG);
        p.events_total = Some(1_000_000);
        p.events_processed = 10;
        p.events_total_is_estimate = true;
        assert_eq!(progress_percent(&p), None);
    }

    #[test]
    fn percent_uses_measured_event_totals_when_available() {
        let mut p = input(STAGE_GDSM);
        p.events_total = Some(1_000);
        p.events_processed = 250;
        assert_eq!(progress_percent(&p), Some(25.0));
    }

    #[test]
    fn percent_is_none_without_a_denominator() {
        assert_eq!(progress_percent(&input(STAGE_PREP)), None);
        let mut zero = input(STAGE_GDSM);
        zero.total_steps = Some(0);
        zero.completed_steps = 0;
        assert_eq!(progress_percent(&zero), None);
    }

    #[test]
    fn eta_requires_a_rate_and_remaining_work() {
        assert_eq!(estimate_eta_seconds(Some(1_000), 0, 10), None);
        assert_eq!(estimate_eta_seconds(Some(1_000), 100, 0), None);
        assert_eq!(estimate_eta_seconds(Some(1_000), 1_000, 10), None);
        assert_eq!(estimate_eta_seconds(None, 100, 10), None);
        assert_eq!(estimate_eta_seconds(Some(1_000), 100, 10), Some(90));
    }

    #[test]
    fn progress_payload_carries_stage_operation_and_estimate_flag() {
        let mut p = input(STAGE_PREP);
        p.current_operation = Some("Merging 22,844 segments".into());
        p.events_total = Some(48_000);
        p.events_total_is_estimate = true;
        p.chunks_total = Some(22_844);
        p.chunks_processed = 1_024;
        let value = build_progress(&p);
        assert_eq!(value["current_stage"], "dataset_preparation");
        assert_eq!(value["current_operation"], "Merging 22,844 segments");
        assert_eq!(value["events_total_is_estimate"], true);
        assert_eq!(value["chunks_total"], 22_844);
        assert_eq!(value["chunks_processed"], 1_024);
        assert_eq!(value["progress_percent"], Value::Null);
        assert!(value["last_progress_at"].as_str().is_some());
    }

    #[test]
    fn progress_payload_exposes_gdsm_counters() {
        let mut p = input(STAGE_GDSM);
        p.decisions_evaluated = Some(42);
        p.orders_filled = Some(7);
        p.merges_performed = Some(3);
        p.capital_available = Some("995.25".into());
        p.current_market = Some("cond-1".into());
        p.current_market_ts = Some(1_700_000_000);
        let value = build_progress(&p);
        assert_eq!(value["decisions_evaluated"], 42);
        assert_eq!(value["orders_filled"], 7);
        assert_eq!(value["merges_performed"], 3);
        assert_eq!(value["capital_available"], "995.25");
        assert_eq!(value["current_market"], "cond-1");
        assert_eq!(value["current_market_ts"], 1_700_000_000i64);
    }

    #[test]
    fn stored_totals_survive_a_snapshot_that_lost_them() {
        let existing = json!({
            "events_total": 48_000,
            "chunks_total": 22_844,
            "total_steps": 86_400,
        });
        let mut next = input(STAGE_GDSM);
        next.events_processed = 10;
        let merged = merge_stored_progress(&existing, build_progress(&next));
        assert_eq!(merged["events_total"], 48_000);
        assert_eq!(merged["chunks_total"], 22_844);
        assert_eq!(merged["total_steps"], 86_400);
        assert_eq!(merged["events_processed"], 10);
    }

    #[test]
    fn stored_integrity_scope_survives_a_snapshot_that_lost_it() {
        let existing = json!({
            "integrity_verified_files": 118,
            "integrity_unverified_files": 2,
            "integrity_archive_checked": true,
        });
        let mut next = input(STAGE_GDSM);
        next.completed_steps = 5;
        let merged = merge_stored_progress(&existing, build_progress(&next));
        assert_eq!(merged["integrity_verified_files"], 118);
        assert_eq!(merged["integrity_unverified_files"], 2);
        assert_eq!(merged["integrity_archive_checked"], true);
    }

    #[test]
    fn fan_in_progress_is_reported_as_a_nested_block() {
        let mut p = input(STAGE_CHUNK_LOAD);
        p.fan_in_segments_total = Some(22_844);
        p.fan_in_segments_merged = Some(12_288);
        p.fan_in_runs_created = Some(192);
        p.fan_in_disk_limit_bytes = Some(16 * 1024 * 1024 * 1024);
        p.disk_used_bytes = Some(1_024);
        let value = build_progress(&p);
        assert_eq!(value["fan_in_prep"]["segments_total"], 22_844);
        assert_eq!(value["fan_in_prep"]["segments_merged"], 12_288);
        assert_eq!(value["fan_in_prep"]["intermediate_runs_created"], 192);
        assert_eq!(value["fan_in_prep"]["disk_used_bytes"], 1_024);
    }
}
