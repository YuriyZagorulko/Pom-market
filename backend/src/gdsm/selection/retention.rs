//! Retention of the detailed GDSM selection journal (2026-12-12).
//!
//! Every worker scan writes one `gdsm_selection_decisions` row per analysed candidate:
//! ~1,950 rows a scan, ~105k rows (~230 MB with indexes) a day at a 900 s scan pause. Nothing
//! read those rows after a few scans, and the table had no retention.
//!
//! This job deletes the **per-candidate detail** older than the retention window
//! (`GDSM_SELECTION_DECISIONS_RETENTION_DAYS`, default 7; `0` turns the job off). Lifecycle rows
//! (`auto_add`, `auto_remove`, `rotation_evaluated`, `rotation_drain_*`, `rotation_executed`,
//! `rotation_refused`, `market_closed_detected`, `market_resolution_valued`, and any action not
//! listed in [`PRUNABLE_ACTIONS`]) and `gdsm_selection_runs` are never deleted here.
//!
//! Safety:
//! * runs in its own worker task, never inside the paper tick or a selection scan;
//! * each batch is one short transaction (`statement_timeout` 15 s, `lock_timeout` 2 s) that
//!   deletes at most `batch_rows` rows, oldest first. It first takes a transaction-scoped
//!   advisory lock with `pg_try_advisory_xact_lock`: a second pruner (an overlapping deploy)
//!   gets `None` at once and ends its pass, so two pruners never wait on each other or touch
//!   the same rows. (`FOR UPDATE SKIP LOCKED` would need UPDATE on the table, which the worker
//!   role does not have and does not need.) Nothing else locks rows older than the window;
//! * the cutoff is fixed for a pass, so a pass is bounded and never reaches rows younger
//!   than the window; a pass also stops after `max_batches`;
//! * it keeps no state: an interrupted batch rolls back, and the next pass starts over from
//!   the oldest remaining row;
//! * selection decision keys contain the run id, so pruning an old row can never let a later
//!   insert of the same key through `ON CONFLICT DO NOTHING`.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::db::begin_as;

pub const RETENTION_DAYS_ENV: &str = "GDSM_SELECTION_DECISIONS_RETENTION_DAYS";
pub const BATCH_ROWS_ENV: &str = "GDSM_SELECTION_DECISIONS_RETENTION_BATCH";
pub const INTERVAL_SECS_ENV: &str = "GDSM_SELECTION_DECISIONS_RETENTION_INTERVAL_SECONDS";

pub const DEFAULT_RETENTION_DAYS: i64 = 7;
pub const MAX_RETENTION_DAYS: i64 = 3_650;
pub const DEFAULT_BATCH_ROWS: i64 = 2_000;
pub const MAX_BATCH_ROWS: i64 = 10_000;
pub const DEFAULT_INTERVAL_SECS: u64 = 600;
pub const MIN_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_MAX_BATCHES: u32 = 250;
pub const DEFAULT_BATCH_PAUSE: Duration = Duration::from_millis(100);

/// Per-candidate detail rows. Everything else is kept.
pub const PRUNABLE_ACTIONS: [&str; 6] = [
    "candidate_evaluated",
    "candidate_not_evaluated",
    "auto_add_skipped",
    "auto_add_revalidate_skipped",
    "auto_remove_skipped",
    "rotation_candidate",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetentionConfig {
    /// `0` disables pruning.
    pub retention_days: i64,
    pub batch_rows: i64,
    pub max_batches: u32,
    pub pause: Duration,
    pub interval: Duration,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            retention_days: DEFAULT_RETENTION_DAYS,
            batch_rows: DEFAULT_BATCH_ROWS,
            max_batches: DEFAULT_MAX_BATCHES,
            pause: DEFAULT_BATCH_PAUSE,
            interval: Duration::from_secs(DEFAULT_INTERVAL_SECS),
        }
    }
}

impl RetentionConfig {
    pub fn from_env() -> Self {
        Self::from_values(
            std::env::var(RETENTION_DAYS_ENV).ok().as_deref(),
            std::env::var(BATCH_ROWS_ENV).ok().as_deref(),
            std::env::var(INTERVAL_SECS_ENV).ok().as_deref(),
        )
    }

    /// Unparseable or out-of-range values fall back to the default; they never widen
    /// deletion (a retention below one day is not accepted, only `0` = off).
    pub fn from_values(days: Option<&str>, batch: Option<&str>, interval: Option<&str>) -> Self {
        let mut cfg = Self::default();
        if let Some(d) = days.and_then(|v| v.trim().parse::<i64>().ok()) {
            if d == 0 || (1..=MAX_RETENTION_DAYS).contains(&d) {
                cfg.retention_days = d;
            }
        }
        if let Some(b) = batch.and_then(|v| v.trim().parse::<i64>().ok()) {
            if (1..=MAX_BATCH_ROWS).contains(&b) {
                cfg.batch_rows = b;
            }
        }
        if let Some(i) = interval.and_then(|v| v.trim().parse::<u64>().ok()) {
            if i >= MIN_INTERVAL_SECS {
                cfg.interval = Duration::from_secs(i);
            }
        }
        cfg
    }

