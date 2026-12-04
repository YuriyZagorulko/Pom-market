//! Read and check a leader-trade Parquet archive. This binary does not trade and does not call the execution engine.

use std::env;
use std::path::PathBuf;

use pommarket::backtest::{
    archive_leader_trades, inspect_archive, sample_transactions, upsert_archive,
    verify_fills_against_receipt, ArchiveRequest, DataApiTrades,
};
use pommarket::db::connect;
use serde_json::{json, Value};

#[tokio::main]
async fn main() {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let mut wallet = String::new();
    let mut start_s = 0i64;
    let mut end_s = 0i64;
    let mut lag_ms = 0i64;
    let mut cache = PathBuf::from("var/backtest-cache");
    let mut database_url = None;
    let mut tx = None;
    let mut base = "https://data-api.polymarket.com".to_string();
    let mut max_pages = None;
    let rest: Vec<String> = args.collect();
    let mut i = 0;
    while i < rest.len() {
        let key = rest[i].as_str();
        let value = rest.get(i + 1).map(String::as_str).unwrap_or("");
        match key {
            "--wallet" => wallet = value.to_ascii_lowercase(),
            "--start" => start_s = value.parse().unwrap_or(0),
            "--end" => end_s = value.parse().unwrap_or(0),
            "--lag-ms" => lag_ms = value.parse().unwrap_or(0),
            "--cache" => cache = PathBuf::from(value),
            "--database-url" => database_url = Some(value.to_string()),
            "--tx" => tx = Some(value.to_string()),
            "--base" => base = value.to_string(),
            "--max-pages" => max_pages = value.parse().ok(),
            _ => {}
        }
        i += 2;
    }
    match command.as_str() {
        "archive" => {
            let mut source = DataApiTrades::open(&base, &wallet, start_s, end_s);
            let request = ArchiveRequest {
                wallet: wallet.clone(),
                start_s,
                end_s,
                detection_lag_ms: lag_ms,
                cache_dir: cache.clone(),
                max_pages,
            };
            let outcome = archive_leader_trades(&mut source, &request).await;
            if let Some(url) = database_url {
                match connect(&url).await {
                    Ok(pool) => {
                        if let Err(err) =
                            upsert_archive(&pool, &wallet, start_s, end_s, lag_ms, &outcome).await
                        {
                            eprintln!("manifest not written: {err}");
                        }
                    }
                    Err(err) => eprintln!("manifest database unavailable: {err}"),
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&outcome).unwrap_or_else(|_| "{}".into())
            );
        }
        "inspect" => {
            let dir = cache
                .join("v1")
                .join("provider=polymarket_data_api")
                .join("dataset=leader_trades")
                .join(format!("wallet={wallet}"))
                .join(format!("start={start_s}"))
                .join(format!("end={end_s}"))
                .join(format!("lag_ms={lag_ms}"));
            match inspect_archive(&dir) {
                Ok(report) => println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
                ),
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
            }
        }
        "chain" => {
            let dir = cache
                .join("v1")
                .join("provider=polymarket_data_api")
                .join("dataset=leader_trades")
                .join(format!("wallet={wallet}"))
                .join(format!("start={start_s}"))
                .join(format!("end={end_s}"))
                .join(format!("lag_ms={lag_ms}"));
            let samples = if let Some(hash) = tx {
                vec![(hash, receipt_rows_from_arg(&rest))]
            } else {
                sample_transactions(&dir, 4).unwrap_or_default()
            };
            let mut reports = Vec::new();
            for (hash, rows) in samples {
                match fetch_receipt(&hash).await {
                    Ok(receipt) => {
                        let checks = verify_fills_against_receipt(&rows, &receipt);
                        reports.push(json!({
                            "tx": hash,
                            "checks": checks,
                            "order_filled_logs": receipt.get("logs").and_then(|v| v.as_array()).map(|logs| logs.iter().filter(|log| log.pointer("/topics/0").and_then(|v| v.as_str()).unwrap_or("").eq_ignore_ascii_case("0xd543adfd945773f1a62f74f0ee55a5e3b9b1a28262980ba90b1a89f2ea84d8ee")).count()).unwrap_or(0)
                        }));
                    }
                    Err(err) => reports.push(json!({"tx": hash, "error": err})),
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&reports).unwrap_or_else(|_| "[]".into())
            );
        }
        _ => {
            eprintln!("usage: leader-archive-check archive|inspect|chain --wallet 0x... --start S --end E --lag-ms N --cache DIR");
            std::process::exit(2);
        }
    }
}

fn receipt_rows_from_arg(args: &[String]) -> Vec<Value> {
    args.windows(2)
        .find(|pair| pair[0] == "--rows")
        .map(|pair| serde_json::from_str(&pair[1]).unwrap_or_default())
        .unwrap_or_default()
}

async fn fetch_receipt(tx: &str) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|err| err.to_string())?;
    let body = json!({"jsonrpc":"2.0","id":1,"method":"eth_getTransactionReceipt","params":[tx]});
    let response = client
        .post("https://polygon-bor-rpc.publicnode.com")
        .json(&body)
        .send()
        .await
        .map_err(|_| "polygon rpc failed".to_string())?;
    let payload: Value = response.json().await.map_err(|err| err.to_string())?;
    payload
        .get("result")
        .cloned()
        .ok_or_else(|| "receipt missing".into())
}
