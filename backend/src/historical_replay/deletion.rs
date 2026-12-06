//! Deletion policy for Historical Replay runs.
//!
//! ## What a run owns
//!
//! A replay run owns **only its own PostgreSQL rows**:
//!
//! | Table | Relationship |
//! |-------|--------------|
//! | `gdsm_replay_journal` | `run_id → gdsm_replay_runs(id) ON DELETE CASCADE` (0059) |
//! | `gdsm_replay_decisions` | `run_id → gdsm_replay_runs(id) ON DELETE CASCADE` (0060) |
//! | `gdsm_strategy_experiment_variants.replay_run_id` | `ON DELETE SET NULL` (0062) — the lab row survives |
//!
//! Everything else a run touches is **shared and must never be deleted**:
//!
//! * Historical Capture segments / Parquet archives are read-only inputs referenced by
//!   absolute paths inside the run `config`; several runs (and other strategies) use them.
//! * `historical_integrity_runs` / `historical_integrity_files` describe the archive itself.
//! * No replay code writes run-specific files (verified: the module only reads
//!   `/proc/self/statm`), so there is no filesystem artifact to clean up — and therefore no
//!   cleanup outbox is needed. Paths stored in `config` are inputs, never outputs, and are
//!   never passed to a delete call.
//!
//! ## Active protection
//!
//! `ready`, `running` and `paused` are active: a worker may still hold the claim lease, or the
//! owner may resume it. Deleting them is refused with a conflict; nothing cancels a job
//! implicitly. `draft`, `completed`, `failed` and `stopped` runs are deletable.

use uuid::Uuid;

/// Maximum number of ids accepted by one bulk deletion request.
pub const MAX_BULK_DELETE: usize = 100;

/// Statuses that must not be deleted (a worker can still progress them, or they can resume).
pub const ACTIVE_STATUSES: [&str; 3] = ["ready", "running", "paused"];

pub fn is_active(status: &str) -> bool {
    ACTIVE_STATUSES.contains(&status)
}

/// A run may be deleted when it is not active.
pub fn is_deletable(status: &str) -> bool {
    !is_active(status)
}

/// Outcome of deleting one run, as reported by the store layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// Deleted; carries the status the row had before deletion.
    Deleted { status: String },
    /// No row for this user (nonexistent or owned by someone else — same answer, no leak).
    NotFound,
    /// Refused because the run is active.
    Active { status: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// The id was never a UUID.
    InvalidId,
    /// No visible row for this user.
    NotFound,
    /// `ready` / `running` / `paused`.
    Active,
    /// The database refused the delete (surfaced, never swallowed).
    DeleteFailed,
}

impl RejectReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            RejectReason::InvalidId => "invalid_id",
            RejectReason::NotFound => "not_found",
            RejectReason::Active => "active",
            RejectReason::DeleteFailed => "delete_failed",
        }
    }
}

/// A parsed bulk request: valid deduplicated ids plus the raw values that were not UUIDs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BulkSelection {
    pub ids: Vec<Uuid>,
    pub invalid: Vec<String>,
    /// How many ids were repeated and therefore dropped (informational, not an error).
    pub duplicates: usize,
}