    pub fn enabled(&self) -> bool {
        self.retention_days > 0
    }

    pub fn cutoff(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now - chrono::Duration::days(self.retention_days)
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct PruneSummary {
    pub cutoff: Option<DateTime<Utc>>,
    pub deleted: u64,
    pub batches: u32,
    /// True when the last batch came back short: nothing older than the cutoff is left.
    pub caught_up: bool,
    /// The pass ended because another pruner held the batch lock.
    pub yielded: bool,
    pub elapsed_ms: u64,
}

fn prunable_actions() -> Vec<String> {
    PRUNABLE_ACTIONS.iter().map(|a| a.to_string()).collect()
}

/// Advisory lock key of the pruning job (transaction scope).
pub const PRUNE_LOCK_KEY: &str = "gdsm_selection_decisions_retention";

/// Deletes at most `batch_rows` prunable rows created before `cutoff`, oldest first, in one
/// short transaction. `None`: another pruner holds the batch lock right now; nothing was done.
pub async fn prune_batch(
    pool: &PgPool,
    cutoff: DateTime<Utc>,
    batch_rows: i64,
) -> Result<Option<u64>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("SET LOCAL statement_timeout = '15s'")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let locked: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(PRUNE_LOCK_KEY)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    if !locked {
        tx.rollback().await.map_err(|e| e.to_string())?;
        return Ok(None);
    }
    let deleted = sqlx::query(
        "DELETE FROM gdsm_selection_decisions WHERE id IN (
             SELECT id FROM gdsm_selection_decisions
              WHERE created_at < $1 AND action = ANY($2)
              ORDER BY created_at
              LIMIT $3
         )",
    )
    .bind(cutoff)
    .bind(prunable_actions())
    .bind(batch_rows.max(1))
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Some(deleted))
}

/// One bounded pass with a fixed cutoff. Returns what it deleted; an error stops the pass
/// (the batches already committed stay deleted, the failed one rolled back).
pub async fn prune_once(
    pool: &PgPool,
    cfg: &RetentionConfig,
    now: DateTime<Utc>,
) -> Result<PruneSummary, String> {
    let mut summary = PruneSummary::default();
    if !cfg.enabled() {
        summary.caught_up = true;
        return Ok(summary);
    }
    let started = Instant::now();
    let cutoff = cfg.cutoff(now);
    summary.cutoff = Some(cutoff);
    while summary.batches < cfg.max_batches.max(1) {
        let Some(deleted) = prune_batch(pool, cutoff, cfg.batch_rows).await? else {
            summary.yielded = true;
            break;
        };
        summary.batches += 1;
        summary.deleted += deleted;
        if (deleted as i64) < cfg.batch_rows {
            summary.caught_up = true;
            break;
        }
        if !cfg.pause.is_zero() {
            tokio::time::sleep(cfg.pause).await;
        }
    }
    summary.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_keep_seven_days_in_small_batches() {
        let cfg = RetentionConfig::from_values(None, None, None);
        assert_eq!(cfg, RetentionConfig::default());
        assert_eq!(cfg.retention_days, 7);
        assert_eq!(cfg.batch_rows, 2_000);
        assert_eq!(cfg.interval, Duration::from_secs(600));
        assert!(cfg.enabled());
    }

    #[test]
    fn zero_disables_and_bad_values_fall_back_to_defaults() {
        assert!(!RetentionConfig::from_values(Some("0"), None, None).enabled());
        for bad in ["-1", "abc", "", "1.5"] {
            let cfg = RetentionConfig::from_values(Some(bad), Some(bad), Some(bad));
            assert_eq!(cfg, RetentionConfig::default(), "{bad:?}");
        }
        assert_eq!(
            RetentionConfig::from_values(Some("3651"), None, None).retention_days,
            DEFAULT_RETENTION_DAYS
        );
        let cfg = RetentionConfig::from_values(Some(" 14 "), Some("500"), Some("59"));
        assert_eq!(cfg.retention_days, 14);
        assert_eq!(cfg.batch_rows, 500);
        assert_eq!(
            cfg.interval,
            Duration::from_secs(600),
            "below 60 s is refused"
        );
        assert_eq!(
            RetentionConfig::from_values(None, Some("10001"), None).batch_rows,
            DEFAULT_BATCH_ROWS
        );
    }

    #[test]
    fn cutoff_is_exactly_the_window_before_now() {
        let now = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let cfg = RetentionConfig::default();
        assert_eq!(
            cfg.cutoff(now),
            DateTime::parse_from_rfc3339("2026-12-05T00:00:00Z").unwrap()
        );
    }

    #[test]
    fn lifecycle_actions_are_never_prunable() {
        for kept in [
            "auto_add",
            "auto_remove",
            "rotation_evaluated",
            "rotation_drain_started",
            "rotation_drain_aborted",
            "rotation_executed",
            "rotation_refused",
            "market_closed_detected",
            "market_resolution_valued",
        ] {
            assert!(!PRUNABLE_ACTIONS.contains(&kept), "{kept}");
        }
    }
}
