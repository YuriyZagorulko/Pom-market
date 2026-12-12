//! Read-only: run the GDSM reconciliation over every stored strategy state and print the
//! failing checks. Never writes. Usage:
//!   MIGRATION_DATABASE_URL=postgres://... cargo run --example gdsm_reconcile_probe
use pommarket::gdsm::reconcile::reconcile;
use pommarket::gdsm::{AccountControl, Persisted};
use serde_json::Value;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::var("MIGRATION_DATABASE_URL")?;
    let pool = pommarket::db::connect(&url).await?;
    let rows: Vec<(uuid::Uuid, String, String, Value)> = sqlx::query_as(
        "SELECT id, name, status, engine_state FROM gdsm_strategies WHERE deleted_at IS NULL ORDER BY created_at",
    )
    .fetch_all(&pool)
    .await?;
    let now = chrono::Utc::now().timestamp();
    let (mut ok, mut bad) = (0, 0);
    for (id, name, status, state) in rows {
        let persisted: Persisted = match serde_json::from_value(state) {
            Ok(p) => p,
            Err(e) => {
                println!("{id} {name} [{status}]: state does not parse: {e}");
                bad += 1;
                continue;
            }
        };
        let report = reconcile(&persisted.engine, AccountControl::Run, now);
        if report.ok {
            ok += 1;
        } else {
            bad += 1;
            println!(
                "{id} {name} [{status}] positions={} live_orders={}",
                report.positions, report.live_orders
            );
            for c in report.checks.iter().filter(|c| !c.passed) {
                println!("    FAIL {}: {}", c.name, c.detail);
            }
        }
    }
    println!("strategies ok={ok} failing={bad}");
    Ok(())
}
