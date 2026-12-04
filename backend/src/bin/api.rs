use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderValue, Method};
use sqlx::postgres::PgListener;
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;

use pommarket::api::{new_app_state_with_pool, router};
use pommarket::config::Config;
use pommarket::db::{
    connect_with_retry, embedded_migration_head_version, migrate_with_retry,
    verify_migration_ledger,
};
use pommarket::db_resilience::{
    backoff_delay, is_transient_anyhow, LivePool, PoolConnectOptions, ResilientDbPool,
};
use pommarket::polymarket::http::PublicClient;
use pommarket::security::Vault;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Config::from_env()?;
    pommarket::init_tracing(&cfg.log_format);
    let migration_options = PoolConnectOptions::service_from_env("MIGRATION");
    if std::env::var("POM_SKIP_STARTUP_MIGRATION").unwrap_or_default() != "true" {
        migrate_with_retry(&cfg.migration_database_url, &migration_options).await?;
    }
    let migration = connect_with_retry(&cfg.migration_database_url, &migration_options).await?;
    verify_migration_ledger(&migration).await.map_err(|e| {
        anyhow::anyhow!(
            "migration ledger incompatible with api binary (head v{}): {e}",
            embedded_migration_head_version()
        )
    })?;
    tracing::info!(
        migration_head = embedded_migration_head_version(),
        "api migration ledger verified"
    );
    let app_password = std::env::var("APP_DB_PASSWORD")
        .map_err(|_| anyhow::anyhow!("missing required environment variable APP_DB_PASSWORD"))?;
    let worker_password = std::env::var("WORKER_DB_PASSWORD")
        .map_err(|_| anyhow::anyhow!("missing required environment variable WORKER_DB_PASSWORD"))?;
    pommarket::ensure_login_roles(&migration, &app_password, &worker_password).await?;
    pommarket::bootstrap_admin(&migration, &cfg).await?;
    drop(migration);
    if std::env::args().any(|arg| arg == "--migrate-only") {
        tracing::info!("migrations applied (--migrate-only)");
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--rotate-keys") {
        let pool = connect_with_retry(
            &cfg.worker_database_url,
            &PoolConnectOptions::service_from_env("WORKER"),
        )
        .await?;
        let vault = Vault::new(
            &cfg.encryption_master_key,
            &cfg.encryption_key_id,
            cfg.previous_encryption_key.as_deref(),
            cfg.previous_encryption_key_id.as_deref(),
        )?;
        let count = pommarket::rotate_encryption_keys(&pool, &vault).await?;
        println!("rotated {count} credential records to {}", vault.key_id());
        return Ok(());
    }
    let db = Arc::new(
        ResilientDbPool::bootstrap_transient(
            cfg.app_database_url.clone(),
            PoolConnectOptions::service_from_env("API"),
        )
        .await
        .map_err(anyhow::Error::msg)?,
    );
    db.clone().spawn_watchdog();
    let (activity, _) = broadcast::channel(256);
    let listener_url = cfg.app_database_url.clone();
    let activity_tx = activity.clone();
    tokio::spawn(async move {
        if let Err(err) = listen(listener_url, activity_tx).await {
            tracing::error!(error = %pommarket::security::redact(&err.to_string()), "activity listener stopped");
        }
    });
    let mail = pommarket::email::Email::from_config(&cfg)?;
    let state = new_app_state_with_pool(
        LivePool::resilient(db),
        cfg.clone(),
        Vault::new(
            &cfg.encryption_master_key,
            &cfg.encryption_key_id,
            cfg.previous_encryption_key.as_deref(),
            cfg.previous_encryption_key_id.as_deref(),
        )?,
        PublicClient::new(
            cfg.data_api_host.clone(),
            cfg.clob_host.clone(),
            cfg.gamma_host.clone(),
        ),
        activity,
        mail,
    );
    let mut cors = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            axum::http::header::AUTHORIZATION,
            axum::http::header::CONTENT_TYPE,
        ])
        .allow_credentials(true);
    let mut origins = Vec::new();
    for origin in cfg.cors_origins() {
        origins.push(HeaderValue::from_str(&origin)?);
    }
    cors = cors.allow_origin(origins);
    let app = router(state)
        .layer(TraceLayer::new_for_http())
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(cors);
    let listener = tokio::net::TcpListener::bind(&cfg.api_bind).await?;
    tracing::info!(bind = %cfg.api_bind, "api listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

async fn listen(url: String, tx: broadcast::Sender<String>) -> anyhow::Result<()> {
    let mut attempt = 0u32;
    loop {
        match listen_once(&url, &tx).await {
            Ok(()) => attempt = 0,
            Err(err) => {
                let delay =
                    backoff_delay(attempt, Duration::from_millis(500), Duration::from_secs(30));
                attempt = attempt.saturating_add(1);
                tracing::warn!(
                    error = %pommarket::security::redact(&err.to_string()),
                    transient = is_transient_anyhow(&err),
                    wait_secs = delay.as_secs(),
                    "activity listener disconnected; retrying"
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
}

async fn listen_once(url: &str, tx: &broadcast::Sender<String>) -> anyhow::Result<()> {
    let mut listener = PgListener::connect(url).await?;
    listener.listen("pom_activity").await?;
    loop {
        let note = listener.recv().await?;
        let _ = tx.send(note.payload().to_string());
    }
}
