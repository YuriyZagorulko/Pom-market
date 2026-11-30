//! Unified historical catalog composition. Local pommarket_test only.

mod test_support;

use std::collections::BTreeSet;

use pommarket::clob_capture::add_watch;
use pommarket::db::{begin_as, connect, migrate};
use pommarket::historical_backtest::Catalog;
use pommarket::historical_data::unified_markets;
use test_support::assert_test_database_url;
use uuid::Uuid;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"), "refusing non-local database url");
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn unified_catalog_merges_watchlist_and_archive_without_duplicates() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0x{stamp:x}");
    let other = format!("0xarchive{}", &stamp.to_string()[..8]);
    {
        let mut tx = begin_as(&pool, None, "worker").await.unwrap();
        add_watch(&mut tx, &condition, "yes-a", Some("no-a"), Some("Listed"), None, None, None, None)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let catalog = Catalog {
        generated_at_ms: 1,
        indexed: true,
        segments: Default::default(),
        markets: [(
            other.clone(),
            pommarket::historical_backtest::MarketEntry {
                condition_id: other.clone(),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
    };
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let map = unified_markets(&mut tx, &catalog).await.unwrap();
    let listed = map.get(&condition).expect("watchlist market");
    assert!(listed.sources.contains("watchlist"));
    let archived = map.get(&other).expect("archive market");
    assert!(archived.sources.contains("archive"));
    assert!(!listed.sources.contains("archive"));
    assert!(!archived.sources.contains("watchlist"));
    tx.rollback().await.unwrap();
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    sqlx::query("UPDATE clob_capture_watchlist SET removed_at = now() WHERE condition_id = $1 AND removed_at IS NULL")
        .bind(&condition)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

#[test]
fn source_set_is_unique() {
    let mut set = BTreeSet::from(["watchlist".to_string(), "archive".to_string()]);
    set.insert("watchlist".into());
    assert_eq!(set.len(), 2);
}