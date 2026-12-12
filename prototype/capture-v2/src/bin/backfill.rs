//! Trade backfill. This binary does not open a market socket and does not
//! write a V1 capture directory.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use capture_v2::backfill::{
    progress_path, run, EventSink, HttpTrades, Limits, ManualClock, PageQuery, PageResponse,
    RealClock, TradePages,
};
use capture_v2::event::CaptureEvent;
use capture_v2::store::{Config, Store};
use capture_v2::BackfillError;

fn main() -> ExitCode {
    match run_main() {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("backfill failed: {err}");
            ExitCode::from(1)
        }
    }
}

fn run_main() -> Result<String, BackfillError> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let out = flag(&args, "--out").ok_or_else(|| BackfillError::Message("missing --out".into()))?;
    let condition = flag(&args, "--condition")
        .ok_or_else(|| BackfillError::Message("missing --condition".into()))?;
    let taker_only = flag(&args, "--taker-only")
        .map(|value| value == "true")
        .unwrap_or(true);
    let live = args.iter().any(|arg| arg == "--live");
    let fixture = flag(&args, "--fixture");
    if live && fixture.is_some() {
        return Err(BackfillError::Message(
            "pass either --fixture or --live".into(),
        ));
    }
    if !live && fixture.is_none() {
        return Err(BackfillError::Message(
            "pass --fixture <pages.json> or --live. Live capture is not started either way.".into(),
        ));
    }
    let root = PathBuf::from(out);
    let mut store =
        Store::open(Config::new(&root)).map_err(|err| BackfillError::Message(err.to_string()))?;
    let limits = Limits::default();
    let mut sink = StoreSink { store: &mut store };
    let report = if let Some(path) = fixture {
        let mut source = Fixture::load(&path)?;
        let mut clock = ManualClock::default();
        run(
            &root,
            &condition,
            taker_only,
            &limits,
            &mut source,
            &mut clock,
            &mut sink,
        )?
    } else {
        let base =
            flag(&args, "--base-url").unwrap_or_else(|| "https://data-api.polymarket.com".into());
        let mut source = HttpTrades { base };
        let mut clock = RealClock;
        run(
            &root,
            &condition,
            taker_only,
            &limits,
            &mut source,
            &mut clock,
            &mut sink,
        )?
    };
    drop(sink);
    let stats = store
        .shutdown()
        .map_err(|err| BackfillError::Message(err.to_string()))?;
    Ok(format!(
        "complete={} trades={} l2={} rows={} duplicates={} sealed_files={} progress={}",
        report.progress.complete,
        report.progress.trades,
        report.progress.l2,
        report.progress.rows_committed,
        report.progress.duplicates,
        stats.sealed_files,
        progress_path(&root, &condition, taker_only).display()
    ))
}

struct StoreSink<'a> {
    store: &'a mut Store,
}

impl EventSink for StoreSink<'_> {
    fn accept(&mut self, event: CaptureEvent) -> Result<(), BackfillError> {
        match self.store.push(event) {
            Ok(_) => Ok(()),
            Err(capture_v2::Error::Duplicate(id)) => {
                Err(BackfillError::Message(format!("duplicate {id}")))
            }
            Err(err) => Err(BackfillError::Message(err.to_string())),
        }
    }

    fn sync_accepted(&mut self) -> Result<(), BackfillError> {
        self.store
            .sync_durable()
            .map_err(|err| BackfillError::Message(err.to_string()))
    }
}

struct Fixture {
    pages: Vec<PageResponse>,
}

impl Fixture {
    fn load(path: &str) -> Result<Self, BackfillError> {
        let text =
            fs::read_to_string(path).map_err(|err| BackfillError::Message(err.to_string()))?;
        let pages: Vec<PageResponse> =
            serde_json::from_str(&text).map_err(|err| BackfillError::Message(err.to_string()))?;
        Ok(Self { pages })
    }
}

impl TradePages for Fixture {
    fn fetch(&mut self, _query: &PageQuery) -> Result<PageResponse, capture_v2::BackfillError> {
        if self.pages.is_empty() {
            return Err(capture_v2::BackfillError::Message(
                "fixture ran out of pages before has_more became false".into(),
            ));
        }
        Ok(self.pages.remove(0))
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}
