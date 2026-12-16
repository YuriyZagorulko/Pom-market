//! Export a sealed Capture V2 sample as a compact, normalized open-loop trace.
//!
//! This is a research/load-test utility. It reads sealed input parts and never
//! changes the archive. Its JSONL output keeps event offsets, class, market and
//! token identity while omitting raw payloads.

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use capture_v2::replay::events_from_batch;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Serialize)]
struct TraceHeader<'a> {
    kind: &'static str,
    schema_version: u32,
    source_parts: &'a [String],
    first_received_us: i64,
    last_received_us: i64,
    duration_us: i64,
    observed_rows: usize,
    market_count: usize,
    token_count: usize,
    event_counts: &'a BTreeMap<String, usize>,
    event_type_events_per_sec: &'a BTreeMap<String, f64>,
    event_type_events_per_market: &'a BTreeMap<String, f64>,
    market_events_per_sec_p50_p95_p99: [Option<f64>; 3],
    token_events_per_sec_p50_p95_p99: [Option<f64>; 3],
    calendar_events_per_second_p50_p95_p99_peak: [Option<u64>; 4],
    active_events_per_second_p50_p95_p99_peak: [Option<u64>; 4],
    calendar_simultaneous_markets_p50_p95_p99_peak: [Option<u64>; 4],
    active_simultaneous_markets_p50_p95_p99_peak: [Option<u64>; 4],
    quiet_seconds_p50_p95_p99_max: [Option<u64>; 4],
    burst_event_counts_p50_p95_p99_max: [Option<u64>; 4],
    burst_seconds_p50_p95_p99_max: [Option<u64>; 4],
    inter_event_gap_ms_p50_p95_p99_max: [Option<u64>; 4],
    events_per_second_p50_p95_p99_max: [Option<u64>; 4],
    simultaneous_markets_per_second_p50_p95_p99_max: [Option<u64>; 4],
    gap_rows: usize,
}

#[derive(Serialize)]
struct TraceRow {
    at_us: i64,
    event_type: String,
    market: u32,
    token: u8,
    outcome: Option<String>,
}

struct Row {
    at_us: i64,
    ingest_seq: i64,
    event_id: String,
    event_type: String,
    market: String,
    token: String,
    outcome: Option<String>,
}

#[derive(Deserialize)]
struct SealMeta {
    sha256: String,
    bytes: u64,
}

fn seal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".seal.json");
    PathBuf::from(name)
}

fn verify_seal(path: &Path) -> Result<(), String> {
    let seal_path = seal_path(path);
    let seal: SealMeta = serde_json::from_slice(
        &fs::read(&seal_path).map_err(|error| format!("{}: {error}", seal_path.display()))?,
    )
    .map_err(|error| format!("{}: {error}", seal_path.display()))?;
    let mut reader = BufReader::new(File::open(path).map_err(|error| error.to_string())?);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    let mut bytes = 0u64;
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        bytes = bytes.saturating_add(count as u64);
    }
    let hash = hex::encode(hasher.finalize());
    if hash != seal.sha256 || bytes != seal.bytes {
        return Err(format!(
            "Capture V2 seal verification failed for {}",
            path.display()
        ));
    }
    Ok(())
}

fn collect_part(path: &Path, rows: &mut Vec<Row>) -> Result<(), String> {
    let seal = seal_path(path);
    if !seal.is_file() {
        return Err(format!("{} has no seal sidecar", path.display()));
    }
    verify_seal(path)?;
    let file = File::open(path).map_err(|error| error.to_string())?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|error| error.to_string())?
        .build()
        .map_err(|error| error.to_string())?;
    for batch in reader {
        let batch = batch.map_err(|error| error.to_string())?;
        for event in events_from_batch(&batch)? {
            if event.provenance != "OBSERVED" {
                continue;
            }
            let market = event
                .condition_id
                .clone()
                .or(event.market_id.clone())
                .unwrap_or_else(|| "__global__".into());
            let token = event.token_id.clone().unwrap_or_else(|| "__none__".into());
            rows.push(Row {
                at_us: event.timestamp_received_us,
                ingest_seq: event.ingest_seq,
                event_id: event.event_id,
                event_type: event.event_type,
                market,
                token,
                outcome: event.outcome,
            });
        }
    }
    Ok(())
}

