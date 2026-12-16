//! Recorder status file (`<capture dir>/v2/status.json`).
//!
//! The recorder is the only writer. Every write replaces the whole file through a temp
//! file, fsync and rename, so a reader never sees a partial document. The file is the
//! authoritative state of the V2 recorder: the supervisor, the API and the database health
//! row are derived from it.
//!
//! A status file cannot describe its own writer's death. Readers therefore never trust a
//! live phase (`starting`, `running`, `reconnecting`, `stopping`, `degraded`) on its own:
//! [`assess`] requires a fresh heartbeat (`updated_ms`) and, when the caller knows it,
//! a live process. A crashed recorder leaves a stale heartbeat and is reported as an
//! error, never as running.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Status schema written by this crate. Files without `schema` predate the lifecycle model.
pub const STATUS_SCHEMA: u32 = 2;
/// The recorder rewrites the file at least this often while it is alive.
pub const HEARTBEAT_EVERY_MS: i64 = 5_000;
/// A live phase whose heartbeat is older than this is not trusted.
pub const HEARTBEAT_STALE_MS: i64 = 45_000;
/// A running recorder without a market frame for this long is degraded.
pub const MESSAGE_STALE_MS: i64 = 120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Process up, store opening or socket not yet delivering market frames.
    Starting,
    /// Store open, socket subscribed and market frames arriving.
    Running,
    /// Socket dropped; the recorder is subscribing again.
    Reconnecting,
    /// Stop requested: no new frames are accepted, buffers are being sealed.
    Stopping,
    /// Clean stop finished; every accepted event was flushed.
    Stopped,
    /// The recorder ended with an error.
    Failed,
    /// Writes are refused because the disk is full.
    DiskFull,
    /// A write failed; the recorder is alive but not recording reliably.
    IngestError,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Reconnecting => "reconnecting",
            Phase::Stopping => "stopping",
            Phase::Stopped => "stopped",
            Phase::Failed => "failed",
            Phase::DiskFull => "disk_full",
            Phase::IngestError => "ingest_error",
        }
    }

    /// Phases that a living recorder writes. Without a fresh heartbeat they are stale.
    pub fn live(self) -> bool {
        !matches!(self, Phase::Stopped | Phase::Failed)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecorderStatus {
    #[serde(default)]
    pub schema: u32,
    pub phase: Phase,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub pid: u32,
    /// Process start of this recorder (ms since epoch).
    #[serde(default)]
    pub started_ms: Option<i64>,
    /// Heartbeat: time of this write (ms since epoch).
    #[serde(default)]
    pub updated_ms: Option<i64>,
    /// First market frame of the current connection (readiness).
    #[serde(default)]
    pub ready_ms: Option<i64>,
    #[serde(default)]
    pub stop_requested_ms: Option<i64>,
    #[serde(default)]
    pub stopped_ms: Option<i64>,
    /// Time spent sealing and syncing after the stop request.
    #[serde(default)]
    pub shutdown_flush_ms: Option<i64>,
    #[serde(default)]
    pub batch: u32,
    #[serde(default)]
    pub backoff_shift_cap: u32,
    #[serde(default)]
    pub subscriptions: usize,
    #[serde(default)]
    pub reconnects: u64,
    #[serde(default)]
    pub last_event_id: String,
    #[serde(default)]
    pub last_message_ms: Option<i64>,
    #[serde(default)]
    pub last_durable_seq: i64,
    /// Events accepted into the store by this process.
    #[serde(default)]
    pub events_total: u64,
    /// Events accepted by this process since 00:00 UTC of `events_day`.
    #[serde(default)]
    pub events_today: u64,
    #[serde(default)]
    pub events_day: String,
    #[serde(default)]
    pub wal_outstanding_bytes: u64,
    #[serde(default)]
    pub durability_latency: crate::durability::DurabilityLatency,
    #[serde(default)]
    pub dedup_pending: u64,
    #[serde(default)]
    pub free_bytes: u64,
    #[serde(default)]
    pub storage_bytes: u64,
    #[serde(default)]
    pub retention_removed: u64,
    #[serde(default)]
    pub replay_active: bool,
    /// Background compaction counters from the open store.
    #[serde(default)]
    pub compaction: crate::compact::Stats,
    /// Dedup generations: hot days and ids in memory, frozen generations on disk,
    /// lookups that read a block, freezes, retirements and rebuilds.
    #[serde(default)]
    pub dedup: crate::dedup::DedupStats,
}

impl RecorderStatus {
    pub fn new(pid: u32, started_ms: i64, subscriptions: usize, batch: u32) -> Self {
        Self {
            schema: STATUS_SCHEMA,
            phase: Phase::Starting,
            detail: String::new(),
            pid,
            started_ms: Some(started_ms),
            updated_ms: Some(started_ms),
            ready_ms: None,
            stop_requested_ms: None,
            stopped_ms: None,
            shutdown_flush_ms: None,
            batch,
            backoff_shift_cap: 5,
            subscriptions,
            reconnects: 0,
            last_event_id: String::new(),
            last_message_ms: None,
            last_durable_seq: -1,
            events_total: 0,
            events_today: 0,
            events_day: String::new(),
            wal_outstanding_bytes: 0,
            durability_latency: crate::durability::DurabilityLatency::default(),
            dedup_pending: 0,
            free_bytes: 0,
            storage_bytes: 0,
            retention_removed: 0,
            replay_active: false,
            compaction: crate::compact::Stats::default(),
            dedup: crate::dedup::DedupStats::default(),
        }
    }

    /// Serialized document (one line, JSON-escaped).
    pub fn to_json(&self) -> String {
        let mut text = serde_json::to_string(self).unwrap_or_else(|_| "{}".into());
        text.push('\n');
        text
    }
}

pub fn read(path: &Path) -> Result<RecorderStatus, String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
    serde_json::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))
}

