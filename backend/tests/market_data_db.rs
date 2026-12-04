//! User market-data preferences stay isolated. pommarket_test only.

mod test_support;

use pommarket::clob_capture::market_data_store::{
    cleanup_plan, list_markets, remove_markets, save_market, save_rollups,
};
use pommarket::db::{begin_as, connect, migrate};
use test_support::assert_test_database_url;
use uuid::Uuid;

fn assert_local(url: &str) {
    assert_test_database_url(url);
    assert!(
        url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"),
        "refusing non-local database url"
    );
}

async fn insert_user(pool: &sqlx::PgPool, email: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO users (email, display_name, role, status) VALUES ($1, 'Market data', 'user', 'active') RETURNING id")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn users_keep_separate_preferences_and_shared_segments() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_local(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let stamp = Uuid::new_v4();
    let condition = format!("0x{stamp:x}");
    let user_a = insert_user(&pool, &format!("market-data-a-{stamp}@example.com")).await;
    let user_b = insert_user(&pool, &format!("market-data-b-{stamp}@example.com")).await;
    let kinds = vec!["book".into(), "last_trade_price".into()];
    {
        let mut tx = begin_as(&pool, Some(user_a), "user").await.unwrap();
        save_market(
            &mut tx,
            user_a,
            &condition,
            Some("Alpha"),
            Some("macro"),
            Some("yes"),
            None,
            false,
            &kinds,
            Some(7),
            true,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    {
        let mut tx = begin_as(&pool, Some(user_b), "user").await.unwrap();
        save_market(
            &mut tx,
            user_b,
            &condition,
            Some("Beta"),
            Some("macro"),
            Some("yes"),
            None,
            false,
            &kinds,
            None,
            true,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    sqlx::query(
        "INSERT INTO clob_capture_segments (condition_id, token_id, capture_date, status, data_start_ms, data_end_ms, row_count, byte_size, schema_version)
         VALUES ($1, 'yes', '2020-01-01', 'complete', 0, 10, 2, 100, 'clob-capture-1')",
    )
    .bind(&condition)
    .execute(&pool)
    .await
    .unwrap();
    let segment_id: Uuid =
        sqlx::query_scalar("SELECT id FROM clob_capture_segments WHERE condition_id = $1")
            .bind(&condition)
            .fetch_one(&pool)
            .await
            .unwrap();
    let point = vec![(
        "yes".into(),
        60_000_i64,
        0_i64,
        "mid".into(),
        "ok".into(),
        Some("0.41".into()),
    )];
    let mut tx = begin_as(&pool, None, "worker").await.unwrap();
    let first = save_rollups(&mut tx, segment_id, "abc", &point)
        .await
        .unwrap();
    let second = save_rollups(&mut tx, segment_id, "abc", &point)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(first, 1);
    assert_eq!(second, 0);

    let mut tx = begin_as(&pool, Some(user_a), "user").await.unwrap();
    let listed = list_markets(&mut tx, user_a, &condition, "", "", 50, 0)
        .await
        .unwrap();
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["question"], "Alpha");
    let plan = cleanup_plan(&mut tx, user_a, &condition).await.unwrap();
    assert_eq!(
        plan["delete_bytes"], 0,
        "the other user's forever policy keeps the shared segment"
    );
    let removed = remove_markets(&mut tx, user_a, &[condition.clone()])
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let foreign = remove_markets(&mut tx, user_a, std::slice::from_ref(&condition))
        .await
        .unwrap();
    assert_eq!(foreign, 0);
    tx.commit().await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.user_id', $1, true), set_config('app.role', 'user', true)")
        .bind(user_b.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SET LOCAL ROLE pommarket_app")
        .execute(&mut *tx)
        .await
        .unwrap();
    let visible: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM market_data_preferences")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(visible, 1);
    tx.commit().await.unwrap();

    sqlx::query("DELETE FROM clob_capture_segments WHERE condition_id = $1")
        .bind(&condition)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM market_data_preferences WHERE condition_id = $1")
        .bind(&condition)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id IN ($1, $2)")
        .bind(user_a)
        .bind(user_b)
        .execute(&pool)
        .await
        .unwrap();
}
