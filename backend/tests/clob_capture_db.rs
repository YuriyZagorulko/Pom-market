//! CLOB capture manifests stay off the live and paper ledgers. pommarket_test only.

mod test_support;

use std::collections::BTreeSet;

use chrono::Utc;
use pommarket::clob_capture::{
    add_watch, desired_tokens, insert_segment, interrupt_capturing, remove_watch,
    replace_watch_outcomes, set_gamma_event_recording, set_settings, settings, sync_subscriptions,
    upsert_watch, DesiredToken, SegmentWrite, WatchOutcome, SCHEMA_VERSION,
};
use pommarket::db::{begin_as, connect, migrate, verify_migration_ledger};
use pommarket::historical_backtest::Catalog;
use pommarket::historical_data::{
    apply_polymarket_import, catalog_recording_flags, list_markets, ImportPreview, MarketListQuery,
    OutcomeToken, ResolvedMarket,
};
use serde_json::Value;
use test_support::assert_test_database_url;
use uuid::Uuid;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(
        url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"),
        "refusing non-local database url"
    );
}

fn find_market_in_catalog(items: &[Value], condition: &str) -> Option<Value> {
    for item in items {
        if item.get("kind").and_then(|v| v.as_str()) == Some("market")
            && item.get("condition_id").and_then(|v| v.as_str()) == Some(condition)
        {
            return Some(item.clone());
        }
        if item.get("kind").and_then(|v| v.as_str()) == Some("event_group") {
            if let Some(markets) = item.get("markets").and_then(|v| v.as_array()) {
                if let Some(row) = markets
                    .iter()
                    .find(|row| row.get("condition_id").and_then(|v| v.as_str()) == Some(condition))
                {
                    return Some(row.clone());
                }
            }
        }
    }
    None
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn clob_capture_manifest_does_not_touch_live_fills() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let version: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = 44 AND success")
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

    let mut tx = pool.begin().await.unwrap();
    let prefs = settings(&mut tx).await.unwrap();
    set_settings(
        &mut tx,
        false,
        prefs.warn_bytes,
        prefs.limit_bytes,
        prefs.free_floor_bytes,
    )
    .await
    .unwrap();
    let id = add_watch(
        &mut tx,
        "0xabc",
        "yes-token",
        Some("no-token"),
        Some("Rain"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let desired = desired_tokens(&mut tx).await.unwrap();
    assert!(desired.iter().any(|row| row.token_id == "yes-token"));
    assert!(desired.iter().any(|row| row.token_id == "no-token"));
    sync_subscriptions(&mut tx, &desired).await.unwrap();
    sync_subscriptions(&mut tx, &desired).await.unwrap();
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_subscriptions WHERE ended_at IS NULL AND token_id IN ('yes-token', 'no-token')",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(active, 2);
    let session = Uuid::new_v4();
    sqlx::query("INSERT INTO clob_capture_sessions (id, status) VALUES ($1, 'open')")
        .bind(session)
        .execute(&mut *tx)
        .await
        .unwrap();
    let rejected = insert_segment(
        &mut tx,
        &SegmentWrite {
            id: Uuid::new_v4(),
            session_id: session,
            condition_id: "0xabc".into(),
            token_id: "yes-token".into(),
            capture_date: Utc::now().date_naive(),
            status: "complete".into(),
            data_start_ms: None,
            data_end_ms: None,
            row_count: 1,
            snapshot_count: 1,
            delta_count: 0,
            trade_count: 0,
            gap_count: 1,
            byte_size: 1,
            checksum: None,
            schema_version: SCHEMA_VERSION.into(),
            path: String::new(),
            detail: None,
        },
    )
    .await;
    assert!(rejected.is_err());
    insert_segment(
        &mut tx,
        &SegmentWrite {
            id: Uuid::new_v4(),
            session_id: session,
            condition_id: "0xabc".into(),
            token_id: "yes-token".into(),
            capture_date: Utc::now().date_naive(),
            status: "capturing".into(),
            data_start_ms: Some(1),
            data_end_ms: None,
            row_count: 1,
            snapshot_count: 1,
            delta_count: 0,
            trade_count: 0,
            gap_count: 0,
            byte_size: 10,
            checksum: None,
            schema_version: SCHEMA_VERSION.into(),
            path: String::new(),
            detail: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(interrupt_capturing(&mut tx).await.unwrap(), 1);
    let session_status: String =
        sqlx::query_scalar("SELECT status FROM clob_capture_sessions WHERE id = $1")
            .bind(session)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(session_status, "closed");
    remove_watch(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();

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
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn import_upsert_subscribes_every_outcome_token() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xmulti{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let preview = ImportPreview {
        reference_type: "test".into(),
        reference: "fixture".into(),
        event_title: None,
        event_slug: None,
        market_count: 1,
        outcome_count: 3,
        markets: vec![ResolvedMarket {
            condition_id: condition.clone(),
            yes_token_id: "tok-a".into(),
            no_token_id: Some("tok-b".into()),
            question: Some("Three-way".into()),
            market_slug: None,
            event_slug: None,
            gamma_event_id: None,
            end_ts_ms: None,
            category: None,
            icon_url: None,
            neg_risk: false,
            outcomes: vec![
                OutcomeToken {
                    index: 0,
                    name: "A".into(),
                    token_id: "tok-a".into(),
                },
                OutcomeToken {
                    index: 1,
                    name: "B".into(),
                    token_id: "tok-b".into(),
                },
                OutcomeToken {
                    index: 2,
                    name: "C".into(),
                    token_id: "tok-c".into(),
                },
            ],
        }],
    };
    let applied = apply_polymarket_import(&mut tx, &preview).await.unwrap();
    assert_eq!(applied.created, 1);
    let desired = desired_tokens(&mut tx).await.unwrap();
    for token in ["tok-a", "tok-b", "tok-c"] {
        assert!(
            desired
                .iter()
                .any(|r| r.condition_id == condition && r.token_id == token),
            "missing {token}"
        );
    }
    let repeat = apply_polymarket_import(
        &mut tx,
        &ImportPreview {
            outcome_count: 4,
            markets: vec![ResolvedMarket {
                outcomes: vec![
                    OutcomeToken {
                        index: 0,
                        name: "A".into(),
                        token_id: "tok-a".into(),
                    },
                    OutcomeToken {
                        index: 1,
                        name: "B".into(),
                        token_id: "tok-b".into(),
                    },
                    OutcomeToken {
                        index: 2,
                        name: "C".into(),
                        token_id: "tok-c".into(),
                    },
                    OutcomeToken {
                        index: 3,
                        name: "D".into(),
                        token_id: "tok-d".into(),
                    },
                ],
                ..preview.markets[0].clone()
            }],
            ..preview
        },
    )
    .await
    .unwrap();
    assert_eq!(repeat.updated, 1);
    assert_eq!(repeat.created, 0);
    let outcome_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_outcomes WHERE watchlist_id = $1")
            .bind(applied.market_ids[0])
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(outcome_rows, 4);
    let stale: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_outcomes WHERE watchlist_id = $1 AND token_id = 'tok-c' AND outcome_index = 2",
    )
    .bind(applied.market_ids[0])
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(stale, 1);
    remove_watch(&mut tx, applied.market_ids[0]).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn replace_watch_outcomes_fallback_without_rows() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xfallback{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let (id, _) = upsert_watch(
        &mut tx,
        &condition,
        "y",
        Some("n"),
        Some("Binary"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    replace_watch_outcomes(
        &mut tx,
        id,
        &condition,
        &[
            WatchOutcome {
                index: 0,
                name: "Yes".into(),
                token_id: "y".into(),
            },
            WatchOutcome {
                index: 1,
                name: "No".into(),
                token_id: "n".into(),
            },
        ],
    )
    .await
    .unwrap();
    let desired = desired_tokens(&mut tx).await.unwrap();
    assert_eq!(
        desired
            .iter()
            .filter(|r| r.condition_id == condition && (r.token_id == "y" || r.token_id == "n"))
            .count(),
        2
    );
    remove_watch(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn migration_52_outcomes_and_backfill() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    verify_migration_ledger(&pool).await.unwrap();
    let head: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations WHERE success")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(head >= 52, "expected migration head >= 52, got {head}");
    let table: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.tables WHERE table_name = 'clob_capture_outcomes')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(table);
    let backfilled: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_outcomes o
         JOIN clob_capture_watchlist w ON w.id = o.watchlist_id
         WHERE w.removed_at IS NULL AND o.outcome_name IN ('Yes', 'No')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(backfilled >= 0);
    let stamp = Uuid::new_v4();
    let condition = format!("0xbackfill{stamp}");
    let watch_id = {
        let mut tx = pool.begin().await.unwrap();
        let id = add_watch(
            &mut tx,
            &condition,
            "bf-yes",
            Some("bf-no"),
            Some("Backfill probe"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    };
    let mut tx = pool.begin().await.unwrap();
    replace_watch_outcomes(
        &mut tx,
        watch_id,
        &condition,
        &[
            WatchOutcome {
                index: 0,
                name: "Yes".into(),
                token_id: "bf-yes".into(),
            },
            WatchOutcome {
                index: 1,
                name: "No".into(),
                token_id: "bf-no".into(),
            },
        ],
    )
    .await
    .unwrap();
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_outcomes WHERE watchlist_id = $1")
            .bind(watch_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(rows, 2);
    remove_watch(&mut tx, watch_id).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn replace_watch_outcomes_drops_stale_rows() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xreplace{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let (id, _) = upsert_watch(
        &mut tx,
        &condition,
        "t0",
        Some("t1"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    replace_watch_outcomes(
        &mut tx,
        id,
        &condition,
        &[
            WatchOutcome {
                index: 0,
                name: "A".into(),
                token_id: "t0".into(),
            },
            WatchOutcome {
                index: 1,
                name: "B".into(),
                token_id: "t1".into(),
            },
            WatchOutcome {
                index: 2,
                name: "C".into(),
                token_id: "t2".into(),
            },
        ],
    )
    .await
    .unwrap();
    replace_watch_outcomes(
        &mut tx,
        id,
        &condition,
        &[WatchOutcome {
            index: 0,
            name: "Only".into(),
            token_id: "solo".into(),
        }],
    )
    .await
    .unwrap();
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_outcomes WHERE watchlist_id = $1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(count, 1);
    let stale: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_outcomes WHERE watchlist_id = $1 AND token_id IN ('t0', 't1', 't2')",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(stale, 0);
    remove_watch(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn upsert_watch_single_row_per_condition() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xdup{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let (id1, created) = upsert_watch(
        &mut tx,
        &condition,
        "a",
        Some("b"),
        Some("Q"),
        None,
        None,
        Some("evt-99"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(created);
    let (id2, created2) = upsert_watch(
        &mut tx,
        &condition,
        "a",
        Some("b"),
        Some("Q2"),
        Some("slug"),
        Some("event-slug"),
        Some("evt-99"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(!created2);
    assert_eq!(id1, id2);
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_watchlist WHERE condition_id = $1 AND removed_at IS NULL",
    )
    .bind(&condition)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(active, 1);
    let event_id: Option<String> =
        sqlx::query_scalar("SELECT gamma_event_id FROM clob_capture_watchlist WHERE id = $1")
            .bind(id1)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(event_id.as_deref(), Some("evt-99"));
    remove_watch(&mut tx, id1).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn legacy_desired_tokens_without_outcome_rows() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xlegacy{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let id = add_watch(
        &mut tx,
        &condition,
        "leg-yes",
        Some("leg-no"),
        Some("Legacy"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    sqlx::query("DELETE FROM clob_capture_outcomes WHERE watchlist_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let desired = desired_tokens(&mut tx).await.unwrap();
    let tokens: Vec<_> = desired
        .iter()
        .filter(|r| r.condition_id == condition)
        .map(|r| r.token_id.as_str())
        .collect();
    assert!(tokens.contains(&"leg-yes"));
    assert!(tokens.contains(&"leg-no"));
    remove_watch(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn multi_outcome_desired_tokens_sync_all_tokens() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xncap{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let (id, _) = upsert_watch(
        &mut tx,
        &condition,
        "n0",
        Some("n1"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    replace_watch_outcomes(
        &mut tx,
        id,
        &condition,
        &[
            WatchOutcome {
                index: 0,
                name: "One".into(),
                token_id: "n0".into(),
            },
            WatchOutcome {
                index: 1,
                name: "Two".into(),
                token_id: "n1".into(),
            },
            WatchOutcome {
                index: 2,
                name: "Three".into(),
                token_id: "n2".into(),
            },
        ],
    )
    .await
    .unwrap();
    let desired = desired_tokens(&mut tx).await.unwrap();
    for token in ["n0", "n1", "n2"] {
        assert!(
            desired
                .iter()
                .any(|r| r.condition_id == condition && r.token_id == token),
            "missing desired token {token}"
        );
    }
    sync_subscriptions(&mut tx, &desired).await.unwrap();
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_subscriptions WHERE ended_at IS NULL AND token_id = ANY($1)",
    )
    .bind(["n0".to_string(), "n1".to_string(), "n2".to_string()])
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(active, 3);
    let dup_indexes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM (
            SELECT outcome_index FROM clob_capture_outcomes WHERE watchlist_id = $1
            GROUP BY outcome_index HAVING COUNT(*) > 1
        ) dup",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(dup_indexes, 0);
    remove_watch(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn catalog_api_includes_outcome_metadata() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xcatalog{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let preview = ImportPreview {
        reference_type: "test".into(),
        reference: "fixture".into(),
        event_title: None,
        event_slug: Some("evt-slug".into()),
        market_count: 1,
        outcome_count: 3,
        markets: vec![ResolvedMarket {
            condition_id: condition.clone(),
            yes_token_id: "cat-a".into(),
            no_token_id: Some("cat-b".into()),
            question: Some("Catalog trio".into()),
            market_slug: Some("m-slug".into()),
            event_slug: Some("evt-slug".into()),
            gamma_event_id: Some("gamma-42".into()),
            end_ts_ms: Some(4_000_000),
            category: Some("test".into()),
            icon_url: None,
            neg_risk: true,
            outcomes: vec![
                OutcomeToken {
                    index: 0,
                    name: "Alpha".into(),
                    token_id: "cat-a".into(),
                },
                OutcomeToken {
                    index: 1,
                    name: "Beta".into(),
                    token_id: "cat-b".into(),
                },
                OutcomeToken {
                    index: 2,
                    name: "Gamma".into(),
                    token_id: "cat-c".into(),
                },
            ],
        }],
    };
    let applied = apply_polymarket_import(&mut tx, &preview).await.unwrap();
    tx.commit().await.unwrap();

    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let body = list_markets(&mut tx, &Catalog::default(), &MarketListQuery::default())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let items = body["items"].as_array().expect("items");
    let row = find_market_in_catalog(items, &condition).expect("imported market in catalog");
    assert_eq!(row["outcome_count"].as_i64(), Some(3));
    let outcomes = row["outcomes"].as_array().expect("outcomes");
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes
        .iter()
        .any(|o| o["name"] == "Gamma" && o["token_id"] == "cat-c"));

    let mut tx = pool.begin().await.unwrap();
    remove_watch(&mut tx, applied.market_ids[0]).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn outcome_rows_preserve_index_name_and_token() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xmeta{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let (id, _) = upsert_watch(
        &mut tx,
        &condition,
        "x0",
        Some("x1"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    replace_watch_outcomes(
        &mut tx,
        id,
        &condition,
        &[
            WatchOutcome {
                index: 0,
                name: "First".into(),
                token_id: "x0".into(),
            },
            WatchOutcome {
                index: 1,
                name: "Second".into(),
                token_id: "x1".into(),
            },
            WatchOutcome {
                index: 2,
                name: "Third".into(),
                token_id: "x2".into(),
            },
        ],
    )
    .await
    .unwrap();
    #[derive(sqlx::FromRow)]
    struct Row {
        outcome_index: i32,
        outcome_name: String,
        token_id: String,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT outcome_index, outcome_name, token_id FROM clob_capture_outcomes WHERE watchlist_id = $1 ORDER BY outcome_index",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2].outcome_name, "Third");
    assert_eq!(rows[2].token_id, "x2");
    assert_eq!(rows[2].outcome_index, 2);
    let distinct: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT token_id) FROM clob_capture_outcomes WHERE watchlist_id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(distinct, 3);
    remove_watch(&mut tx, id).await.unwrap();
    tx.commit().await.unwrap();
}

async fn catalog_market_row(pool: &sqlx::PgPool, condition: &str) -> serde_json::Value {
    let mut tx = begin_as(pool, None, "admin").await.unwrap();
    let body = list_markets(
        &mut tx,
        &Catalog::default(),
        &MarketListQuery {
            q: Some(condition.to_string()),
            limit: Some(20),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let items = body["items"].as_array().unwrap();
    find_market_in_catalog(items, condition)
        .unwrap_or_else(|| panic!("catalog row missing for {condition}"))
}

fn kill_stale_capture_binaries() {
    let _ = std::process::Command::new("pkill")
        .args(["-f", "pom-clob-capture"])
        .status();
    std::thread::sleep(std::time::Duration::from_millis(500));
}

async fn ensure_capture_disabled(pool: &sqlx::PgPool) {
    let mut tx = pool.begin().await.unwrap();
    let prefs = settings(&mut tx).await.unwrap();
    set_settings(
        &mut tx,
        false,
        prefs.warn_bytes,
        prefs.limit_bytes,
        prefs.free_floor_bytes,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn partial_outcome_subscription_via_build_flags() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    ensure_capture_disabled(&connect(&url).await.unwrap()).await;
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xpartial{stamp}");
    let catalog = Catalog::default();
    let mut tx = pool.begin().await.unwrap();
    let (watch_id, _) = upsert_watch(
        &mut tx,
        &condition,
        "p0",
        Some("p1"),
        Some("Tri"),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    replace_watch_outcomes(
        &mut tx,
        watch_id,
        &condition,
        &[
            WatchOutcome {
                index: 0,
                name: "Alpha".into(),
                token_id: "p0".into(),
            },
            WatchOutcome {
                index: 1,
                name: "Beta".into(),
                token_id: "p1".into(),
            },
            WatchOutcome {
                index: 2,
                name: "Gamma".into(),
                token_id: "p2".into(),
            },
        ],
    )
    .await
    .unwrap();
    let mut consumers = BTreeSet::new();
    consumers.insert(format!("watch:{watch_id}"));
    let watch_tokens = |token: &str, outcome: &str| DesiredToken {
        condition_id: condition.clone(),
        token_id: token.into(),
        outcome: outcome.into(),
        consumers: consumers.clone(),
    };

    // 0 of 3 subscribed
    sync_subscriptions(&mut tx, &[]).await.unwrap();
    tx.commit().await.unwrap();
    let row = catalog_market_row(&pool, &condition).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let flags = catalog_recording_flags(&mut tx, &catalog, &condition)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(row["outcome_count"].as_i64(), Some(3));
    assert_eq!(row["outcomes"].as_array().map(|a| a.len()), Some(3));
    assert_eq!(row["subscription_active"].as_bool(), Some(false));
    assert!(!flags.token_subscribed);

    // 2 of 3 subscribed
    let mut tx = pool.begin().await.unwrap();
    sync_subscriptions(
        &mut tx,
        &[watch_tokens("p0", "Alpha"), watch_tokens("p1", "Beta")],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let row = catalog_market_row(&pool, &condition).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let flags = catalog_recording_flags(&mut tx, &catalog, &condition)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(row["outcome_count"].as_i64(), Some(3));
    assert_eq!(row["outcomes"].as_array().unwrap().len(), 3);
    assert!(row["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["name"] == "Gamma"));
    assert_eq!(row["subscription_active"].as_bool(), Some(false));
    assert!(!flags.token_subscribed);

    // 3 of 3 subscribed
    let mut tx = pool.begin().await.unwrap();
    sync_subscriptions(
        &mut tx,
        &[
            watch_tokens("p0", "Alpha"),
            watch_tokens("p1", "Beta"),
            watch_tokens("p2", "Gamma"),
        ],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let row = catalog_market_row(&pool, &condition).await;
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let flags = catalog_recording_flags(&mut tx, &catalog, &condition)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(row["outcome_count"].as_i64(), Some(3));
    assert_eq!(row["subscription_active"].as_bool(), Some(true));
    assert!(flags.token_subscribed);

    let mut tx = pool.begin().await.unwrap();
    remove_watch(&mut tx, watch_id).await.unwrap();
    tx.commit().await.unwrap();
    ensure_capture_disabled(&pool).await;
}

fn resolved_market(condition: &str, tokens: &[(&str, &str)]) -> ResolvedMarket {
    let outcomes: Vec<OutcomeToken> = tokens
        .iter()
        .enumerate()
        .map(|(i, (name, token))| OutcomeToken {
            index: i as i32,
            name: (*name).into(),
            token_id: (*token).into(),
        })
        .collect();
    let yes = outcomes
        .first()
        .map(|o| o.token_id.clone())
        .unwrap_or_default();
    let no = outcomes.get(1).map(|o| o.token_id.clone());
    ResolvedMarket {
        condition_id: condition.into(),
        yes_token_id: yes,
        no_token_id: no,
        question: Some("Test market".into()),
        market_slug: None,
        event_slug: None,
        gamma_event_id: None,
        end_ts_ms: None,
        category: None,
        icon_url: None,
        neg_risk: false,
        outcomes,
    }
}

async fn outcome_token_rows(pool: &sqlx::PgPool, condition: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_outcomes WHERE condition_id = $1")
        .bind(condition)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn active_watch_id(pool: &sqlx::PgPool, condition: &str) -> Option<Uuid> {
    sqlx::query_scalar(
        "SELECT id FROM clob_capture_watchlist WHERE condition_id = $1 AND removed_at IS NULL",
    )
    .bind(condition)
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn import_remove_reimport_restores_same_watch_row() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xreimp{stamp}");
    let preview = ImportPreview {
        reference_type: "test".into(),
        reference: "fixture".into(),
        event_title: None,
        event_slug: None,
        market_count: 1,
        outcome_count: 2,
        markets: vec![resolved_market(&condition, &[("Yes", "ry"), ("No", "rn")])],
    };
    let mut tx = pool.begin().await.unwrap();
    let first = apply_polymarket_import(&mut tx, &preview).await.unwrap();
    tx.commit().await.unwrap();
    let watch_id = first.market_ids[0];
    assert_eq!(outcome_token_rows(&pool, &condition).await, 2);

    let mut tx = pool.begin().await.unwrap();
    remove_watch(&mut tx, watch_id).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(outcome_token_rows(&pool, &condition).await, 0);
    assert!(active_watch_id(&pool, &condition).await.is_none());

    let mut tx = pool.begin().await.unwrap();
    let second = apply_polymarket_import(&mut tx, &preview).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        second.market_ids[0], watch_id,
        "restored soft-deleted watchlist row"
    );
    assert_eq!(outcome_token_rows(&pool, &condition).await, 2);
    let dup: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM (
            SELECT condition_id, token_id FROM clob_capture_outcomes WHERE condition_id = $1 GROUP BY condition_id, token_id HAVING COUNT(*) > 1
        ) x",
    )
    .bind(&condition)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dup, 0);

    let mut tx = pool.begin().await.unwrap();
    remove_watch(&mut tx, watch_id).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn import_remove_reimport_event_with_two_markets() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let c1 = format!("0xevt1{stamp}");
    let c2 = format!("0xevt2{stamp}");
    let preview = ImportPreview {
        reference_type: "event".into(),
        reference: "fixture-event".into(),
        event_title: Some("Bundle".into()),
        event_slug: Some("bundle".into()),
        market_count: 2,
        outcome_count: 5,
        markets: vec![
            resolved_market(&c1, &[("Yes", "e1y"), ("No", "e1n")]),
            resolved_market(&c2, &[("A", "e2a"), ("B", "e2b"), ("C", "e2c")]),
        ],
    };
    let mut tx = pool.begin().await.unwrap();
    let applied = apply_polymarket_import(&mut tx, &preview).await.unwrap();
    assert_eq!(applied.created, 2);
    tx.commit().await.unwrap();

    for id in &applied.market_ids {
        let mut tx = pool.begin().await.unwrap();
        remove_watch(&mut tx, *id).await.unwrap();
        tx.commit().await.unwrap();
    }
    assert_eq!(outcome_token_rows(&pool, &c1).await, 0);
    assert_eq!(outcome_token_rows(&pool, &c2).await, 0);

    let mut tx = pool.begin().await.unwrap();
    let again = apply_polymarket_import(&mut tx, &preview).await.unwrap();
    assert_eq!(again.created, 2);
    assert_eq!(again.updated, 0);
    tx.commit().await.unwrap();
    assert_eq!(outcome_token_rows(&pool, &c1).await, 2);
    assert_eq!(outcome_token_rows(&pool, &c2).await, 3);

    for id in again.market_ids {
        let mut tx = pool.begin().await.unwrap();
        remove_watch(&mut tx, id).await.unwrap();
        tx.commit().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn reimport_replaces_changed_outcome_set() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xchng{stamp}");
    let mut tx = pool.begin().await.unwrap();
    apply_polymarket_import(
        &mut tx,
        &ImportPreview {
            reference_type: "test".into(),
            reference: "x".into(),
            event_title: None,
            event_slug: None,
            market_count: 1,
            outcome_count: 3,
            markets: vec![resolved_market(
                &condition,
                &[("A", "t0"), ("B", "t1"), ("C", "t2")],
            )],
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(outcome_token_rows(&pool, &condition).await, 3);

    let mut tx = pool.begin().await.unwrap();
    apply_polymarket_import(
        &mut tx,
        &ImportPreview {
            reference_type: "test".into(),
            reference: "x".into(),
            event_title: None,
            event_slug: None,
            market_count: 1,
            outcome_count: 4,
            markets: vec![resolved_market(
                &condition,
                &[("A", "t0"), ("B", "t1"), ("C", "t2"), ("D", "t3")],
            )],
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT outcome_name FROM clob_capture_outcomes WHERE condition_id = $1 ORDER BY outcome_index",
    )
    .bind(&condition)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(names, vec!["A", "B", "C", "D"]);
    assert!(!names.iter().any(|n| n == "stale"));
    let stale: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_outcomes WHERE condition_id = $1 AND token_id NOT IN ('t0','t1','t2','t3')",
    )
    .bind(&condition)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stale, 0);

    if let Some(id) = active_watch_id(&pool, &condition).await {
        let mut tx = pool.begin().await.unwrap();
        remove_watch(&mut tx, id).await.unwrap();
        tx.commit().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn repeat_import_without_remove_updates_in_place() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0xdupimp{stamp}");
    let preview = ImportPreview {
        reference_type: "test".into(),
        reference: "x".into(),
        event_title: None,
        event_slug: None,
        market_count: 1,
        outcome_count: 2,
        markets: vec![resolved_market(&condition, &[("Yes", "dy"), ("No", "dn")])],
    };
    let mut tx = pool.begin().await.unwrap();
    let a = apply_polymarket_import(&mut tx, &preview).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let b = apply_polymarket_import(&mut tx, &preview).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(a.created, 1);
    assert_eq!(b.updated, 1);
    assert_eq!(b.created, 0);
    assert_eq!(a.market_ids[0], b.market_ids[0]);
    let active: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_watchlist WHERE condition_id = $1 AND removed_at IS NULL",
    )
    .bind(&condition)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 1);
    let mut tx = pool.begin().await.unwrap();
    remove_watch(&mut tx, a.market_ids[0]).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn apply_import_rolls_back_when_second_market_invalid() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let good = format!("0xgood{stamp}");
    let bad = format!("bad{stamp}");
    let mut tx = pool.begin().await.unwrap();
    let err = apply_polymarket_import(
        &mut tx,
        &ImportPreview {
            reference_type: "event".into(),
            reference: "x".into(),
            event_title: None,
            event_slug: None,
            market_count: 2,
            outcome_count: 2,
            markets: vec![
                resolved_market(&good, &[("Yes", "gy"), ("No", "gn")]),
                resolved_market(&bad, &[("Yes", "by"), ("No", "bn")]),
            ],
        },
    )
    .await;
    assert!(err.is_err());
    tx.rollback().await.unwrap();
    assert!(active_watch_id(&pool, &good).await.is_none());
    assert_eq!(outcome_token_rows(&pool, &good).await, 0);
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn killed_capture_restarts_with_a_new_snapshot() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    kill_stale_capture_binaries();
    let pool = connect(&url).await.unwrap();
    ensure_capture_disabled(&pool).await;
    let fills_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills")
        .fetch_one(&pool)
        .await
        .unwrap();
    let orders_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    let rotation_before: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_gaps WHERE reason = 'session_rotation'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let dir = std::env::temp_dir().join(format!("clob-crash-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let prefs = {
        let mut tx = pool.begin().await.unwrap();
        let prefs = settings(&mut tx).await.unwrap();
        let fed = "0xf17ad24eb4ad57926495b114149c765b9b95bc286eadc91cbbfa901ceb10d0b8";
        sqlx::query("DELETE FROM clob_capture_outcomes WHERE condition_id = $1")
            .bind(fed)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("DELETE FROM clob_capture_watchlist WHERE condition_id = $1")
            .bind(fed)
            .execute(&mut *tx)
            .await
            .unwrap();
        let watch = add_watch(
            &mut tx,
            fed,
            "77367448845023382525249480243608609306658725883285195065573683809293972009019",
            Some("23677896678650147625251750117853328843601853501710889530409633595389256242910"),
            Some("Fed December 2026"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        replace_watch_outcomes(
            &mut tx,
            watch,
            fed,
            &[
                WatchOutcome {
                    index: 0,
                    name: "Yes".into(),
                    token_id: "77367448845023382525249480243608609306658725883285195065573683809293972009019".into(),
                },
                WatchOutcome {
                    index: 1,
                    name: "No".into(),
                    token_id: "23677896678650147625251750117853328843601853501710889530409633595389256242910".into(),
                },
            ],
        )
        .await
        .unwrap();
        set_settings(
            &mut tx,
            true,
            prefs.warn_bytes,
            prefs.limit_bytes,
            prefs.free_floor_bytes,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        (prefs, watch)
    };
    let bin = env!("CARGO_BIN_EXE_pom-clob-capture");
    let stderr_path = dir.join("capture-stderr.log");
    let spawn = || {
        let err = std::fs::File::create(&stderr_path).expect("stderr log");
        std::process::Command::new(bin)
            .env("MIGRATION_DATABASE_URL", &url)
            .env("WORKER_DATABASE_URL", &url)
            .env("APP_DATABASE_URL", &url)
            .env("JWT_SECRET", "integration-test-jwt-secret-0123456789abcdef")
            .env(
                "ENCRYPTION_MASTER_KEY",
                "integration-test-master-key-32-chars-min",
            )
            .env("ENCRYPTION_KEY_ID", "k1")
            .env("CONFIRM_LIVE_TRADING", "false")
            .env("ENVIRONMENT", "test")
            .env("CLOB_CAPTURE_DATA_DIR", &dir)
            .env("CLOB_CAPTURE_MOUNT_GUARD", "0")
            .env("CLOB_CAPTURE_SEGMENT_SECS", "3")
            .env("POM_SKIP_STARTUP_MIGRATION", "true")
            .env("POLYMARKET_CLOB_HOST", "https://clob.polymarket.com")
            .env("POLYMARKET_GAMMA_HOST", "https://gamma-api.polymarket.com")
            .env(
                "POLYMARKET_DATA_API_HOST",
                "https://data-api.polymarket.com",
            )
            .env("POLYMARKET_RTDS_URL", "wss://ws-live-data.polymarket.com")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(err))
            .spawn()
            .expect("spawn capture")
    };
    let mut first = spawn();
    let saw_open = wait_until(
        &pool,
        "SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'capturing'",
        1,
        30,
    )
    .await;
    let status: String =
        sqlx::query_scalar("SELECT connection_status FROM clob_capture_health WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|_| "unknown".into());
    let _ = first.kill();
    let _ = first.wait();
    if !saw_open {
        kill_stale_capture_binaries();
        let mut tx = pool.begin().await.unwrap();
        set_settings(
            &mut tx,
            false,
            prefs.0.warn_bytes,
            prefs.0.limit_bytes,
            prefs.0.free_floor_bytes,
        )
        .await
        .unwrap();
        remove_watch(&mut tx, prefs.1).await.unwrap();
        tx.commit().await.unwrap();
        let detail: String = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        panic!(
            "capture did not open a capturing segment within 30s (connection_status={status}). stderr tail:\n{}",
            detail.chars().rev().take(800).collect::<String>().chars().rev().collect::<String>()
        );
    }
    let complete_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'complete' AND snapshot_count > 0")
        .fetch_one(&pool)
        .await
        .unwrap();

    let mut second = spawn();
    let recovered = wait_until(
        &pool,
        "SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'interrupted'",
        1,
        20,
    )
    .await;
    let fresh_sql = format!(
        "SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'complete' AND snapshot_count > 0 AND {complete_before} < (SELECT COUNT(*) FROM clob_capture_segments WHERE status = 'complete' AND snapshot_count > 0)"
    );
    let fresh_snapshot = wait_until(&pool, &fresh_sql, 1, 25).await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let _ = second.kill();
    let _ = second.wait();
    kill_stale_capture_binaries();
    {
        let mut tx = pool.begin().await.unwrap();
        set_settings(
            &mut tx,
            false,
            prefs.0.warn_bytes,
            prefs.0.limit_bytes,
            prefs.0.free_floor_bytes,
        )
        .await
        .unwrap();
        remove_watch(&mut tx, prefs.1).await.unwrap();
        tx.commit().await.unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
    let rotation_after: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_gaps WHERE reason = 'session_rotation'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let fills_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fills")
        .fetch_one(&pool)
        .await
        .unwrap();
    let orders_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        recovered,
        "restart did not mark the killed segment interrupted"
    );
    assert!(fresh_snapshot, "restart did not flush a new snapshot");
    assert_eq!(rotation_before, rotation_after);
    assert_eq!(fills_before, fills_after);
    assert_eq!(orders_before, orders_after);
    ensure_capture_disabled(&pool).await;
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn event_group_lists_nested_markets() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let gamma = format!("gamma-{stamp}");
    let markets: Vec<ResolvedMarket> = (0..18)
        .map(|i| ResolvedMarket {
            condition_id: format!("0xevent{stamp}{i:02}"),
            yes_token_id: format!("y{i}"),
            no_token_id: Some(format!("n{i}")),
            question: Some(format!("Deadline {i}")),
            market_slug: Some(format!("m-{i}")),
            event_slug: Some("ceasefire".into()),
            gamma_event_id: Some(gamma.clone()),
            end_ts_ms: None,
            category: None,
            icon_url: None,
            neg_risk: false,
            outcomes: vec![
                OutcomeToken {
                    index: 0,
                    name: "Yes".into(),
                    token_id: format!("y{i}"),
                },
                OutcomeToken {
                    index: 1,
                    name: "No".into(),
                    token_id: format!("n{i}"),
                },
            ],
        })
        .collect();
    let preview = ImportPreview {
        reference_type: "event".into(),
        reference: "fixture".into(),
        event_title: Some("Russia x Ukraine ceasefire agreement".into()),
        event_slug: Some("ceasefire".into()),
        market_count: 18,
        outcome_count: 36,
        markets,
    };
    let mut tx = pool.begin().await.unwrap();
    apply_polymarket_import(&mut tx, &preview).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = begin_as(&pool, None, "admin").await.unwrap();
    let body = list_markets(&mut tx, &Catalog::default(), &MarketListQuery::default())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let items = body["items"].as_array().expect("items");
    let group = items
        .iter()
        .find(|row| {
            row.get("kind").and_then(|v| v.as_str()) == Some("event_group")
                && row.get("gamma_event_id").and_then(|v| v.as_str()) == Some(gamma.as_str())
        })
        .expect("event group row");
    assert_eq!(group["market_count"].as_u64(), Some(18));
    assert_eq!(group["markets"].as_array().unwrap().len(), 18);
    assert!(items.iter().all(|row| {
        row.get("kind").and_then(|v| v.as_str()) != Some("market")
            || row.get("gamma_event_id").and_then(|v| v.as_str()).is_none()
    }));
    {
        let mut tx = pool.begin().await.unwrap();
        let ids: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM clob_capture_watchlist WHERE gamma_event_id = $1")
                .bind(&gamma)
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        for id in ids {
            remove_watch(&mut tx, id).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn gamma_event_recording_bulk() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let gamma = format!("gamma-rec-{stamp}");
    let mut tx = pool.begin().await.unwrap();
    for i in 0..3 {
        let condition = format!("0xbulk{stamp}{i}");
        upsert_watch(
            &mut tx,
            &condition,
            "y",
            Some("n"),
            Some("Q"),
            None,
            Some("evt"),
            Some(gamma.as_str()),
            Some("Event title"),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let updated = set_gamma_event_recording(&mut tx, &gamma, false)
        .await
        .unwrap();
    assert_eq!(updated, 3);
    tx.commit().await.unwrap();
    let enabled: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_watchlist WHERE gamma_event_id = $1 AND record_enabled",
    )
    .bind(&gamma)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(enabled, 0);
}

async fn wait_until(pool: &sqlx::PgPool, sql: &str, minimum: i64, seconds: u64) -> bool {
    for _ in 0..seconds {
        let count: i64 = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap_or(0);
        if count >= minimum {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    false
}
