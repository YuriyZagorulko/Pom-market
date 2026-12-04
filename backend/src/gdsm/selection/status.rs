//! User-visible selection status (paper automatic vs manual).

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::super::engine::SelectionMode;
use super::super::store::SelectionLifecycleState;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SelectionSurfaceStatus {
    Draft,
    Stopped,
    Halted,
    Running,
    /// Automatic mode, paper running, universe still empty.
    Discovering,
    /// Automatic mode while a worker scan is in flight.
    Scanning,
}

pub fn selection_surface_status(
    strategy_status: &str,
    mode: SelectionMode,
    universe_len: usize,
    lifecycle: &SelectionLifecycleState,
) -> SelectionSurfaceStatus {
    match strategy_status {
        "draft" => return SelectionSurfaceStatus::Draft,
        "stopped" => return SelectionSurfaceStatus::Stopped,
        "halted" => return SelectionSurfaceStatus::Halted,
        "running" => {}
        other => {
            tracing::debug!(status = other, "unknown gdsm status treated as stopped");
            return SelectionSurfaceStatus::Stopped;
        }
    }
    if mode == SelectionMode::Automatic {
        if lifecycle.scan_in_progress {
            return SelectionSurfaceStatus::Scanning;
        }
        if universe_len == 0 {
            return SelectionSurfaceStatus::Discovering;
        }
    }
    SelectionSurfaceStatus::Running
}

pub fn selection_surface_label(status: SelectionSurfaceStatus) -> &'static str {
    match status {
        SelectionSurfaceStatus::Draft => "Draft",
        SelectionSurfaceStatus::Stopped => "Stopped",
        SelectionSurfaceStatus::Halted => "Halted",
        SelectionSurfaceStatus::Running => "Running",
        SelectionSurfaceStatus::Discovering => "Running — Discovering markets",
        SelectionSurfaceStatus::Scanning => "Running — Scanning markets",
    }
}

/// Approximate next scan if interval known and last scan recorded.
pub fn estimate_next_scan_at(
    last_scan_at: Option<DateTime<Utc>>,
    interval_secs: i64,
    scan_in_progress: bool,
) -> Option<DateTime<Utc>> {
    if scan_in_progress {
        return None;
    }
    let last = last_scan_at?;
    let secs = interval_secs.max(60);
    Some(last + chrono::Duration::seconds(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_empty_universe_is_discovering() {
        let lc = SelectionLifecycleState::default();
        assert_eq!(
            selection_surface_status("running", SelectionMode::Automatic, 0, &lc),
            SelectionSurfaceStatus::Discovering
        );
    }

    #[test]
    fn manual_empty_cannot_be_discovering_when_running_with_markets() {
        let lc = SelectionLifecycleState::default();
        assert_eq!(
            selection_surface_status("running", SelectionMode::Manual, 2, &lc),
            SelectionSurfaceStatus::Running
        );
    }

    #[test]
    fn scan_in_progress_overrides_discovering() {
        let lc = SelectionLifecycleState {
            scan_in_progress: true,
            ..Default::default()
        };
        assert_eq!(
            selection_surface_status("running", SelectionMode::Automatic, 0, &lc),
            SelectionSurfaceStatus::Scanning
        );
    }
}
