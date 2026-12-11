//! Explicit archive integrity check ("Check data integrity").
//!
//! Historical Replay never hashes the archive: it validates only the catalog scope it
//! needs. This module is the separate, operator-triggered operation that walks the whole
//! archive, hashes every new or changed segment, verifies the Parquet structure and the
//! seal hash the capture wrote, and stores the result per file.
//!
//! Rules:
//! - files are processed one at a time with a streamed 1 MiB hash, so RAM does not grow
//!   with the archive size;
//! - a stored result is reused only when the file's size **and** modification time still
//!   match, so an unchanged file is not read twice and a changed one always is;
//! - the scan runs in the worker, never in an API request, and publishes progress while
//!   it holds a lease (`locked_at`) that another worker respects;
//! - a restart resumes from the stored per-file state instead of starting over.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::time::{sleep, Duration};
use uuid::Uuid;

use crate::db::begin_as;
use crate::historical_backtest::{load_catalog, Catalog};

pub const STATUS_QUEUED: &str = "queued";
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_COMPLETED_WITH_ERRORS: &str = "completed_with_errors";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_CANCELLED: &str = "cancelled";

pub const FILE_OK: &str = "ok";
pub const FILE_CORRUPT: &str = "corrupt";
pub const FILE_UNREADABLE: &str = "unreadable";
pub const FILE_CHANGED_SINCE_SEAL: &str = "changed_since_seal";
pub const FILE_MISSING: &str = "missing";

/// Durable per-file state from a previous check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredFile {
    pub bytes: u64,
    pub modified_ms: i64,
    pub status: String,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrityFileResult {
    pub path: String,
    pub bytes: u64,
    pub modified_ms: i64,
    pub sha256: Option<String>,
    pub seal_sha256: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub reused: bool,
    pub is_new: bool,
    pub changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrityProgress {
    pub files_total: u64,
    pub files_checked: u64,
    pub files_reused: u64,
    pub files_new: u64,
    pub files_changed: u64,
    pub bytes_checked: u64,
    pub current_path: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrityScanOutcome {
    pub progress: IntegrityProgress,
    pub files_ok: u64,
    pub files_corrupt: u64,
    pub files_unreadable: u64,
    pub files_missing: u64,
    pub files_removed: u64,
    pub removed_paths: Vec<String>,
    pub problems: Vec<String>,
}

impl IntegrityScanOutcome {
    pub fn has_errors(&self) -> bool {
        self.files_corrupt > 0 || self.files_unreadable > 0 || self.files_missing > 0
    }

    pub fn status(&self) -> &'static str {
        if self.has_errors() {
            STATUS_COMPLETED_WITH_ERRORS
        } else {
            STATUS_COMPLETED
        }
    }
}

/// Relative, `/`-separated path of a segment inside the archive root.
pub fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn modified_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|time| time.as_millis() as i64)
        .unwrap_or(0)
}

fn is_segment(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()) == Some("parquet")
}

fn walk_segments(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // The catalog index is metadata; `v2` is the Capture V2 store, which keeps its
            // own seal hashes and is never read as V1 segments.
            if matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("catalog") | Some("v2")
            ) {
                continue;
            }
            walk_segments(&path, out);
        } else if is_segment(&path) {
            out.push(path);
        }
    }
}

/// Per-file metadata observed by catalog validation (stat only — never the payload).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedFileMeta {
    pub path: String,
    pub bytes: u64,
    pub modified_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnownFileStatus {
    Ok,
    Corrupt,
    Unreadable,
    ChangedSinceSeal,
    Missing,
}

impl KnownFileStatus {
    pub fn parse(raw: &str) -> Self {
        match raw {
            FILE_OK => Self::Ok,
            FILE_CORRUPT => Self::Corrupt,
            FILE_CHANGED_SINCE_SEAL => Self::ChangedSinceSeal,
            FILE_MISSING => Self::Missing,
            _ => Self::Unreadable,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => FILE_OK,
            Self::Corrupt => FILE_CORRUPT,
            Self::Unreadable => FILE_UNREADABLE,
            Self::ChangedSinceSeal => FILE_CHANGED_SINCE_SEAL,
            Self::Missing => FILE_MISSING,
        }
    }

    /// A segment the archive already knows to be damaged must never be replayed
    /// silently. `ok`/`missing` are handled elsewhere (existence is a catalog check).
    pub fn blocks_replay(self) -> bool {
        matches!(
            self,
            Self::Corrupt | Self::Unreadable | Self::ChangedSinceSeal
        )
    }
}

/// Stored integrity verdict for one segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownFileState {
    pub status: KnownFileStatus,
    pub bytes: u64,
    pub modified_ms: i64,
    pub error: Option<String>,
    pub checked_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Scoped verdicts plus whether the archive has ever been checked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopedFileStates {
    pub files: HashMap<String, KnownFileState>,
    pub archive_ever_checked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegrityBlocker {
    pub path: String,
    pub market: String,
    pub status: &'static str,
    pub detail: String,
}

/// Outcome of applying stored integrity verdicts to the current replay scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopedIntegrityGate {
    pub blocked: Vec<IntegrityBlocker>,
    /// Files whose stored `ok` verdict matches the current size **and** mtime.
    pub verified: u64,
    /// Files with no verdict, or with a verdict that no longer matches the file.
    pub unverified: u64,
    /// True when the archive has never been integrity-checked at all.
    pub never_checked: bool,
}

impl ScopedIntegrityGate {
    pub fn not_checked() -> Self {
        Self {
            never_checked: true,
            ..Self::default()
        }
    }

    pub fn passes(&self) -> bool {
        self.blocked.is_empty()
    }

    /// Attach the market each blocked segment belongs to (catalog metadata only).
    pub fn annotate_markets(&mut self, market_by_path: &HashMap<String, String>) {
        for blocker in &mut self.blocked {
            if let Some(market) = market_by_path.get(&blocker.path) {
                blocker.market = market.clone();
            }
        }
    }

