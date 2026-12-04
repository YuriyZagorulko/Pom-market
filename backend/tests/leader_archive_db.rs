//! Leader-trade manifest stays off the live and paper ledgers. pommarket_test only.

mod test_support;

use pommarket::backtest::{
    archive_leader_trades, get_archive, upsert_archive, ArchiveRequest, ScriptedPages, TradePage,
};
use pommarket::db::{connect, migrate};
use serde_json::json;
use test_support::assert_test_database_url;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(
        url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"),
        "refusing non-local database url"
    );
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn leader_archive_manifest_does_not_touch_live_fills() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let version: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 43 AND success")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(version, 1);
    let fills_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills")
        .fetch_one(&pool)
        .await
        .unwrap();
    let orders_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
        .fetch_one(&pool)
        .await
        .unwrap();

    let dir = std::env::temp_dir().join(format!("leader-db-{}", uuid::Uuid::new_v4()));
    let wallet = "0x770aa4475a0a99a630ea38b147fac051deda1151";
    let row = json!({
        "proxy_wallet": wallet,
        "condition_id": "0xabc",
        "token_id": "11",
        "outcome": "Yes",
        "outcome_index": 0,
        "side": "BUY",
        "price": "0.40",
        "size": "2",
        "timestamp": 1795830000,
        "transaction_hash": "0xabc"
    });
    let mut source = ScriptedPages {
        steps: vec![Ok(TradePage {
            rows: vec![row],
            next_cursor: None,
        })],
        calls: 0,
        unavailable: false,
    };
    let request = ArchiveRequest {
        wallet: wallet.into(),
        start_s: 1_795_000_000,
        end_s: 1_796_000_000,
        detection_lag_ms: 1_000,
        cache_dir: dir.clone(),
        max_pages: None,
    };
    let outcome = archive_leader_trades(&mut source, &request).await;
    assert_eq!(outcome.status, "complete");
    upsert_archive(
        &pool,
        wallet,
        request.start_s,
        request.end_s,
        request.detection_lag_ms,
        &outcome,
    )
    .await
    .unwrap();
    upsert_archive(
        &pool,
        wallet,
        request.start_s,
        request.end_s,
        request.detection_lag_ms,
        &outcome,
    )
    .await
    .unwrap();
    let stored = get_archive(
        &pool,
        wallet,
        request.start_s,
        request.end_s,
        request.detection_lag_ms,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(stored.status, "complete");
    assert_eq!(stored.row_count, 1);
    let copies: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM leader_trade_archives WHERE wallet = $1 AND period_start_s = $2 AND detection_lag_ms = $3",
    )
    .bind(wallet)
    .bind(request.start_s)
    .bind(request.detection_lag_ms)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(copies, 1);
    let fills_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills")
        .fetch_one(&pool)
        .await
        .unwrap();
    let orders_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(fills_before, fills_after);
    assert_eq!(orders_before, orders_after);
    let _ = std::fs::remove_dir_all(dir);
}
