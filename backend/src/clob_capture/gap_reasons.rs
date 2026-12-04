//! Canonical gap / interruption reason codes for recording and replay quality.

/// Well-known interruption causes persisted on `clob_capture_gaps.normalized_reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NormalizedGapReason {
    InternetDisconnected,
    WebsocketDisconnected,
    HeartbeatTimeout,
    CaptureProcessCrash,
    ServerRestart,
    StorageUnavailable,
    DiskFull,
    ParquetWriteError,
    UnknownInterruption,
}

impl NormalizedGapReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InternetDisconnected => "INTERNET_DISCONNECTED",
            Self::WebsocketDisconnected => "WEBSOCKET_DISCONNECTED",
            Self::HeartbeatTimeout => "HEARTBEAT_TIMEOUT",
            Self::CaptureProcessCrash => "CAPTURE_PROCESS_CRASH",
            Self::ServerRestart => "SERVER_RESTART",
            Self::StorageUnavailable => "STORAGE_UNAVAILABLE",
            Self::DiskFull => "DISK_FULL",
            Self::ParquetWriteError => "PARQUET_WRITE_ERROR",
            Self::UnknownInterruption => "UNKNOWN_INTERRUPTION",
        }
    }
}

/// Map internal capture strings to canonical codes without inventing causes.
pub fn normalize_reason(raw: &str) -> &'static str {
    let key = raw.trim().to_ascii_lowercase();
    let code = match key.as_str() {
        "websocket_outage"
        | "peer_closed"
        | "reconnect"
        | "ws_closed"
        | "websocket_disconnected" => NormalizedGapReason::WebsocketDisconnected,
        "heartbeat" | "heartbeat_timeout" | "ping_timeout" | "stall" => {
            NormalizedGapReason::HeartbeatTimeout
        }
        "backpressure"
        | "queue_overflow"
        | "disk_stall"
        | "storage_unavailable"
        | "unfinished_segment"
        | "mount"
        | "capture directory is unavailable" => NormalizedGapReason::StorageUnavailable,
        "disk_full" | "no space" | "enospc" => NormalizedGapReason::DiskFull,
        _ if key.contains("parquet") || (key.contains("write") && key.contains("segment")) => {
            NormalizedGapReason::ParquetWriteError
        }
        "parse" | "decode" => NormalizedGapReason::WebsocketDisconnected,
        "crash" | "sigkill" | "panic" => NormalizedGapReason::CaptureProcessCrash,
        "server_restart" | "startup" | "recovery" => NormalizedGapReason::ServerRestart,
        "internet" | "dns" | "tcp" | "connection refused" | "network" => {
            NormalizedGapReason::InternetDisconnected
        }
        _ if key.contains("enospc") || (key.contains("disk") && key.contains("full")) => {
            NormalizedGapReason::DiskFull
        }
        _ if key.contains("websocket") || key == "gap" => {
            NormalizedGapReason::WebsocketDisconnected
        }
        _ if key.contains("heartbeat") => NormalizedGapReason::HeartbeatTimeout,
        _ if key.contains("storage") || key.contains("mount") || key.contains("hdd") => {
            NormalizedGapReason::StorageUnavailable
        }
        _ => NormalizedGapReason::UnknownInterruption,
    };
    code.as_str()
}

pub fn event_label_for_gap(raw: &str) -> &'static str {
    match normalize_reason(raw) {
        "INTERNET_DISCONNECTED" => "internet_disconnected",
        "WEBSOCKET_DISCONNECTED" => "websocket_disconnect",
        "HEARTBEAT_TIMEOUT" => "heartbeat_timeout",
        "STORAGE_UNAVAILABLE" => "storage_unavailable",
        "DISK_FULL" => "disk_full",
        "PARQUET_WRITE_ERROR" => "parquet_write_error",
        "CAPTURE_PROCESS_CRASH" => "capture_process_crash",
        "SERVER_RESTART" => "server_restart",
        _ => "recording_interrupted",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_outage_maps_cleanly() {
        assert_eq!(
            normalize_reason("websocket_outage"),
            "WEBSOCKET_DISCONNECTED"
        );
    }

    #[test]
    fn unknown_stays_unknown() {
        assert_eq!(
            normalize_reason("something_weird_xyz"),
            "UNKNOWN_INTERRUPTION"
        );
    }

    #[test]
    fn disk_full_detected() {
        assert_eq!(normalize_reason("disk_full"), "DISK_FULL");
        assert_eq!(normalize_reason("write failed: ENOSPC on HDD"), "DISK_FULL");
    }
}
