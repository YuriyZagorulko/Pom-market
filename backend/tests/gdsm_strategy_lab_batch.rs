//! Strategy Lab P2 batch + determinism. pommarket_test only.

mod test_support;

use pommarket::db::{connect, migrate};
use pommarket::historical_backtest::write_synthetic_tape;
use pommarket::historical_replay::tick_replay_runs;
use pommarket::strategy_lab::{
    cancel_experiment, get_experiment, list_variants, lock_experiment, start_experiment,
    tick_strategy_lab_experiments,
};
use serde_json::json;
use test_support::assert_test_database_url;

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn identical_variants_produce_same_fingerprint_and_pnl() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_test_database_url(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let temp = std::env::temp_dir().join(format!("gdsm-lab-batch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp).unwrap();
    write_synthetic_tape(&temp).unwrap();
    std::env::set_var("CLOB_CAPTURE_DATA_DIR", &temp);
    let user = sqlx::query_scalar::<_, uuid::Uuid>(
        "INSERT INTO users (email, password_hash, role, display_name, status)
         VALUES ($1, 'x', 'user', 'lab', 'active') RETURNING id",
    )
    .bind(format!("lab-{}@test.local", uuid::Uuid::new_v4()))
    .fetch_one(&pool)
    .await
    .unwrap();
    let fairness = json!({
        "capital": "10000",
        "markets": [{
            "condition_id": "cond-hist",
            "yes_token": "yes-tok",
            "no_token": "no-tok",
            "title": "Synthetic",
            "end_ts": 1_700_000_000 + 30 * 86_400,
            "event_group": "cond-hist",
            "tags": []
        }],
        "sources": ["polymarket_clob/l2_capture"],
        "from_ms": null,
        "to_ms": null,
        "fee_bps": 0,
        "slippage_bps": 0,
        "latency_ms": 0,
        "sim_mode": "conservative",
        "quote_mode": "simultaneous",
        "playback_speed": "max",
        "batch_steps": 120,
    });
    let baseline = serde_json::to_value(pommarket::gdsm::paper_10k()).unwrap();
    let exp_id = pommarket::strategy_lab::create_experiment(
        &pool,
        user,
        "determinism",
        "",
        "cond-hist",
        &fairness,
        &baseline,
    )
    .await
    .unwrap();
    let overrides = json!({ "max_pair_cost": "0.98" });
    pommarket::strategy_lab::add_variant(&pool, user, exp_id, "A", "a", &overrides)
        .await
        .unwrap();
    pommarket::strategy_lab::add_variant(&pool, user, exp_id, "B", "b", &overrides)
        .await
        .unwrap();
    lock_experiment(&pool, user, exp_id, &temp).await.unwrap();
    let locked = get_experiment(&pool, user, exp_id).await.unwrap().unwrap();
    let variants = list_variants(&pool, user, exp_id).await.unwrap();
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[0].config_hash, variants[1].config_hash);
    assert!(locked.dataset_fingerprint.is_some());
    start_experiment(&pool, user, exp_id).await.unwrap();
    let mut last_exp_status = String::new();
    for _ in 0..80 {
        tick_strategy_lab_experiments(&pool).await.unwrap();
        for _ in 0..25 {
            tick_replay_runs(&pool).await.unwrap();
        }
        let exp = get_experiment(&pool, user, exp_id).await.unwrap().unwrap();
        last_exp_status = exp.status.clone();
        if matches!(exp.status.as_str(), "completed" | "failed" | "cancelled") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(last_exp_status, "completed", "experiment should complete");
    let variants = list_variants(&pool, user, exp_id).await.unwrap();
    assert!(variants.iter().all(|v| v.status == "completed"));
    assert!(variants[0].replay_run_id.is_some());
    assert!(variants[1].replay_run_id.is_some());
    assert_ne!(variants[0].replay_run_id, variants[1].replay_run_id);
    let run_a =
        pommarket::historical_replay::get_run_worker(&pool, variants[0].replay_run_id.unwrap())
            .await
            .unwrap()
            .unwrap();
    let run_b =
        pommarket::historical_replay::get_run_worker(&pool, variants[1].replay_run_id.unwrap())
            .await
            .unwrap()
            .unwrap();
    let fp_a = run_a.fingerprint.as_deref().unwrap_or("");
    let fp_b = run_b.fingerprint.as_deref().unwrap_or("");
    assert!(!fp_a.is_empty());
    assert_eq!(
        fp_a, fp_b,
        "report fingerprints must match for identical configs"
    );
    let report_a: serde_json::Value = run_a.report.clone().unwrap();
    let report_b: serde_json::Value = run_b.report.clone().unwrap();
    assert_eq!(report_a.get("fingerprint"), report_b.get("fingerprint"));
    assert_eq!(report_a.get("net_pnl"), report_b.get("net_pnl"));
    eprintln!(
        "determinism ok fingerprint={} pnl={}",
        fp_a,
        report_a
            .get("net_pnl")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
    );
}

#[tokio::test]
#[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
async fn start_idempotent_and_cancel_queued() {
    let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
    assert_test_database_url(&url);
    migrate(&url).await.unwrap();
    let pool = connect(&url).await.unwrap();
    let user = sqlx::query_scalar::<_, uuid::Uuid>(
        "INSERT INTO users (email, password_hash, role, display_name, status)
         VALUES ($1, 'x', 'user', 'lab', 'active') RETURNING id",
    )
    .bind(format!("lab-idem-{}@test.local", uuid::Uuid::new_v4()))
    .fetch_one(&pool)
    .await
    .unwrap();
    let exp_id = pommarket::strategy_lab::create_experiment(
        &pool,
        user,
        "idem",
        "",
        "cond",
        &json!({"capital":"10000","markets":[]}),
        &json!({}),
    )
    .await
    .unwrap();
    pommarket::strategy_lab::add_variant(
        &pool,
        user,
        exp_id,
        "A",
        "",
        &json!({"max_pair_cost":"0.98"}),
    )
    .await
    .unwrap();
    let err = start_experiment(&pool, user, exp_id).await.unwrap_err();
    assert!(err.contains("fingerprint") || err.contains("lock"));
    cancel_experiment(&pool, user, exp_id).await.unwrap();
    let exp = get_experiment(&pool, user, exp_id).await.unwrap().unwrap();
    assert_eq!(exp.status, "cancelled");
}