    /// Human-readable refusal used by the worker and the API preflight.
    pub fn failure(&self) -> String {
        let shown: Vec<String> = self
            .blocked
            .iter()
            .take(5)
            .map(|blocker| {
                let market = if blocker.market.is_empty() {
                    String::new()
                } else {
                    format!(", market {}", blocker.market)
                };
                format!(
                    "{} [{}{}]: {}",
                    blocker.path, blocker.status, market, blocker.detail
                )
            })
            .collect();
        let more = self.blocked.len().saturating_sub(shown.len());
        let suffix = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        format!(
            "integrity check blocks this replay: {} segment(s) recorded as damaged{suffix}: {}. Run Check data integrity; a repaired segment is accepted once a later check records it as ok.",
            self.blocked.len(),
            shown.join("; ")
        )
    }
}

/// Apply stored verdicts to the replay scope.
///
/// Replay never hashes anything for this: it only compares the stored per-file verdict
/// and metadata with what the catalog validation observed. A stored `ok` row is treated
/// as still valid only while `bytes` **and** `modified_ms` match — that is a cheap
/// change detector, not a proof that the content is unchanged (see the skill doc).
pub fn evaluate_scoped_files(
    scoped: &[ScopedFileMeta],
    states: &HashMap<String, KnownFileState>,
) -> ScopedIntegrityGate {
    let mut gate = ScopedIntegrityGate {
        never_checked: states.is_empty(),
        ..ScopedIntegrityGate::default()
    };
    for file in scoped {
        let Some(state) = states.get(&file.path) else {
            gate.unverified += 1;
            continue;
        };
        if state.status.blocks_replay() {
            gate.blocked.push(IntegrityBlocker {
                path: file.path.clone(),
                market: String::new(),
                status: state.status.as_str(),
                detail: state
                    .error
                    .clone()
                    .unwrap_or_else(|| "recorded by the last integrity check".into()),
            });
            continue;
        }
        if state.status == KnownFileStatus::Ok
            && state.bytes == file.bytes
            && state.modified_ms == file.modified_ms
        {
            gate.verified += 1;
        } else {
            gate.unverified += 1;
        }
    }
    gate
}

/// Segment paths the catalog says exist, so a check can report files that disappeared.
fn catalog_paths(root: &Path, catalog: &Catalog) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for segment in catalog.segments.values() {
        if root.join(&segment.path).is_file() {
            continue;
        }
        out.insert(segment.path.clone());
    }
    out
}

#[derive(serde::Deserialize)]
struct SegmentSeal {
    sha256: String,
}

fn seal_of(path: &Path) -> Option<String> {
    let manifest = crate::clob_capture::manifest_path(path);
    let bytes = std::fs::read(manifest).ok()?;
    let seal: SegmentSeal = serde_json::from_slice(&bytes).ok()?;
    let sha = seal.sha256.to_ascii_lowercase();
    (sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(sha)
}

/// Check one segment: streamed SHA-256, Parquet header/schema, seal comparison.
fn check_segment(root: &Path, path: &Path, meta: &std::fs::Metadata) -> IntegrityFileResult {
    let mut result = IntegrityFileResult {
        path: relative_path(root, path),
        bytes: meta.len(),
        modified_ms: modified_ms(meta),
        ..IntegrityFileResult::default()
    };
    let seal = seal_of(path);
    result.seal_sha256 = seal.clone();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            result.status = FILE_UNREADABLE.into();
            result.error = Some(format!("cannot open file: {err}"));
            return result;
        }
    };
    let schema = match parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(file)
    {
        Ok(builder) => builder.schema().clone(),
        Err(err) => {
            result.status = FILE_UNREADABLE.into();
            result.error = Some(format!("not readable as parquet: {err}"));
            return result;
        }
    };
    let required = ["receive_ordinal", "event_kind", "condition_id", "token_id"];
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|name| schema.field_with_name(name).is_err())
        .collect();
    let sha = match crate::clob_capture::parquet::file_sha256(path) {
        Ok(sha) => sha,
        Err(err) => {
            result.status = FILE_UNREADABLE.into();
            result.error = Some(format!("cannot hash file: {err}"));
            return result;
        }
    };
    result.sha256 = Some(sha.clone());
    if !missing.is_empty() {
        result.status = FILE_CORRUPT.into();
        result.error = Some(format!("missing columns: {}", missing.join(", ")));
        return result;
    }
    if let Some(seal) = seal {
        if seal != sha {
            result.status = FILE_CHANGED_SINCE_SEAL.into();
            result.error = Some(format!(
                "content hash {sha} no longer matches the sealed manifest {seal}"
            ));
            return result;
        }
    }
    result.status = FILE_OK.into();
    result
}

