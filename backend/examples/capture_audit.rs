//! Dev/ops tool: audit the captured CLOB Parquet archive and print a JSON report.
//!
//! Read-only by construction: it only reads `*.parquet` parts and never opens a socket, writes a
//! file or deletes anything.
//!
//! Usage:
//! ```text
//! cargo run --release --example capture_audit -- <archive_dir> [max_parts] [max_rows_per_part]
//! ```

use std::path::PathBuf;

use pommarket::clob_capture::{audit_dir, AuditOptions};

fn main() {
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(args.next().unwrap_or_else(|| {
        eprintln!("usage: capture_audit <archive_dir> [max_parts] [max_rows_per_part]");
        std::process::exit(2);
    }));
    let max_parts = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(200);
    let max_rows_per_part = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    let options = AuditOptions {
        max_parts,
        max_rows_per_part,
    };
    match audit_dir(&root, &options) {
        Ok(report) => {
            let body = serde_json::json!({
                "root": report.root,
                "parts_scanned": report.parts_scanned,
                "rows_scanned": report.rows_scanned,
                "conditions": report.conditions,
                "tokens": report.tokens,
                "sessions": report.sessions,
                "kinds": report.kinds,
                "kinds_total": report.kinds.total(),
                "exchange_ts_min": report.exchange_ts_min,
                "exchange_ts_max": report.exchange_ts_max,
                "exchange_ts_regressions": report.exchange_ts_regressions,
                "missing_exchange_ts": report.missing_exchange_ts,
                "duplicate_keys": report.duplicate_keys,
                "malformed_rows": report.malformed_rows,
                "skew_ms_p50": report.skew_ms_p50,
                "skew_ms_p95": report.skew_ms_p95,
                "skew_ms_max": report.skew_ms_max,
                "parts_with_snapshot": report.parts_with_snapshot,
                "parts_without_snapshot": report.parts_without_snapshot,
            });
            println!("{}", serde_json::to_string_pretty(&body).unwrap());
        }
        Err(err) => {
            eprintln!("audit failed: {err}");
            std::process::exit(1);
        }
    }
}
