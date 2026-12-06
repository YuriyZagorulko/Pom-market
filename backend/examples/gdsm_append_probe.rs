//! Dev-only probe: time `append_decisions` at replay batch scale.
//!
//! Usage: cargo run --release --example gdsm_append_probe -- <database_url> <rows> [payload_kb]

use std::time::Instant;

use serde_json::json;

fn main() {
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("database_url");
    let rows: usize = args
        .next()
        .unwrap_or_else(|| "15000".into())
        .parse()
        .expect("rows");
    let payload_kb: usize = args
        .next()
        .unwrap_or_else(|| "8".into())
        .parse()
        .expect("payload_kb");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect(&url)
            .await
            .expect("connect");
        let user: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO users (email, password_hash, role, display_name, status)
             VALUES ($1, 'x', 'user', 'append-probe', 'active') RETURNING id",
        )
        .bind(format!("append-probe-{}@test.local", uuid::Uuid::new_v4()))
        .fetch_one(&pool)
        .await
        .expect("user");
        let run_id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO gdsm_replay_runs (user_id, status, config, config_fingerprint)
             VALUES ($1, 'completed', '{}'::jsonb, 'append-probe') RETURNING id",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .expect("run");

        let filler = "x".repeat(payload_kb * 1024);
        let batch: Vec<(String, i64, i64, String, String, serde_json::Value)> = (0..rows)
            .map(|index| {
                (
                    format!("probe-{index}"),
                    index as i64,
                    1_796_428_800 + index as i64,
                    "0xprobe".to_string(),
                    "CANCEL_NONE".to_string(),
                    json!({"note": filler}),
                )
            })
            .collect();

        let started = Instant::now();
        pommarket::historical_replay::append_decisions(&pool, run_id, &batch)
            .await
            .expect("append decisions");
        let elapsed = started.elapsed();
        println!(
            "rows={rows} payload_kb={payload_kb} total_ms={} per_row_us={}",
            elapsed.as_millis(),
            elapsed.as_micros() / rows as u128
        );
        sqlx::query("DELETE FROM gdsm_replay_runs WHERE user_id = $1")
            .bind(user)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user)
            .execute(&pool)
            .await
            .ok();
    });
}
