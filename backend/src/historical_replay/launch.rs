//! Queue a replay run for the worker (draft → ready).

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::store::{create_or_get_active_run, CreateRunOptions};

/// Create (or reuse) the active run for this config and make it claimable by the worker.
///
/// Idempotent: a duplicate submission returns the existing active run instead of
/// inserting a second row.
pub async fn queue_replay_from_config(
    pool: &PgPool,
    user_id: Uuid,
    config: &Value,
) -> Result<Uuid, String> {
    let outcome = create_or_get_active_run(
        pool,
        user_id,
        config,
        CreateRunOptions {
            queue_now: true,
            tape_fingerprint: None,
        },
    )
    .await?;
    if !outcome.existing && outcome.status != "ready" {
        return Err(format!(
            "replay could not be queued (status {})",
            outcome.status
        ));
    }
    Ok(outcome.id)
}
