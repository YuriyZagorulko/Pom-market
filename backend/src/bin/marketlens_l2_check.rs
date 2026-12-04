//! Check a Marketlens L2 archive. This binary does not trade and does not call `run_backtest`.
//! The API key is read from MARKETLENS_API_KEY and is not printed.

use std::env;
use std::path::{Path, PathBuf};

use pommarket::backtest::{
    archive_market, dry_run, ingest_local, key_status, prepare_engine_events, replay_file,
    DryRequest, FetchRequest, MarketMeta, MarketlensHttp,
};

#[tokio::main]
async fn main() {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    let flag = |name: &str| -> String {
        rest.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
            .unwrap_or_default()
    };
    let cache = PathBuf::from(if flag("--cache").is_empty() {
        "var/backtest-cache".into()
    } else {
        flag("--cache")
    });
    let base = if flag("--base").is_empty() {
        "https://api.marketlens.trade/v1".into()
    } else {
        flag("--base")
    };
    let key = env::var("MARKETLENS_API_KEY").unwrap_or_default();
    match command.as_str() {
        "key-check" => {
            if key.is_empty() {
                println!("{}", serde_json::json!({"key": "missing"}));
                return;
            }
            match MarketlensHttp::open(&base, &key) {
                Ok(mut http) => println!(
                    "{}",
                    serde_json::json!({"key": key_status(&mut http).await})
                ),
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
            }
        }
        "dry-run" => {
            let request = DryRequest {
                series_id: flag("--series"),
                after_ms: flag("--after").parse().unwrap_or(0),
                before_ms: flag("--before").parse().unwrap_or(0),
                coalesce: flag("--coalesce") != "false",
                max_rows: flag("--max-rows").parse().unwrap_or(200_000),
            };
            match open_http(&base, &key).await {
                Ok(mut http) => match dry_run(&mut http, &request).await {
                    Ok(quote) => println!(
                        "{}",
                        serde_json::to_string_pretty(&quote).unwrap_or_else(|_| "{}".into())
                    ),
                    Err(err) => fail(&err),
                },
                Err(err) => fail(&err),
            }
        }
        "fetch" => {
            let request = FetchRequest {
                market_id: flag("--market"),
                cache_dir: cache,
                coalesce: flag("--coalesce") != "false",
                max_bytes: flag("--max-bytes").parse().unwrap_or(25_000_000),
                quoted_rows: flag("--quoted-rows").parse().ok(),
                max_rows: flag("--max-rows").parse().unwrap_or(200_000),
            };
            match open_http(&base, &key).await {
                Ok(mut http) => {
                    let outcome = archive_market(&mut http, &request).await;
                    let code = if outcome.status == "complete" || outcome.status == "partial" {
                        0
                    } else {
                        1
                    };
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| "{}".into())
                    );
                    std::process::exit(code);
                }
                Err(err) => fail(&err),
            }
        }
        "ingest" => {
            let request = FetchRequest {
                market_id: flag("--market"),
                cache_dir: cache.clone(),
                coalesce: flag("--coalesce") != "false",
                max_bytes: flag("--max-bytes").parse().unwrap_or(25_000_000),
                quoted_rows: flag("--quoted-rows").parse().ok(),
                max_rows: flag("--max-rows").parse().unwrap_or(i64::MAX),
            };
            let meta = meta_from_flags(&flag);
            let outcome = ingest_local(Path::new(&flag("--source")), &request, &meta);
            print_outcome(&cache, &request, &meta, &outcome);
        }
        "replay" => {
            let coalesce = if flag("--coalesce") == "false" { 0 } else { 1 };
            let path = cache
                .join("v1")
                .join("provider=marketlens")
                .join("dataset=l2")
                .join(format!("market={}", flag("--market")))
                .join(format!("coalesce={coalesce}"))
                .join("normalized.parquet");
            match replay_file(&path) {
                Ok(report) => println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
                ),
                Err(err) => fail(&err),
            }
        }
        _ => {
            eprintln!("usage: marketlens-l2-check key-check|dry-run|fetch|ingest|replay");
            std::process::exit(2);
        }
    }
}

fn meta_from_flags(flag: &dyn Fn(&str) -> String) -> MarketMeta {
    let text = |name: &str| {
        let value = flag(name);
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    };
    MarketMeta {
        market_id: flag("--market"),
        question: text("--question"),
        condition_id: text("--condition"),
        token_id: text("--token"),
        winner_token: text("--winner"),
        winning_outcome: text("--winning"),
        resolved_at_ms: flag("--resolved-at").parse().ok(),
        open_time_ms: None,
        close_time_ms: None,
        tick_size_raw: None,
    }
}

fn print_outcome(
    cache: &Path,
    request: &FetchRequest,
    meta: &MarketMeta,
    outcome: &pommarket::backtest::L2Outcome,
) {
    println!(
        "{}",
        serde_json::to_string_pretty(outcome).unwrap_or_else(|_| "{}".into())
    );
    if outcome.status == "complete" || outcome.status == "partial" {
        let path = cache
            .join("v1")
            .join("provider=marketlens")
            .join("dataset=l2")
            .join(format!("market={}", request.market_id))
            .join(format!("coalesce={}", if request.coalesce { 1 } else { 0 }))
            .join("normalized.parquet");
        if let Ok(events) = prepare_engine_events(&path, meta) {
            println!("{}", serde_json::json!({"engine_events": events.len()}));
        }
    }
    if outcome.status != "complete" && outcome.status != "partial" {
        std::process::exit(1);
    }
}

async fn open_http(base: &str, key: &str) -> Result<MarketlensHttp, String> {
    if key.is_empty() {
        return Err("not_configured".into());
    }
    MarketlensHttp::open(base, key)
}

fn fail(err: &str) {
    eprintln!("{err}");
    std::process::exit(1);
}
