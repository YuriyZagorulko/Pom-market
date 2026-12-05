//! Hard limits for historical replay jobs (env-configurable).

use serde_json::Value;
use sqlx::PgPool;

#[derive(Clone, Debug)]
pub struct ReplayLimits {
    pub max_events_per_job: usize,
    pub max_markets_per_job: usize,
    pub max_window_ms: i64,
    pub max_concurrent_jobs: usize,
    pub max_wall_clock_secs: u64,
    pub max_batch_steps: usize,
    pub max_tape_cache_runs: usize,
    pub memory_budget_bytes: u64,
    pub max_parquet_batch_rows: usize,
    pub max_merge_fan_in: usize,
    pub max_merge_temp_disk_bytes: u64,
}

impl Default for ReplayLimits {
    fn default() -> Self {
        Self {
            max_events_per_job: 12_000_000,
            max_markets_per_job: 64,
            max_window_ms: 180 * 86_400_000_i64,
            max_concurrent_jobs: 2,
            max_wall_clock_secs: 6 * 3600,
            max_batch_steps: 120,
            max_tape_cache_runs: 2,
            memory_budget_bytes: 512 * 1024 * 1024,
            max_parquet_batch_rows: 4096,
            max_merge_fan_in: 64,
            max_merge_temp_disk_bytes: 16 * 1024 * 1024 * 1024,
        }
    }
}

impl ReplayLimits {
    pub fn from_env() -> Self {
        let d = Self::default();
        Self {
            max_events_per_job: env_usize("GDSM_REPLAY_MAX_EVENTS_PER_JOB", d.max_events_per_job),
            max_markets_per_job: env_usize("GDSM_REPLAY_MAX_MARKETS_PER_JOB", d.max_markets_per_job),
            max_window_ms: env_i64("GDSM_REPLAY_MAX_WINDOW_MS", d.max_window_ms),
            max_concurrent_jobs: env_usize("GDSM_REPLAY_MAX_CONCURRENT_JOBS", d.max_concurrent_jobs),
            max_wall_clock_secs: env_u64("GDSM_REPLAY_MAX_WALL_CLOCK_SECS", d.max_wall_clock_secs),
            max_batch_steps: env_usize("GDSM_REPLAY_MAX_BATCH_STEPS", d.max_batch_steps),
            max_tape_cache_runs: env_usize("GDSM_REPLAY_TAPE_CACHE_RUNS", d.max_tape_cache_runs),
            memory_budget_bytes: env_u64("GDSM_REPLAY_MEMORY_BUDGET_BYTES", d.memory_budget_bytes),
            max_parquet_batch_rows: env_usize(
                "GDSM_REPLAY_PARQUET_BATCH_ROWS",
                d.max_parquet_batch_rows,
            ),
            max_merge_fan_in: env_usize("GDSM_REPLAY_MAX_MERGE_FAN_IN", d.max_merge_fan_in),
            max_merge_temp_disk_bytes: env_u64(
                "GDSM_REPLAY_MAX_MERGE_TEMP_DISK_BYTES",
                d.max_merge_temp_disk_bytes,
            ),
        }
    }

    pub fn per_job_memory_budget(&self) -> u64 {
        self.memory_budget_bytes / self.max_concurrent_jobs.max(1) as u64
    }

    pub fn memory_ok(&self) -> Result<(), String> {
        if let Some(rss) = crate::historical_replay::progress::process_rss_bytes() {
            if rss > self.per_job_memory_budget() {
                return Err(format!(
                    "replay worker RSS {rss} bytes exceeds per-job memory budget {}",
                    self.per_job_memory_budget()
                ));
            }
        }
        Ok(())
    }

    pub fn validate_config(&self, config: &Value) -> Result<(), String> {
        let markets = config
            .get("markets")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        if markets == 0 {
            return Err("select at least one market".into());
        }
        if markets > self.max_markets_per_job {
            return Err(format!(
                "replay exceeds max markets per job ({markets} > {})",
                self.max_markets_per_job
            ));
        }
        let from = config.get("from_ms").and_then(|v| v.as_i64());
        let to = config.get("to_ms").and_then(|v| v.as_i64());
        if let (Some(f), Some(t)) = (from, to) {
            if t > f && t - f > self.max_window_ms {
                return Err(format!(
                    "replay time window exceeds max {} ms",
                    self.max_window_ms
                ));
            }
        }
        if let Some(batch) = config.get("batch_steps").and_then(|v| v.as_u64()) {
            if batch as usize > self.max_batch_steps {
                return Err(format!(
                    "batch_steps exceeds max {}",
                    self.max_batch_steps
                ));
            }
        }
        Ok(())
    }
}

pub async fn count_active_replay_jobs(pool: &PgPool) -> Result<i64, String> {
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gdsm_replay_runs WHERE status IN ('ready', 'running')",
    )
    .fetch_one(pool)
    .await
    .map_err(|err| err.to_string())?;
    Ok(count)
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
        .max(1)
}

fn env_i64(key: &str, default: i64) -> i64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
        .max(1)
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
        .max(60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_too_many_markets() {
        let limits = ReplayLimits {
            max_markets_per_job: 2,
            ..ReplayLimits::default()
        };
        let cfg = json!({"markets": [{}, {}, {}]});
        assert!(limits.validate_config(&cfg).is_err());
    }
}