fn percentile_u64(values: &mut [u64]) -> [Option<u64>; 4] {
    if values.is_empty() {
        return [None; 4];
    }
    values.sort_unstable();
    [50usize, 95, 99, 100].map(|p| {
        values
            .get((values.len() * p).div_ceil(100).saturating_sub(1))
            .copied()
    })
}

fn percentile_f64(mut values: Vec<f64>) -> [Option<f64>; 3] {
    if values.is_empty() {
        return [None; 3];
    }
    values.sort_by(f64::total_cmp);
    [50usize, 95, 99].map(|p| {
        values
            .get((values.len() * p).div_ceil(100).saturating_sub(1))
            .copied()
    })
}

fn second_distributions(
    per_second: &BTreeMap<i64, (usize, BTreeSet<String>)>,
    seconds: i64,
) -> (
    Vec<u64>,
    Vec<u64>,
    Vec<u64>,
    Vec<u64>,
    Vec<u64>,
    Vec<u64>,
    Vec<u64>,
) {
    let calendar = (0..seconds.max(1))
        .map(|second| per_second.get(&second).map_or(0, |bucket| bucket.0 as u64))
        .collect::<Vec<_>>();
    let markets = (0..seconds.max(1))
        .map(|second| {
            per_second
                .get(&second)
                .map_or(0, |bucket| bucket.1.len() as u64)
        })
        .collect::<Vec<_>>();
    let active = calendar
        .iter()
        .copied()
        .filter(|count| *count > 0)
        .collect();
    let active_markets = markets.iter().copied().filter(|count| *count > 0).collect();
    let mut bursts = Vec::new();
    let mut burst_seconds = Vec::new();
    let mut quiet = Vec::new();
    let mut active_run = 0u64;
    let mut active_seconds = 0u64;
    let mut quiet_run = 0u64;
    for count in &calendar {
        if *count > 0 {
            active_run += *count;
            if quiet_run > 0 {
                quiet.push(quiet_run);
                quiet_run = 0;
            }
            active_seconds += 1;
        } else {
            if active_run > 0 {
                bursts.push(active_run);
                active_run = 0;
                burst_seconds.push(active_seconds);
                active_seconds = 0;
            }
            quiet_run += 1;
        }
    }
    if active_run > 0 {
        bursts.push(active_run);
        burst_seconds.push(active_seconds);
    }
    if quiet_run > 0 {
        quiet.push(quiet_run);
    }
    (
        calendar,
        active,
        markets,
        active_markets,
        quiet,
        bursts,
        burst_seconds,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_path_appends_to_the_parquet_filename() {
        assert_eq!(
            seal_path(Path::new("part.parquet")),
            PathBuf::from("part.parquet.seal.json")
        );
    }

    #[test]
    fn second_distributions_include_idle_seconds_and_report_bursts() {
        let buckets = BTreeMap::from([
            (0, (2, BTreeSet::from(["a".to_string()]))),
            (2, (1, BTreeSet::from(["b".to_string(), "c".to_string()]))),
        ]);
        let (calendar, active, markets, active_markets, quiet, bursts, burst_seconds) =
            second_distributions(&buckets, 3);
        assert_eq!(calendar, vec![2, 0, 1]);
        assert_eq!(active, vec![2, 1]);
        assert_eq!(markets, vec![1, 0, 2]);
        assert_eq!(active_markets, vec![1, 2]);
        assert_eq!(quiet, vec![1]);
        assert_eq!(bursts, vec![2, 1]);
        assert_eq!(burst_seconds, vec![1, 1]);
        assert_eq!(
            percentile_u64(&mut calendar.clone()),
            [Some(1), Some(2), Some(2), Some(2)]
        );
    }
}

fn usage() -> ! {
    eprintln!("usage: gdsm-profile OUTPUT.jsonl SEALED_PART.parquet [SEALED_PART.parquet ...]");
    std::process::exit(2);
}

fn main() -> Result<(), String> {
    let mut args = env::args_os().skip(1);
    let output = args.next().map(PathBuf::from).unwrap_or_else(|| usage());
    let inputs = args.map(PathBuf::from).collect::<Vec<_>>();
    if inputs.is_empty() {
        usage();
    }
    if inputs.iter().any(|path| path == &output) {
        return Err("output must not overwrite an input part".into());
    }

    let mut rows = Vec::new();
    for path in &inputs {
        collect_part(path, &mut rows)?;
    }
    // Global connection/session rows cannot be turned into market-data events.
    // Preserve only explicit gaps from that stream so the mock feed can exercise
    // reconnect behaviour; all other rows must resolve to a real token.
    rows.retain(|row| {
        row.event_type == "gap" || (row.market != "__global__" && row.token != "__none__")
    });
    rows.sort_by(|a, b| {
        (a.at_us, a.ingest_seq, &a.event_id).cmp(&(b.at_us, b.ingest_seq, &b.event_id))
    });
    if rows.is_empty() {
        return Err("the selected sealed parts contain no OBSERVED rows".into());
    }
    let first = rows.first().unwrap().at_us;
    let last = rows.last().unwrap().at_us;
    let duration = last.saturating_sub(first).max(1);
    let markets = rows
        .iter()
        .filter(|row| row.market != "__global__")
        .map(|row| row.market.clone())
        .collect::<BTreeSet<_>>();
    if markets.is_empty() {
        return Err("the selected parts contain no market-scoped OBSERVED token events".into());
    }
    let tokens = rows
        .iter()
        .filter(|row| row.token != "__none__")
        .map(|row| row.token.clone())
        .collect::<BTreeSet<_>>();
    let market_ids = markets
        .iter()
        .enumerate()
        .map(|(index, id)| (id.clone(), index as u32))
        .collect::<BTreeMap<_, _>>();
    let mut market_tokens = BTreeMap::<String, BTreeSet<String>>::new();
    for row in &rows {
        if row.market == "__global__" || row.token == "__none__" {
            continue;
        }
        market_tokens
            .entry(row.market.clone())
            .or_default()
            .insert(row.token.clone());
    }
    let token_slots = market_tokens
        .iter()
        .flat_map(|(market, tokens)| {
            tokens
                .iter()
                .take(2)
                .enumerate()
                .map(move |(slot, token)| ((market.clone(), token.clone()), slot as u8))
        })
        .collect::<BTreeMap<_, _>>();

    let mut event_counts = BTreeMap::<String, usize>::new();
    let mut market_counts = BTreeMap::<String, usize>::new();
    let mut token_counts = BTreeMap::<String, usize>::new();
    let mut per_second = BTreeMap::<i64, (usize, BTreeSet<String>)>::new();
    let mut gaps = Vec::with_capacity(rows.len().saturating_sub(1));
    let mut previous_at = None;
    let mut gap_rows = 0;
    for row in &rows {
        *event_counts.entry(row.event_type.clone()).or_default() += 1;
        if row.market != "__global__" {
            *market_counts.entry(row.market.clone()).or_default() += 1;
        }
        if row.token != "__none__" {
            *token_counts.entry(row.token.clone()).or_default() += 1;
        }
        let second = row.at_us.saturating_sub(first).div_euclid(1_000_000);
        let bucket = per_second.entry(second).or_default();
        bucket.0 += 1;
        if row.market != "__global__" {
            bucket.1.insert(row.market.clone());
        }
        if row.event_type == "gap" {
            gap_rows += 1;
        }
        if let Some(previous) = previous_at.replace(row.at_us) {
            gaps.push(row.at_us.saturating_sub(previous).max(0) as u64 / 1_000);
        }
    }
    let seconds = last.saturating_sub(first).div_euclid(1_000_000) + 1;
    let market_rate = percentile_f64(
        market_counts
            .values()
            .map(|count| *count as f64 / seconds.max(1) as f64)
            .collect(),
    );
    let token_rate = percentile_f64(
        token_counts
            .values()
            .map(|count| *count as f64 / seconds.max(1) as f64)
            .collect(),
    );
    let elapsed_secs = seconds.max(1) as f64;
    let event_type_events_per_sec = event_counts
        .iter()
        .map(|(kind, count)| (kind.clone(), *count as f64 / elapsed_secs))
        .collect::<BTreeMap<_, _>>();
    let event_type_events_per_market = event_counts
        .iter()
        .map(|(kind, count)| (kind.clone(), *count as f64 / markets.len().max(1) as f64))
        .collect::<BTreeMap<_, _>>();
    let (
        mut events_per_second,
        mut active_events_per_second,
        mut simultaneous_markets,
        mut active_simultaneous_markets,
        mut quiet,
        mut bursts,
        mut burst_seconds,
    ) = second_distributions(&per_second, seconds);
    let event_rate = percentile_u64(&mut events_per_second);
    let active_event_rate = percentile_u64(&mut active_events_per_second);
    let concurrent_rate = percentile_u64(&mut simultaneous_markets);
    let active_concurrent_rate = percentile_u64(&mut active_simultaneous_markets);
    let quiet_rate = percentile_u64(&mut quiet);
    let burst_rate = percentile_u64(&mut bursts);
    let burst_duration_rate = percentile_u64(&mut burst_seconds);
    let inter_event_gaps = percentile_u64(&mut gaps);
    let source_parts = inputs
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>();
    let header = TraceHeader {
        kind: "gdsm_capture_v2_trace",
        schema_version: 2,
        source_parts: &source_parts,
        first_received_us: first,
        last_received_us: last,
        duration_us: duration,
        observed_rows: rows.len(),
        market_count: markets.len(),
        token_count: tokens.len(),
        event_counts: &event_counts,
        event_type_events_per_sec: &event_type_events_per_sec,
        event_type_events_per_market: &event_type_events_per_market,
        market_events_per_sec_p50_p95_p99: market_rate,
        token_events_per_sec_p50_p95_p99: token_rate,
        calendar_events_per_second_p50_p95_p99_peak: event_rate,
        active_events_per_second_p50_p95_p99_peak: active_event_rate,
        calendar_simultaneous_markets_p50_p95_p99_peak: concurrent_rate,
        active_simultaneous_markets_p50_p95_p99_peak: active_concurrent_rate,
        quiet_seconds_p50_p95_p99_max: quiet_rate,
        burst_event_counts_p50_p95_p99_max: burst_rate,
        burst_seconds_p50_p95_p99_max: burst_duration_rate,
        inter_event_gap_ms_p50_p95_p99_max: inter_event_gaps,
        events_per_second_p50_p95_p99_max: event_rate,
        simultaneous_markets_per_second_p50_p95_p99_max: concurrent_rate,
        gap_rows,
    };

    if let Some(parent) = output.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let observed_rows = rows.len();
    let file = File::create(&output).map_err(|error| error.to_string())?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer(&mut writer, &header).map_err(|error| error.to_string())?;
    writer.write_all(b"\n").map_err(|error| error.to_string())?;
    for row in rows {
        let trace = TraceRow {
            at_us: row.at_us.saturating_sub(first),
            event_type: row.event_type,
            market: market_ids.get(&row.market).copied().unwrap_or(0),
            token: token_slots
                .get(&(row.market.clone(), row.token.clone()))
                .copied()
                .unwrap_or(0),
            outcome: row.outcome,
        };
        serde_json::to_writer(&mut writer, &trace).map_err(|error| error.to_string())?;
        writer.write_all(b"\n").map_err(|error| error.to_string())?;
    }
    writer.flush().map_err(|error| error.to_string())?;
    eprintln!(
        "wrote {} observed events across {} markets / {} tokens to {}",
        observed_rows,
        markets.len(),
        tokens.len(),
        output.display()
    );
    Ok(())
}