/// Effective recording state shown to operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    Starting,
    Running,
    Stopping,
    Stopped,
    Error,
    Degraded,
}

impl RecordingState {
    pub fn label(self) -> &'static str {
        match self {
            RecordingState::Starting => "starting",
            RecordingState::Running => "running",
            RecordingState::Stopping => "stopping",
            RecordingState::Stopped => "stopped",
            RecordingState::Error => "error",
            RecordingState::Degraded => "degraded",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Assessment {
    pub state: RecordingState,
    pub phase: Option<Phase>,
    pub heartbeat_age_ms: Option<i64>,
    pub message_age_ms: Option<i64>,
    pub reason: String,
}

/// Effective state from the status file, the current time and, when known, whether the
/// recorder process (container) is alive. `file_mtime_ms` is used only for files that
/// predate the heartbeat field.
pub fn assess(
    status: Option<&RecorderStatus>,
    now_ms: i64,
    process_alive: Option<bool>,
    file_mtime_ms: Option<i64>,
) -> Assessment {
    let Some(status) = status else {
        let state = if process_alive == Some(true) {
            RecordingState::Starting
        } else {
            RecordingState::Stopped
        };
        return Assessment {
            state,
            phase: None,
            heartbeat_age_ms: None,
            message_age_ms: None,
            reason: "no status file".into(),
        };
    };
    let heartbeat = status.updated_ms.or(file_mtime_ms);
    let heartbeat_age_ms = heartbeat.map(|at| (now_ms - at).max(0));
    let message_age_ms = status.last_message_ms.map(|at| (now_ms - at).max(0));
    let result = |state: RecordingState, reason: String| Assessment {
        state,
        phase: Some(status.phase),
        heartbeat_age_ms,
        message_age_ms,
        reason,
    };
    if !status.phase.live() {
        return match status.phase {
            Phase::Stopped => result(RecordingState::Stopped, status.detail.clone()),
            _ => result(RecordingState::Error, status.detail.clone()),
        };
    }
    if process_alive == Some(false) {
        // The writer is gone but its last word was a live phase: it did not stop cleanly.
        return result(
            RecordingState::Error,
            format!(
                "recorder process is not running; last phase {} was never closed",
                status.phase.label()
            ),
        );
    }
    let fresh = heartbeat_age_ms
        .map(|age| age <= HEARTBEAT_STALE_MS)
        .unwrap_or(false);
    if !fresh {
        return result(
            RecordingState::Error,
            match heartbeat_age_ms {
                Some(age) => format!(
                    "recorder heartbeat is {}s old (phase {})",
                    age / 1000,
                    status.phase.label()
                ),
                None => format!(
                    "recorder heartbeat missing (phase {})",
                    status.phase.label()
                ),
            },
        );
    }
    match status.phase {
        Phase::Starting => result(RecordingState::Starting, status.detail.clone()),
        Phase::Stopping => result(RecordingState::Stopping, status.detail.clone()),
        Phase::Reconnecting => result(
            RecordingState::Degraded,
            format!("reconnecting: {}", status.detail),
        ),
        Phase::DiskFull | Phase::IngestError => result(
            RecordingState::Degraded,
            format!("{}: {}", status.phase.label(), status.detail),
        ),
        Phase::Running => match message_age_ms {
            Some(age) if age <= MESSAGE_STALE_MS => result(RecordingState::Running, String::new()),
            Some(age) => result(
                RecordingState::Degraded,
                format!("no market frame for {}s", age / 1000),
            ),
            None => result(
                RecordingState::Degraded,
                "running without any market frame".into(),
            ),
        },
        Phase::Stopped | Phase::Failed => unreachable!("handled above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn running() -> RecorderStatus {
        let mut status = RecorderStatus::new(7, NOW - 60_000, 4, 32);
        status.phase = Phase::Running;
        status.updated_ms = Some(NOW - 1_000);
        status.ready_ms = Some(NOW - 50_000);
        status.last_message_ms = Some(NOW - 2_000);
        status
    }

    #[test]
    fn serialization_round_trips_and_escapes_text() {
        let mut status = running();
        status.detail = "quote \" backslash \\ newline \n unicode é control \u{1}".into();
        let text = status.to_json();
        assert!(text.ends_with('\n'));
        let back: RecorderStatus = serde_json::from_str(&text).unwrap();
        assert_eq!(back, status);
    }

    #[test]
    fn a_legacy_file_without_heartbeat_parses_and_uses_the_file_time() {
        let legacy = r#"{"phase":"starting","detail":"","batch":32,"backoff_shift_cap":5,"subscriptions":60,"reconnects":0,"last_event_id":"","last_message_ms":null,"last_durable_seq":-1,"wal_outstanding_bytes":0,"dedup_pending":0,"free_bytes":1,"storage_bytes":11,"retention_removed":0,"replay_active":false}"#;
        let status: RecorderStatus = serde_json::from_str(legacy).unwrap();
        assert_eq!(status.schema, 0);
        assert_eq!(status.updated_ms, None);
        let old = assess(Some(&status), NOW, Some(true), Some(NOW - 3_600_000));
        assert_eq!(old.state, RecordingState::Error, "{old:?}");
        let fresh = assess(Some(&status), NOW, Some(true), Some(NOW - 1_000));
        assert_eq!(fresh.state, RecordingState::Starting);
    }

    #[test]
    fn running_needs_a_fresh_heartbeat_and_fresh_market_frames() {
        assert_eq!(
            assess(Some(&running()), NOW, Some(true), None).state,
            RecordingState::Running
        );
        let mut quiet = running();
        quiet.last_message_ms = Some(NOW - MESSAGE_STALE_MS - 1);
        assert_eq!(
            assess(Some(&quiet), NOW, Some(true), None).state,
            RecordingState::Degraded
        );
        let mut never = running();
        never.last_message_ms = None;
        assert_eq!(
            assess(Some(&never), NOW, Some(true), None).state,
            RecordingState::Degraded
        );
    }

    #[test]
    fn a_crashed_recorder_is_never_running() {
        let mut stale = running();
        stale.updated_ms = Some(NOW - HEARTBEAT_STALE_MS - 1);
        let by_heartbeat = assess(Some(&stale), NOW, None, None);
        assert_eq!(
            by_heartbeat.state,
            RecordingState::Error,
            "{by_heartbeat:?}"
        );
        let by_process = assess(Some(&running()), NOW, Some(false), None);
        assert_eq!(by_process.state, RecordingState::Error, "{by_process:?}");
        let mut stopping = running();
        stopping.phase = Phase::Stopping;
        assert_eq!(
            assess(Some(&stopping), NOW, Some(false), None).state,
            RecordingState::Error,
            "killed while stopping"
        );
    }

    #[test]
    fn every_phase_maps_to_one_operator_state() {
        let cases = [
            (Phase::Starting, RecordingState::Starting),
            (Phase::Running, RecordingState::Running),
            (Phase::Reconnecting, RecordingState::Degraded),
            (Phase::Stopping, RecordingState::Stopping),
            (Phase::Stopped, RecordingState::Stopped),
            (Phase::Failed, RecordingState::Error),
            (Phase::DiskFull, RecordingState::Degraded),
            (Phase::IngestError, RecordingState::Degraded),
        ];
        for (phase, expected) in cases {
            let mut status = running();
            status.phase = phase;
            assert_eq!(
                assess(Some(&status), NOW, Some(true), None).state,
                expected,
                "{phase:?}"
            );
        }
        // A clean stop stays stopped after the process is gone; a failure stays an error.
        let mut stopped = running();
        stopped.phase = Phase::Stopped;
        stopped.updated_ms = Some(NOW - 86_400_000);
        assert_eq!(
            assess(Some(&stopped), NOW, Some(false), None).state,
            RecordingState::Stopped
        );
        stopped.phase = Phase::Failed;
        assert_eq!(
            assess(Some(&stopped), NOW, Some(false), None).state,
            RecordingState::Error
        );
    }

    #[test]
    fn no_file_follows_the_process() {
        assert_eq!(
            assess(None, NOW, Some(true), None).state,
            RecordingState::Starting
        );
        assert_eq!(
            assess(None, NOW, Some(false), None).state,
            RecordingState::Stopped
        );
        assert_eq!(assess(None, NOW, None, None).state, RecordingState::Stopped);
    }
}
