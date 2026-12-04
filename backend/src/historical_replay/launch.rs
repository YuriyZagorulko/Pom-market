//! Queue a replay run for the worker (draft → ready).

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::store::{create_run, set_user_status};

/// Create a draft run and mark it `ready` for `tick_replay_runs`.
pub async fn queue_replay_from_config(
    pool: &PgPool,
    user_id: Uuid,
    config: &Value,
) -> Result<Uuid, String> {
    let run_id = create_run(pool, user_id, config).await?;
    let ok = set_user_status(pool, user_id, run_id, &["draft"], "ready").await?;
    if !ok {
        return Err("replay could not be queued (status)".into());
    }
    Ok(run_id)
}