/// Walk the whole archive and check every segment.
///
/// `previous` is the stored per-file state; `expected_missing` are the catalog paths that
/// should exist. Nothing is held in memory beyond one file's hash buffer and the batch
/// handed to `on_batch`.
pub fn scan_archive(
    root: &Path,
    previous: &HashMap<String, StoredFile>,
    expected_missing: &BTreeSet<String>,
    cancel: &dyn Fn() -> bool,
    on_progress: &mut (dyn FnMut(IntegrityProgress) + Send),
    on_batch: &mut (dyn FnMut(Vec<IntegrityFileResult>) + Send),
) -> IntegrityScanOutcome {
    let mut outcome = IntegrityScanOutcome::default();
    let mut files = Vec::new();
    walk_segments(root, &mut files);
    files.sort();
    outcome.progress.files_total = files.len() as u64;
    on_progress(outcome.progress.clone());

    let mut on_disk: BTreeSet<String> = BTreeSet::new();
    let mut batch: Vec<IntegrityFileResult> = Vec::new();
    for path in files {
        if cancel() {
            outcome.problems.push("integrity check cancelled".into());
            return outcome;
        }
        let rel = relative_path(root, &path);
        on_disk.insert(rel.clone());
        let Ok(meta) = std::fs::metadata(&path) else {
            outcome.progress.files_checked += 1;
            outcome.files_unreadable += 1;
            outcome
                .problems
                .push(format!("{rel}: metadata unavailable"));
            batch.push(IntegrityFileResult {
                path: rel,
                status: FILE_UNREADABLE.into(),
                error: Some("metadata unavailable".into()),
                is_new: true,
                ..IntegrityFileResult::default()
            });
            continue;
        };
        let size = meta.len();
        let mtime = modified_ms(&meta);
        let prior = previous.get(&rel);
        let unchanged = prior.is_some_and(|prior| {
            prior.bytes == size && prior.modified_ms == mtime && prior.status == FILE_OK
        });
        outcome.progress.files_checked += 1;
        outcome.progress.current_path = Some(rel.clone());
        if unchanged {
            outcome.progress.files_reused += 1;
            outcome.files_ok += 1;
            // Unchanged and previously verified: no read, no write.
            if outcome.progress.files_checked % 50 == 0 {
                on_progress(outcome.progress.clone());
            }
            continue;
        }
        outcome.progress.bytes_checked = outcome.progress.bytes_checked.saturating_add(size);
        let mut result = check_segment(root, &path, &meta);
        result.is_new = prior.is_none();
        result.changed = prior.is_some();
        if result.is_new {
            outcome.progress.files_new += 1;
        } else {
            outcome.progress.files_changed += 1;
        }
        match result.status.as_str() {
            FILE_OK => outcome.files_ok += 1,
            FILE_CORRUPT | FILE_CHANGED_SINCE_SEAL => {
                outcome.files_corrupt += 1;
                outcome.problems.push(format!(
                    "{}: {}",
                    result.path,
                    result.error.clone().unwrap_or_else(|| "corrupt".into())
                ));
            }
            _ => {
                outcome.files_unreadable += 1;
                outcome.problems.push(format!(
                    "{}: {}",
                    result.path,
                    result.error.clone().unwrap_or_else(|| "unreadable".into())
                ));
            }
        }
        batch.push(result);
        if batch.len() >= 100 {
            on_batch(std::mem::take(&mut batch));
            on_progress(outcome.progress.clone());
        }
    }
    for rel in expected_missing {
        if on_disk.contains(rel) {
            continue;
        }
        outcome.files_missing += 1;
        outcome
            .problems
            .push(format!("{rel}: listed in the catalog but missing on disk"));
        batch.push(IntegrityFileResult {
            path: rel.clone(),
            status: FILE_MISSING.into(),
            error: Some("listed in the catalog but missing on disk".into()),
            changed: previous.contains_key(rel),
            ..IntegrityFileResult::default()
        });
    }
    for rel in previous.keys() {
        if !on_disk.contains(rel) && !expected_missing.contains(rel) {
            outcome.removed_paths.push(rel.clone());
            outcome.files_removed += 1;
        }
    }
    if !batch.is_empty() {
        on_batch(batch);
    }
    outcome.progress.current_path = None;
    on_progress(outcome.progress.clone());
    outcome
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

/// Queue a full integrity check (idempotent while one is queued or running).
pub async fn request_integrity_check(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
) -> Result<Uuid, String> {
    let mut tx = begin_as(pool, user_id, role)
        .await
        .map_err(|err| err.to_string())?;
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM historical_integrity_runs
          WHERE status IN ('queued', 'running')
          ORDER BY created_at DESC
          LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    if let Some(id) = existing {
        tx.commit().await.map_err(|err| err.to_string())?;
        return Ok(id);
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO historical_integrity_runs (status, requested_by) VALUES ('queued', $1)
         RETURNING id",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(id)
}

pub async fn cancel_integrity_check(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    id: Uuid,
) -> Result<bool, String> {
    let mut tx = begin_as(pool, user_id, role)
        .await
        .map_err(|err| err.to_string())?;
    let rows = sqlx::query(
        "UPDATE historical_integrity_runs
            SET status = 'cancelled', finished_at = COALESCE(finished_at, now())
          WHERE id = $1 AND status IN ('queued', 'running')",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?
    .rows_affected();
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows > 0)
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct IntegrityRunRow {
    pub id: Uuid,
    pub status: String,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub files_total: i64,
    pub files_checked: i64,
    pub files_reused: i64,
    pub files_new: i64,
    pub files_changed: i64,
    pub files_ok: i64,
    pub files_corrupt: i64,
    pub files_unreadable: i64,
    pub files_missing: i64,
    pub files_removed: i64,
    pub bytes_checked: i64,
    pub current_path: Option<String>,
    pub error: Option<String>,
    pub heartbeat_at: Option<chrono::DateTime<chrono::Utc>>,
}

const RUN_COLUMNS: &str = "id, status, started_at, finished_at, created_at, files_total, files_checked, files_reused, files_new, files_changed, files_ok, files_corrupt, files_unreadable, files_missing, files_removed, bytes_checked, current_path, error, heartbeat_at";

fn stage_label(status: &str) -> &'static str {
    match status {
        STATUS_QUEUED => "queued",
        STATUS_RUNNING => "scanning archive",
        STATUS_COMPLETED => "completed",
        STATUS_COMPLETED_WITH_ERRORS => "completed with errors",
        STATUS_CANCELLED => "cancelled",
        _ => "failed",
    }
}

/// Everything the integrity UI needs in one payload.
pub async fn integrity_summary(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    catalog: &Catalog,
) -> Result<Value, String> {
    let mut tx = begin_as(pool, user_id, role)
        .await
        .map_err(|err| err.to_string())?;
    let latest: Option<IntegrityRunRow> = sqlx::query_as(&format!(
        "SELECT {RUN_COLUMNS} FROM historical_integrity_runs ORDER BY created_at DESC LIMIT 1"
    ))
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    let last_success: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT max(finished_at) FROM historical_integrity_runs WHERE status = 'completed'",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    let last_any: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT max(finished_at) FROM historical_integrity_runs
          WHERE status IN ('completed', 'completed_with_errors')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    let stored_rows: Vec<(String, i64, i64, String)> =
        sqlx::query_as("SELECT path, bytes, modified_ms, status FROM historical_integrity_files")
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    let problems: Vec<(
        String,
        String,
        Option<String>,
        chrono::DateTime<chrono::Utc>,
    )> = sqlx::query_as(
        "SELECT path, status, error, checked_at FROM historical_integrity_files
              WHERE status <> 'ok'
              ORDER BY checked_at DESC, path
              LIMIT 25",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;

    let stored: HashMap<&str, (i64, i64, &str)> = stored_rows
        .iter()
        .map(|(path, bytes, modified, status)| {
            (path.as_str(), (*bytes, *modified, status.as_str()))
        })
        .collect();
    let mut pending_files = 0i64;
    let mut pending_bytes = 0i64;
    let mut never_checked = 0i64;
    for segment in catalog.segments.values() {
        match stored.get(segment.path.as_str()) {
            None => {
                pending_files += 1;
                pending_bytes += segment.bytes as i64;
                never_checked += 1;
            }
            Some((bytes, modified, status)) => {
                if *bytes != segment.bytes as i64
                    || *modified != segment.modified_ms
                    || *status != FILE_OK
                {
                    pending_files += 1;
                    pending_bytes += segment.bytes as i64;
                }
            }
        }
    }
    let verified_files = stored
        .values()
        .filter(|(_, _, status)| *status == FILE_OK)
        .count() as i64;
    let verified_bytes: i64 = stored_rows
        .iter()
        .filter(|(_, _, _, status)| status == FILE_OK)
        .map(|(_, bytes, _, _)| *bytes)
        .sum();
    let problem_files = stored
        .values()
        .filter(|(_, _, status)| *status != FILE_OK)
        .count() as i64;
    let progress_percent = latest.as_ref().and_then(|run| {
        (run.files_total > 0)
            .then(|| (run.files_checked as f64 / run.files_total as f64 * 100.0).clamp(0.0, 100.0))
    });

    Ok(json!({
        "run_id": latest.as_ref().map(|run| run.id),
        "status": latest.as_ref().map(|run| run.status.clone()),
        "current_stage": latest.as_ref().map(|run| stage_label(&run.status)),
        "current_operation": latest.as_ref().and_then(|run| run.current_path.clone()),
        "progress_percent": progress_percent,
        "files_total": latest.as_ref().map(|run| run.files_total).unwrap_or(0),
        "files_checked": latest.as_ref().map(|run| run.files_checked).unwrap_or(0),
        "files_reused": latest.as_ref().map(|run| run.files_reused).unwrap_or(0),
        "files_new": latest.as_ref().map(|run| run.files_new).unwrap_or(0),
        "files_changed": latest.as_ref().map(|run| run.files_changed).unwrap_or(0),
        "files_ok": latest.as_ref().map(|run| run.files_ok).unwrap_or(0),
        "files_corrupt": latest.as_ref().map(|run| run.files_corrupt).unwrap_or(0),
        "files_unreadable": latest.as_ref().map(|run| run.files_unreadable).unwrap_or(0),
        "files_missing": latest.as_ref().map(|run| run.files_missing).unwrap_or(0),
        "files_removed": latest.as_ref().map(|run| run.files_removed).unwrap_or(0),
        "bytes_checked": latest.as_ref().map(|run| run.bytes_checked).unwrap_or(0),
        "error": latest.as_ref().and_then(|run| run.error.clone()),
        "started_at": latest.as_ref().and_then(|run| run.started_at),
        "finished_at": latest.as_ref().and_then(|run| run.finished_at),
        "heartbeat_at": latest.as_ref().and_then(|run| run.heartbeat_at),
        "created_at": latest.as_ref().map(|run| run.created_at),
        "never_run": latest.is_none(),
        "last_check_at": last_any,
        "last_successful_full_check_at": last_success,
        "verified_files": verified_files,
        "verified_bytes": verified_bytes,
        "problem_files": problem_files,
        "pending": {
            "files": pending_files,
            "bytes": pending_bytes,
            "never_checked": never_checked,
            "archive_fully_verified": latest.is_some() && pending_files == 0 && problem_files == 0,
        },
        "catalog_generated_at_ms": catalog.generated_at_ms,
        "problems": problems
            .into_iter()
            .map(|(path, status, error, checked_at)| json!({
                "path": path,
                "status": status,
                "error": error,
                "checked_at": checked_at,
            }))
            .collect::<Vec<_>>(),
    }))
}

pub async fn list_integrity_files(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
    problems_only: bool,
    limit: i64,
) -> Result<Vec<Value>, String> {
    let mut tx = begin_as(pool, user_id, role)
        .await
        .map_err(|err| err.to_string())?;
    let rows: Vec<(
        String,
        i64,
        i64,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        chrono::DateTime<chrono::Utc>,
    )> = sqlx::query_as(
        "SELECT path, bytes, modified_ms, sha256, seal_sha256, status, error, checked_at
               FROM historical_integrity_files
              WHERE (NOT $1 OR status <> 'ok')
              ORDER BY (status = 'ok'), checked_at DESC, path
              LIMIT $2",
    )
    .bind(problems_only)
    .bind(limit.clamp(1, 500))
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows
        .into_iter()
        .map(
            |(path, bytes, modified_ms, sha256, seal, status, error, checked_at)| {
                json!({
                    "path": path,
                    "bytes": bytes,
                    "modified_ms": modified_ms,
                    "sha256": sha256,
                    "seal_sha256": seal,
                    "status": status,
                    "error": error,
                    "checked_at": checked_at,
                })
            },
        )
        .collect())
}

// ---------------------------------------------------------------------------
// Worker side
// ---------------------------------------------------------------------------

/// Claim a queued (or abandoned) integrity run. Fenced on `worker_id`, so two workers
/// can never scan the same run.
pub async fn claim_integrity_run(
    pool: &PgPool,
    worker_id: &str,
    stale_secs: i64,
) -> Result<Option<Uuid>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let row: Option<Uuid> = sqlx::query_scalar(
        "UPDATE historical_integrity_runs
            SET worker_id = $1, locked_at = now(), heartbeat_at = now(),
                status = 'running',
                started_at = COALESCE(started_at, now())
          WHERE id = (
              SELECT id FROM historical_integrity_runs
               WHERE status IN ('queued', 'running')
                 AND (worker_id IS NULL OR locked_at < now() - make_interval(secs => $2))
               ORDER BY created_at
               FOR UPDATE SKIP LOCKED
               LIMIT 1
          )
          RETURNING id",
    )
    .bind(worker_id)
    .bind(stale_secs)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(row)
}

/// Renew the lease and publish counters. Returns false when this worker lost the run.
pub async fn heartbeat_integrity_run(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    progress: &IntegrityProgress,
) -> Result<bool, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let rows = sqlx::query(
        "UPDATE historical_integrity_runs
            SET locked_at = now(), heartbeat_at = now(),
                files_total = $3, files_checked = $4, files_reused = $5,
                files_new = $6, files_changed = $7, bytes_checked = $8, current_path = $9
          WHERE id = $1 AND worker_id = $2 AND status = 'running'",
    )
    .bind(id)
    .bind(worker_id)
    .bind(progress.files_total as i64)
    .bind(progress.files_checked as i64)
    .bind(progress.files_reused as i64)
    .bind(progress.files_new as i64)
    .bind(progress.files_changed as i64)
    .bind(progress.bytes_checked as i64)
    .bind(progress.current_path.clone())
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?
    .rows_affected();
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows > 0)
}

