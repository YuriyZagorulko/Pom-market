//! Run health classification for the Historical Replay UI and API.
//!
//! The worker renews `gdsm_replay_runs.locked_at` on a heartbeat independent of
//! expensive Parquet work, and refreshes `progress.last_progress_at` whenever it
//! writes a checkpoint. A healthy worker must never be labelled *stalled* just
//! because a progress counter has not moved: only a lease that stopped being
//! renewed can make a run reclaimable, so only a stale lease can make it stalled.

use chrono::{DateTime, Utc};
use serde::Serialize;

pub const DEFAULT_LOCK_STALE_SECS: i64 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunHealth {
    /// `draft` / `ready`: waiting for a worker, not stalled.
    Queued,
    /// Lease fresh, progress fresh.
    Active,
    /// Lease fresh, progress counter quiet (long scan or long step batch).
    SlowButHealthy,
    /// Lease expired while the run is still `running`: reclaimable by another worker.
    Stalled,
    /// `running` with no lease at all and stale progress: no worker is holding it.
    WorkerLost,
    Stopped,
    Paused,
    Failed,
    Completed,
    Unknown,
}

impl RunHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            RunHealth::Queued => "queued",
            RunHealth::Active => "active",
            RunHealth::SlowButHealthy => "slow_but_healthy",
            RunHealth::Stalled => "stalled",
            RunHealth::WorkerLost => "worker_lost",
            RunHealth::Stopped => "stopped",
            RunHealth::Paused => "paused",
            RunHealth::Failed => "failed",
            RunHealth::Completed => "completed",
            RunHealth::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RunHealthInput<'a> {
    pub status: &'a str,
    pub locked_at: Option<DateTime<Utc>>,
    pub last_progress_at: Option<DateTime<Utc>>,
    pub now: DateTime<Utc>,
    pub stale_secs: i64,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct RunHealthReport {
    pub health: RunHealth,
    /// True only when the run cannot be assumed to be progressing.
    pub stalled: bool,
    /// True when a live worker still owns the lease.
    pub worker_active: bool,
    pub heartbeat_age_seconds: Option<i64>,
    pub progress_age_seconds: Option<i64>,
    pub stale_after_seconds: i64,
}

fn age_seconds(now: DateTime<Utc>, then: Option<DateTime<Utc>>) -> Option<i64> {
    then.map(|ts| (now - ts).num_seconds().max(0))
}

pub fn assess_run_health(input: RunHealthInput<'_>) -> RunHealthReport {
    let stale_secs = input.stale_secs.max(1);
    let heartbeat_age = age_seconds(input.now, input.locked_at);
    let progress_age = age_seconds(input.now, input.last_progress_at);
    let progress_stale = progress_age.map(|age| age > stale_secs).unwrap_or(true);
    let lease_stale = heartbeat_age.map(|age| age > stale_secs);
    let health = match input.status {
        "completed" => RunHealth::Completed,
        "failed" => RunHealth::Failed,
        "stopped" => RunHealth::Stopped,
        "paused" => RunHealth::Paused,
        "draft" | "ready" => RunHealth::Queued,
        "running" => match lease_stale {
            // No lease at all: a released-between-ticks run is only "lost" once its
            // last checkpoint is older than the stale window.
            None => {
                if progress_stale {
                    RunHealth::WorkerLost
                } else {
                    RunHealth::Active
                }
            }
            Some(true) => RunHealth::Stalled,
            // A renewed lease is authoritative; a quiet counter is not a failure.
            Some(false) => {
                if progress_stale {
                    RunHealth::SlowButHealthy
                } else {
                    RunHealth::Active
                }
            }
        },
        _ => RunHealth::Unknown,
    };
    RunHealthReport {
        health,
        stalled: matches!(health, RunHealth::Stalled | RunHealth::WorkerLost),
        worker_active: matches!(health, RunHealth::Active | RunHealth::SlowButHealthy),
        heartbeat_age_seconds: heartbeat_age,
        progress_age_seconds: progress_age,
        stale_after_seconds: stale_secs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn assess(
        status: &str,
        locked_secs_ago: Option<i64>,
        progress_secs_ago: Option<i64>,
    ) -> RunHealthReport {
        let now = Utc::now();
        assess_run_health(RunHealthInput {
            status,
            locked_at: locked_secs_ago.map(|secs| now - Duration::seconds(secs)),
            last_progress_at: progress_secs_ago.map(|secs| now - Duration::seconds(secs)),
            now,
            stale_secs: 120,
        })
    }

    #[test]
    fn queued_runs_are_not_stalled() {
        let report = assess("ready", None, None);
        assert_eq!(report.health, RunHealth::Queued);
        assert!(!report.stalled);
        assert!(!report.worker_active);
        assert_eq!(assess("draft", None, None).health, RunHealth::Queued);
    }

    #[test]
    fn fresh_heartbeat_is_healthy_even_when_progress_counter_is_old() {
        // 300s without a checkpoint but the lease was renewed 5s ago: healthy.
        let report = assess("running", Some(5), Some(300));
        assert_eq!(report.health, RunHealth::SlowButHealthy);
        assert!(!report.stalled);
        assert!(report.worker_active);
        assert_eq!(report.heartbeat_age_seconds, Some(5));
        assert_eq!(report.progress_age_seconds, Some(300));
        assert_eq!(report.stale_after_seconds, 120);
    }

    #[test]
    fn fresh_everything_is_active() {
        let report = assess("running", Some(2), Some(2));
        assert_eq!(report.health, RunHealth::Active);
        assert!(report.worker_active);
        assert!(!report.stalled);
    }

    #[test]
    fn stale_lease_is_stalled() {
        let report = assess("running", Some(600), Some(600));
        assert_eq!(report.health, RunHealth::Stalled);
        assert!(report.stalled);
        assert!(!report.worker_active);
    }

    #[test]
    fn stale_lease_wins_over_fresh_progress() {
        // Nothing is renewing the lease, so the run is reclaimable regardless.
        let report = assess("running", Some(600), Some(1));
        assert_eq!(report.health, RunHealth::Stalled);
        assert!(report.stalled);
    }

    #[test]
    fn missing_lease_with_fresh_progress_is_active() {
        // Released between batches: worker_id/locked_at NULL, progress just written.
        let report = assess("running", None, Some(3));
        assert_eq!(report.health, RunHealth::Active);
        assert!(!report.stalled);
    }

    #[test]
    fn missing_lease_with_stale_progress_is_worker_lost() {
        let report = assess("running", None, Some(900));
        assert_eq!(report.health, RunHealth::WorkerLost);
        assert!(report.stalled);
    }

    #[test]
    fn terminal_statuses_are_never_stalled() {
        for (status, health) in [
            ("completed", RunHealth::Completed),
            ("failed", RunHealth::Failed),
            ("stopped", RunHealth::Stopped),
            ("paused", RunHealth::Paused),
        ] {
            let report = assess(status, Some(10_000), Some(10_000));
            assert_eq!(report.health, health, "{status}");
            assert!(!report.stalled, "{status}");
            assert!(!report.worker_active, "{status}");
        }
    }
}
