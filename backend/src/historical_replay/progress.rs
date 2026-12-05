//! Replay job progress persisted in `gdsm_replay_runs.progress` (jsonb).

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

pub const STAGE_QUEUED: &str = "queued";
pub const STAGE_CATALOG: &str = "catalog_validation";
pub const STAGE_PREP: &str = "dataset_preparation";
pub const STAGE_CHUNK_LOAD: &str = "chunk_loading";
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
}

pub fn build_progress(input: &ProgressInput) -> Value {
    let progress_percent = progress_percent(input);
    json!({
        "status": input.status,
        "current_stage": input.current_stage,
        "progress_percent": progress_percent,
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
        "worker_locked_at": input.worker_locked_at.map(|t| t.to_rfc3339()),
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
    }
    merged
}