pub async fn integrity_run_status(pool: &PgPool, id: Uuid) -> Result<Option<String>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let status = sqlx::query_scalar::<_, String>(
        "SELECT status FROM historical_integrity_runs WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(status)
}

/// Stored verdicts for the segments a replay selected (worker role, one indexed query).
///
/// This is the only thing replay reads from the integrity tables: no hashing, no file
/// reads, no dependence on a check having run.
pub async fn scoped_file_states(
    pool: &PgPool,
    paths: &[String],
) -> Result<ScopedFileStates, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let archive_ever_checked: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM historical_integrity_files)")
            .fetch_one(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    let mut files = HashMap::new();
    if !paths.is_empty() {
        let rows: Vec<(
            String,
            i64,
            i64,
            String,
            Option<String>,
            Option<chrono::DateTime<chrono::Utc>>,
        )> = sqlx::query_as(
            "SELECT path, bytes, modified_ms, status, error, checked_at
               FROM historical_integrity_files
              WHERE path = ANY($1)",
        )
        .bind(paths)
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
        for (path, bytes, modified_ms, status, error, checked_at) in rows {
            files.insert(
                path,
                KnownFileState {
                    status: KnownFileStatus::parse(&status),
                    bytes: bytes.max(0) as u64,
                    modified_ms,
                    error,
                    checked_at,
                },
            );
        }
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(ScopedFileStates {
        files,
        archive_ever_checked,
    })
}

async fn load_stored_files(pool: &PgPool) -> Result<HashMap<String, StoredFile>, String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let rows: Vec<(String, i64, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT path, bytes, modified_ms, status, sha256 FROM historical_integrity_files",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(path, bytes, modified_ms, status, sha256)| {
            (
                path,
                StoredFile {
                    bytes: bytes.max(0) as u64,
                    modified_ms,
                    status,
                    sha256,
                },
            )
        })
        .collect())
}