/// Validate and deduplicate the requested ids, preserving the caller's order.
///
/// Duplicates are collapsed so a repeated id cannot appear twice in the result; the first
/// occurrence wins. Invalid UUIDs are reported instead of being silently skipped.
pub fn normalize_bulk_ids(raw: &[String]) -> BulkSelection {
    let mut out = BulkSelection::default();
    for value in raw {
        let trimmed = value.trim();
        match Uuid::parse_str(trimmed) {
            Ok(id) => {
                if out.ids.contains(&id) {
                    out.duplicates += 1;
                } else {
                    out.ids.push(id);
                }
            }
            Err(_) => out.invalid.push(trimmed.to_string()),
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct BulkRejection {
    pub id: String,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct BulkDeleteReport {
    pub requested: usize,
    pub max_batch: usize,
    pub deleted: Vec<String>,
    pub rejected: Vec<BulkRejection>,
    pub invalid: Vec<String>,
    pub duplicates: usize,
}

impl BulkDeleteReport {
    pub fn new(requested: usize) -> Self {
        Self {
            requested,
            max_batch: MAX_BULK_DELETE,
            ..Self::default()
        }
    }

    pub fn push_deleted(&mut self, id: Uuid) {
        self.deleted.push(id.to_string());
    }

    pub fn push_invalid(&mut self, raw: &str) {
        self.invalid.push(raw.to_string());
        self.rejected.push(BulkRejection {
            id: raw.to_string(),
            reason: RejectReason::InvalidId.as_str(),
            status: None,
            message: "not a valid UUID".into(),
        });
    }

    pub fn push_outcome(&mut self, id: Uuid, outcome: DeleteOutcome) {
        match outcome {
            DeleteOutcome::Deleted { .. } => self.push_deleted(id),
            DeleteOutcome::NotFound => self.rejected.push(BulkRejection {
                id: id.to_string(),
                reason: RejectReason::NotFound.as_str(),
                status: None,
                message: "replay not found".into(),
            }),
            DeleteOutcome::Active { status } => self.rejected.push(BulkRejection {
                id: id.to_string(),
                reason: RejectReason::Active.as_str(),
                status: Some(status.clone()),
                message: format!("replay is {status}; stop it before deleting"),
            }),
        }
    }

    pub fn push_failed(&mut self, id: Uuid, message: String) {
        self.rejected.push(BulkRejection {
            id: id.to_string(),
            reason: RejectReason::DeleteFailed.as_str(),
            status: None,
            message,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn active_statuses_are_protected_and_the_rest_are_deletable() {
        for status in ["ready", "running", "paused"] {
            assert!(is_active(status), "{status} must be protected");
            assert!(!is_deletable(status));
        }
        for status in ["draft", "completed", "failed", "stopped"] {
            assert!(!is_active(status), "{status} must be deletable");
            assert!(is_deletable(status));
        }
    }

    #[test]
    fn bulk_ids_are_deduplicated_in_order() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let sel = normalize_bulk_ids(&ids(&[
            &a.to_string(),
            &b.to_string(),
            &a.to_string(),
            &format!(" {} ", b),
        ]));
        assert_eq!(sel.ids, vec![a, b]);
        assert_eq!(sel.duplicates, 2);
        assert!(sel.invalid.is_empty());
    }

    #[test]
    fn invalid_ids_are_reported_not_dropped() {
        let sel = normalize_bulk_ids(&ids(&["nope", "", "123"]));
        assert!(sel.ids.is_empty());
        assert_eq!(sel.invalid, ids(&["nope", "", "123"]));
    }

    #[test]
    fn report_separates_deleted_from_rejected() {
        let ok = Uuid::new_v4();
        let active = Uuid::new_v4();
        let missing = Uuid::new_v4();
        let mut report = BulkDeleteReport::new(5);
        report.push_outcome(
            ok,
            DeleteOutcome::Deleted {
                status: "completed".into(),
            },
        );
        report.push_outcome(
            active,
            DeleteOutcome::Active {
                status: "running".into(),
            },
        );
        report.push_outcome(missing, DeleteOutcome::NotFound);
        report.push_invalid("bad-uuid");
        report.duplicates = 3;

        assert_eq!(report.deleted, vec![ok.to_string()]);
        assert_eq!(report.invalid, vec!["bad-uuid".to_string()]);
        assert_eq!(report.rejected.len(), 3);
        let active_row = report
            .rejected
            .iter()
            .find(|r| r.reason == "active")
            .expect("active rejection");
        assert_eq!(active_row.status.as_deref(), Some("running"));
        assert!(active_row.message.contains("stop it"));
        assert_eq!(report.max_batch, MAX_BULK_DELETE);
        assert_eq!(report.requested, 5);
    }

    #[test]
    fn repeated_deletion_of_a_missing_id_is_reported_not_raised() {
        let id = Uuid::new_v4();
        let mut report = BulkDeleteReport::new(1);
        report.push_outcome(id, DeleteOutcome::NotFound);
        report.push_outcome(id, DeleteOutcome::NotFound);
        assert!(report.deleted.is_empty());
        assert_eq!(report.rejected.len(), 2);
        assert!(report.rejected.iter().all(|r| r.reason == "not_found"));
    }
}