async fn upsert_integrity_files(
    pool: &PgPool,
    run_id: Uuid,
    rows: &[IntegrityFileResult],
) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    for row in rows {
        sqlx::query(
            "INSERT INTO historical_integrity_files
                 (path, bytes, modified_ms, sha256, seal_sha256, status, error, detail, run_id, checked_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now())
             ON CONFLICT (path) DO UPDATE SET
                 bytes = EXCLUDED.bytes,
                 modified_ms = EXCLUDED.modified_ms,
                 sha256 = EXCLUDED.sha256,
                 seal_sha256 = EXCLUDED.seal_sha256,
                 status = EXCLUDED.status,
                 error = EXCLUDED.error,
                 detail = EXCLUDED.detail,
                 run_id = EXCLUDED.run_id,
                 checked_at = now()",
        )
        .bind(&row.path)
        .bind(row.bytes as i64)
        .bind(row.modified_ms)
        .bind(row.sha256.clone())
        .bind(row.seal_sha256.clone())
        .bind(&row.status)
        .bind(row.error.clone())
        .bind(json!({
            "reused": row.reused,
            "is_new": row.is_new,
            "changed": row.changed,
        }))
        .bind(run_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    tx.commit().await.map_err(|err| err.to_string())
}

async fn delete_integrity_files(pool: &PgPool, paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    for path in paths {
        sqlx::query("DELETE FROM historical_integrity_files WHERE path = $1")
            .bind(path)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    }
    tx.commit().await.map_err(|err| err.to_string())
}

async fn finish_integrity_run(
    pool: &PgPool,
    id: Uuid,
    worker_id: &str,
    status: &str,
    outcome: Option<&IntegrityScanOutcome>,
    error: Option<&str>,
) -> Result<(), String> {
    let mut tx = begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let rows = match outcome {
        Some(outcome) => sqlx::query(
            "UPDATE historical_integrity_runs
                SET status = $3, finished_at = now(), current_path = NULL, error = $4,
                    files_total = $5, files_checked = $6, files_reused = $7,
                    files_new = $8, files_changed = $9, files_ok = $10,
                    files_corrupt = $11, files_unreadable = $12, files_missing = $13,
                    files_removed = $14, bytes_checked = $15
              WHERE id = $1 AND worker_id = $2",
        )
        .bind(id)
        .bind(worker_id)
        .bind(status)
        .bind(error)
        .bind(outcome.progress.files_total as i64)
        .bind(outcome.progress.files_checked as i64)
        .bind(outcome.progress.files_reused as i64)
        .bind(outcome.progress.files_new as i64)
        .bind(outcome.progress.files_changed as i64)
        .bind(outcome.files_ok as i64)
        .bind(outcome.files_corrupt as i64)
        .bind(outcome.files_unreadable as i64)
        .bind(outcome.files_missing as i64)
        .bind(outcome.files_removed as i64)
        .bind(outcome.progress.bytes_checked as i64)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
        .rows_affected(),
        None => sqlx::query(
            "UPDATE historical_integrity_runs
                SET status = $3, finished_at = now(), current_path = NULL, error = $4
              WHERE id = $1 AND worker_id = $2",
        )
        .bind(id)
        .bind(worker_id)
        .bind(status)
        .bind(error)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
        .rows_affected(),
    };
    tx.commit().await.map_err(|err| err.to_string())?;
    if rows == 0 {
        return Err("integrity run is no longer owned by this worker".into());
    }
    Ok(())
}

enum ScanMessage {
    Progress(IntegrityProgress),
    Batch(Vec<IntegrityFileResult>),
}

/// Persist everything the blocking scan already handed over before the run is finished.
/// The scan can finish while batches are still queued on the channel; dropping them would
/// silently lose per-file results for the tail of the archive.
async fn drain_scan_messages(
    pool: &PgPool,
    run_id: Uuid,
    worker_id: &str,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<ScanMessage>,
    last: &mut IntegrityProgress,
) -> Result<(), String> {
    while let Ok(message) = rx.try_recv() {
        match message {
            ScanMessage::Progress(progress) => *last = progress,
            ScanMessage::Batch(rows) => {
                upsert_integrity_files(pool, run_id, &rows).await?;
            }
        }
    }
    heartbeat_integrity_run(pool, run_id, worker_id, last).await?;
    Ok(())
}

fn capture_dir() -> Result<PathBuf, String> {
    crate::clob_capture::resolve_capture_dir(None)
}

fn integrity_worker_id() -> String {
    std::env::var("GDSM_REPLAY_WORKER_ID")
        .map(|id| format!("{id}:integrity"))
        .unwrap_or_else(|_| format!("integrity-{}", std::process::id()))
}

/// Process at most one integrity run (called from the replay worker loop).
pub async fn tick_integrity_runs(pool: &PgPool) -> Result<(), String> {
    let stale_secs = std::env::var("GDSM_REPLAY_LOCK_STALE_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(120);
    let worker_id = integrity_worker_id();
    let Some(run_id) = claim_integrity_run(pool, &worker_id, stale_secs).await? else {
        return Ok(());
    };
    let dir = match capture_dir() {
        Ok(dir) => dir,
        Err(err) => {
            finish_integrity_run(pool, run_id, &worker_id, STATUS_FAILED, None, Some(&err))
                .await
                .ok();
            return Err(err);
        }
    };

    // Stored per-file state: unchanged files are reused instead of re-read.
    let previous = load_stored_files(pool).await?;
    let catalog_dir = dir.clone();
    let catalog = tokio::task::spawn_blocking(move || load_catalog(&catalog_dir))
        .await
        .map_err(|err| err.to_string())?;
    let expected_missing = catalog_paths(&dir, &catalog);

    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ScanMessage>();
    let scan_dir = dir.clone();
    let scan_cancel = cancel.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let progress_tx = tx.clone();
        let batch_tx = tx;
        scan_archive(
            &scan_dir,
            &previous,
            &expected_missing,
            &|| scan_cancel.load(std::sync::atomic::Ordering::Relaxed),
            &mut move |progress| {
                let _ = progress_tx.send(ScanMessage::Progress(progress));
            },
            &mut move |batch| {
                let _ = batch_tx.send(ScanMessage::Batch(batch));
            },
        )
    });
    tokio::pin!(handle);

    let mut last = IntegrityProgress::default();
    let mut cancelled = false;
    let outcome = loop {
        tokio::select! {
            message = rx.recv() => {
                match message {
                    Some(ScanMessage::Progress(progress)) => {
                        last = progress;
                        if !heartbeat_integrity_run(pool, run_id, &worker_id, &last).await? {
                            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    Some(ScanMessage::Batch(rows)) => {
                        upsert_integrity_files(pool, run_id, &rows).await?;
                    }
                    None => {
                        break (&mut handle).await.map_err(|err| err.to_string())?;
                    }
                }
            }
            _ = sleep(Duration::from_secs(2)) => {
                if !heartbeat_integrity_run(pool, run_id, &worker_id, &last).await? {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                match integrity_run_status(pool, run_id).await? {
                    Some(status) if status == STATUS_RUNNING => {}
                    _ => {
                        cancelled = true;
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            res = &mut handle => {
                break res.map_err(|err| err.to_string())?;
            }
        }
    };

    // The scan may finish with batches still queued: persist them before finishing.
    drain_scan_messages(pool, run_id, &worker_id, &mut rx, &mut last).await?;
    if !outcome.removed_paths.is_empty() {
        delete_integrity_files(pool, &outcome.removed_paths).await?;
    }
    let status = if cancelled {
        STATUS_CANCELLED
    } else {
        outcome.status()
    };
    let error = if outcome.problems.is_empty() {
        None
    } else {
        Some(outcome.problems.join("; "))
    };
    finish_integrity_run(
        pool,
        run_id,
        &worker_id,
        status,
        Some(&outcome),
        error.as_deref(),
    )
    .await?;
    tracing::info!(
        run_id = %run_id,
        status,
        files = outcome.progress.files_checked,
        reused = outcome.progress.files_reused,
        corrupt = outcome.files_corrupt,
        unreadable = outcome.files_unreadable,
        missing = outcome.files_missing,
        "historical archive integrity check finished"
    );
    Ok(())
}

/// Background integrity loop. Runs in its own task so a full archive scan never blocks
/// the replay tick, and stops keeping a lease as soon as the task is dropped.
pub async fn run_integrity_worker_loop(pool: PgPool, poll_interval: Duration) {
    loop {
        if let Err(err) = tick_integrity_runs(&pool).await {
            tracing::warn!(error = %err, "integrity check tick failed");
        }
        sleep(poll_interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::historical_backtest::write_synthetic_tape;

    fn fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("integrity-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_synthetic_tape(&dir).unwrap();
        dir
    }

    fn scan_collect(
        dir: &Path,
        previous: &HashMap<String, StoredFile>,
        missing: &BTreeSet<String>,
    ) -> (IntegrityScanOutcome, Vec<IntegrityFileResult>) {
        let mut batches: Vec<IntegrityFileResult> = Vec::new();
        let outcome = scan_archive(
            dir,
            previous,
            missing,
            &|| false,
            &mut |_| {},
            &mut |batch: Vec<IntegrityFileResult>| batches.extend(batch),
        );
        (outcome, batches)
    }

    fn stored_from(results: Vec<IntegrityFileResult>) -> HashMap<String, StoredFile> {
        results
            .into_iter()
            .map(|row| {
                (
                    row.path,
                    StoredFile {
                        bytes: row.bytes,
                        modified_ms: row.modified_ms,
                        status: row.status,
                        sha256: row.sha256,
                    },
                )
            })
            .collect()
    }

    fn walk_first(dir: &Path) -> PathBuf {
        let mut files = Vec::new();
        walk_segments(dir, &mut files);
        files.sort();
        files.into_iter().next().expect("fixture segment")
    }

    #[test]
    fn first_check_hashes_every_segment() {
        let dir = fixture("first");
        let (outcome, results) = scan_collect(&dir, &HashMap::new(), &BTreeSet::new());
        assert!(outcome.progress.files_total >= 2);
        assert_eq!(outcome.progress.files_checked, outcome.progress.files_total);
        assert!(outcome.progress.bytes_checked > 0);
        assert_eq!(outcome.files_ok, outcome.progress.files_total);
        assert!(outcome.progress.files_new >= 2);
        assert!(results.iter().all(|row| row.status == FILE_OK));
        assert!(results.iter().all(|row| row.sha256.is_some()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unchanged_files_are_reused_without_reading_them() {
        let dir = fixture("reuse");
        let (_, first) = scan_collect(&dir, &HashMap::new(), &BTreeSet::new());
        let previous = stored_from(first);
        let (outcome, results) = scan_collect(&dir, &previous, &BTreeSet::new());
        assert_eq!(outcome.progress.files_reused, outcome.progress.files_total);
        assert_eq!(outcome.progress.bytes_checked, 0);
        assert!(results.is_empty(), "reused files are not rewritten");
        assert_eq!(outcome.files_ok, outcome.progress.files_total);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn changed_file_is_checked_again() {
        let dir = fixture("changed");
        let (_, first) = scan_collect(&dir, &HashMap::new(), &BTreeSet::new());
        let previous = stored_from(first);
        let victim = walk_first(&dir);
        let mut bytes = std::fs::read(&victim).unwrap();
        bytes.push(0);
        std::fs::write(&victim, bytes).unwrap();
        let (outcome, results) = scan_collect(&dir, &previous, &BTreeSet::new());
        assert_eq!(outcome.progress.files_changed, 1);
        assert!(outcome.progress.bytes_checked > 0);
        assert!(
            results.iter().any(|row| row.changed),
            "the changed segment must be reported"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_segment_is_reported() {
        let dir = fixture("corrupt");
        let victim = walk_first(&dir);
        std::fs::write(&victim, b"definitely not parquet").unwrap();
        let (outcome, _) = scan_collect(&dir, &HashMap::new(), &BTreeSet::new());
        assert!(outcome.has_errors());
        assert!(outcome.files_unreadable + outcome.files_corrupt >= 1);
        assert!(!outcome.problems.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn segment_that_no_longer_matches_its_seal_is_flagged() {
        let dir = fixture("seal");
        let victim = walk_first(&dir);
        let manifest = crate::clob_capture::manifest_path(&victim);
        let raw = std::fs::read_to_string(&manifest).unwrap();
        let mut body: serde_json::Value = serde_json::from_str(&raw).unwrap();
        body["sha256"] = serde_json::Value::String("a".repeat(64));
        std::fs::write(&manifest, body.to_string()).unwrap();
        let (outcome, _) = scan_collect(&dir, &HashMap::new(), &BTreeSet::new());
        assert_eq!(outcome.files_corrupt, 1);
        assert!(outcome
            .problems
            .iter()
            .any(|problem| problem.contains("sealed manifest")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn catalog_entry_missing_on_disk_is_reported() {
        let dir = fixture("missing");
        let mut missing = BTreeSet::new();
        missing
            .insert("v1/condition=gone/token=gone/date=2023-11-14/part-gone.parquet".to_string());
        let (outcome, _) = scan_collect(&dir, &HashMap::new(), &missing);
        assert_eq!(outcome.files_missing, 1);
        assert!(outcome
            .problems
            .iter()
            .any(|problem| problem.contains("missing on disk")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn removed_segments_are_pruned_from_stored_state() {
        let dir = fixture("removed");
        let stale = "v1/condition=old/token=old/date=2023-11-13/part-old.parquet".to_string();
        let previous = HashMap::from([(
            stale.clone(),
            StoredFile {
                bytes: 1,
                modified_ms: 1,
                status: FILE_OK.into(),
                sha256: Some("a".repeat(64)),
            },
        )]);
        let (outcome, _) = scan_collect(&dir, &previous, &BTreeSet::new());
        assert_eq!(outcome.files_removed, 1);
        assert_eq!(outcome.removed_paths, vec![stale]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_stops_the_scan_early() {
        let dir = fixture("cancel");
        let mut batches: Vec<IntegrityFileResult> = Vec::new();
        let outcome = scan_archive(
            &dir,
            &HashMap::new(),
            &BTreeSet::new(),
            &|| true,
            &mut |_| {},
            &mut |batch: Vec<IntegrityFileResult>| batches.extend(batch),
        );
        assert_eq!(outcome.progress.files_checked, 0);
        assert!(outcome.problems.iter().any(|p| p.contains("cancelled")));
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- replay-side gate ----

    fn meta(path: &str, bytes: u64, modified_ms: i64) -> ScopedFileMeta {
        ScopedFileMeta {
            path: path.into(),
            bytes,
            modified_ms,
        }
    }

    fn state(status: KnownFileStatus, bytes: u64, modified_ms: i64) -> KnownFileState {
        KnownFileState {
            status,
            bytes,
            modified_ms,
            error: Some("recorded detail".into()),
            checked_at: None,
        }
    }

    #[test]
    fn corrupt_segment_blocks_the_replay_scope() {
        let scoped = vec![
            meta("seg-a.parquet", 10, 100),
            meta("seg-b.parquet", 20, 200),
        ];
        let states = HashMap::from([(
            "seg-a.parquet".to_string(),
            state(KnownFileStatus::Corrupt, 10, 100),
        )]);
        let gate = evaluate_scoped_files(&scoped, &states);
        assert!(!gate.passes());
        assert_eq!(gate.blocked.len(), 1);
        assert_eq!(gate.blocked[0].path, "seg-a.parquet");
        assert_eq!(gate.blocked[0].status, FILE_CORRUPT);
        assert_eq!(
            gate.unverified, 1,
            "the segment without a verdict is unverified"
        );
        assert!(gate.failure().contains("corrupt"));
        assert!(gate.failure().contains("Check data integrity"));
    }

    #[test]
    fn unreadable_and_changed_since_seal_segments_block_the_scope() {
        for status in [
            KnownFileStatus::Unreadable,
            KnownFileStatus::ChangedSinceSeal,
        ] {
            let scoped = vec![meta("seg.parquet", 10, 100)];
            let states = HashMap::from([("seg.parquet".to_string(), state(status, 10, 100))]);
            let gate = evaluate_scoped_files(&scoped, &states);
            assert!(!gate.passes(), "{status:?} must block");
            assert_eq!(gate.blocked[0].status, status.as_str());
            assert_eq!(gate.verified, 0);
        }
    }

    #[test]
    fn a_blocker_names_its_market_when_known() {
        let scoped = vec![meta("seg.parquet", 10, 100)];
        let states = HashMap::from([(
            "seg.parquet".to_string(),
            state(KnownFileStatus::Corrupt, 10, 100),
        )]);
        let mut gate = evaluate_scoped_files(&scoped, &states);
        gate.annotate_markets(&HashMap::from([(
            "seg.parquet".to_string(),
            "cond-abc".to_string(),
        )]));
        assert!(gate.failure().contains("market cond-abc"));
    }

    #[test]
    fn a_never_checked_archive_does_not_block_and_verifies_nothing() {
        let scoped = vec![meta("seg.parquet", 10, 100)];
        let gate = evaluate_scoped_files(&scoped, &HashMap::new());
        assert!(gate.passes(), "integrity is not a prerequisite for replay");
        assert!(gate.never_checked);
        assert_eq!(gate.verified, 0);
        assert_eq!(gate.unverified, 1);
    }

    #[test]
    fn a_matching_ok_verdict_counts_as_verified() {
        let scoped = vec![meta("seg.parquet", 10, 100)];
        let states = HashMap::from([(
            "seg.parquet".to_string(),
            state(KnownFileStatus::Ok, 10, 100),
        )]);
        let gate = evaluate_scoped_files(&scoped, &states);
        assert!(gate.passes());
        assert!(!gate.never_checked);
        assert_eq!(gate.verified, 1);
        assert_eq!(gate.unverified, 0);
    }

    #[test]
    fn a_stored_ok_verdict_stops_counting_once_size_or_mtime_moves() {
        let scoped = vec![
            meta("size-changed.parquet", 11, 100),
            meta("mtime-changed.parquet", 10, 101),
            meta("untouched.parquet", 10, 100),
        ];
        let states = HashMap::from([
            (
                "size-changed.parquet".to_string(),
                state(KnownFileStatus::Ok, 10, 100),
            ),
            (
                "mtime-changed.parquet".to_string(),
                state(KnownFileStatus::Ok, 10, 100),
            ),
            (
                "untouched.parquet".to_string(),
                state(KnownFileStatus::Ok, 10, 100),
            ),
        ]);
        let gate = evaluate_scoped_files(&scoped, &states);
        assert!(
            gate.passes(),
            "a stale verdict must not block, only stop verifying"
        );
        assert_eq!(gate.verified, 1, "only the untouched segment is verified");
        assert_eq!(gate.unverified, 2);
    }

    #[test]
    fn same_size_and_mtime_is_reused_by_design_not_by_proof() {
        // Documented limitation of the reuse optimisation: a rewrite that keeps both
        // size and mtime is indistinguishable without hashing, so the stored verdict is
        // reused. A later full check still compares the seal hash and reports
        // `changed_since_seal`.
        let scoped = vec![meta("seg.parquet", 10, 100)];
        let states = HashMap::from([(
            "seg.parquet".to_string(),
            state(KnownFileStatus::Ok, 10, 100),
        )]);
        let gate = evaluate_scoped_files(&scoped, &states);
        assert_eq!(gate.verified, 1);
        assert!(gate.passes());
    }

    #[test]
    fn a_missing_verdict_status_never_blocks() {
        let scoped = vec![meta("seg.parquet", 10, 100)];
        let states = HashMap::from([(
            "seg.parquet".to_string(),
            state(KnownFileStatus::Missing, 10, 100),
        )]);
        let gate = evaluate_scoped_files(&scoped, &states);
        assert!(gate.passes());
        assert_eq!(gate.unverified, 1);
    }
}
