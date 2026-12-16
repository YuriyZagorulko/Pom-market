use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Timelike, Utc};
use serde_json::json;
use sqlx::PgPool;
use tokio::time::sleep;

use pommarket::config::Config;
use pommarket::data_api_ingest::{
    decide_pagination_stop, finish_stream_checkpoint, load_checkpoint_store,
    persist_ingest_diagnostics, save_checkpoint_store, stream_checkpoint_mut,
    IngestPollDiagnostics, IngestStream, PaginationStopReason, StreamTickCounters,
    WalletIngestDiagnostics, DATA_API_PAGE_SIZE, DEFAULT_MAX_PAGES_PER_TICK,
};
use pommarket::db::{
    begin_as, connect_with_retry, embedded_migration_head_version, migrate_with_retry,
    verify_migration_ledger,
};
use pommarket::db_resilience::{is_transient_db_error, PoolConnectOptions, ResilientDbPool};
use pommarket::pipeline::{ingest, process_event, Books, PipelineConfig};
use pommarket::polymarket::http::PublicClient;
use pommarket::polymarket::rtds;
use pommarket::polymarket::{decode_order_filled, decoded_to_trade, order_filled_topic};
use pommarket::security::Vault;

#[derive(Clone)]
struct HttpBooks(PublicClient);

#[async_trait::async_trait]
impl Books for HttpBooks {
    async fn book(&self, token_id: &str) -> Result<pommarket::engine::OrderBook, String> {
        self.0.order_book(token_id).await
    }
    async fn fee(&self, token_id: &str) -> Option<pommarket::engine::FeeSchedule> {
        self.0.fee_schedule(token_id).await
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Config::from_env()?;
    pommarket::init_tracing(&cfg.log_format);
    tracing::info!(
        revision = pommarket::gdsm::STALE_ISOLATION_REVISION,
        confirm_live_trading = cfg.confirm_live_trading,
        "worker starting"
    );
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    {
        let shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            let mut terminate =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    Ok(signal) => signal,
                    Err(err) => {
                        tracing::warn!(error = %err, "SIGTERM handler was not installed");
                        return;
                    }
                };
            let mut interrupt =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()) {
                    Ok(signal) => signal,
                    Err(err) => {
                        tracing::warn!(error = %err, "SIGINT handler was not installed");
                        return;
                    }
                };
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            let _ = shutdown_tx.send(true);
            tracing::info!("worker shutdown signal received");
        });
    }
    let migration_options = PoolConnectOptions::service_from_env("MIGRATION");
    if std::env::var("POM_SKIP_STARTUP_MIGRATION").unwrap_or_default() != "true" {
        migrate_with_retry(&cfg.migration_database_url, &migration_options).await?;
    }
    let migration = connect_with_retry(&cfg.migration_database_url, &migration_options).await?;
    verify_migration_ledger(&migration).await.map_err(|e| {
        anyhow::anyhow!(
            "migration ledger incompatible with worker binary (head v{}): {e}",
            embedded_migration_head_version()
        )
    })?;
    tracing::info!(
        migration_head = embedded_migration_head_version(),
        "worker migration ledger verified"
    );
    let app_password = std::env::var("APP_DB_PASSWORD")
        .map_err(|_| anyhow::anyhow!("missing required environment variable APP_DB_PASSWORD"))?;
    let worker_password = std::env::var("WORKER_DB_PASSWORD")
        .map_err(|_| anyhow::anyhow!("missing required environment variable WORKER_DB_PASSWORD"))?;
    pommarket::ensure_login_roles(&migration, &app_password, &worker_password).await?;
    drop(migration);
    let db = Arc::new(
        ResilientDbPool::bootstrap_transient(
            cfg.worker_database_url.clone(),
            PoolConnectOptions::service_from_env("WORKER"),
        )
        .await
        .map_err(anyhow::Error::msg)?,
    );
    db.clone().spawn_watchdog();
    let client = PublicClient::new(
        cfg.data_api_host.clone(),
        cfg.clob_host.clone(),
        cfg.gamma_host.clone(),
    );
    let books = HttpBooks(client.clone());
    // Single trading worker: wait for the trading lease before any trading loop starts,
    // then reconcile every account. A failed reconciliation keeps that account's buys
    // blocked; nothing is sold and no account mode is changed.
    let lease_identity = pommarket::worker_lease::install(
        pommarket::worker_lease::WorkerIdentity::generate(&format!(
            "{}+{}",
            env!("CARGO_PKG_VERSION"),
            pommarket::gdsm::STALE_ISOLATION_REVISION
        )),
    );
    {
        let pool = db.pool().await;
        let mut wait_stop = shutdown_rx.clone();
        tokio::select! {
            _ = pommarket::worker_lease::acquire_blocking(&pool, lease_identity) => {}
            _ = wait_stop.changed() => {
                tracing::info!("worker stopped while waiting for the trading lease");
                return Ok(());
            }
        }
        let lease_db = db.clone();
        tokio::spawn(async move {
            let pool = lease_db.pool().await;
            pommarket::worker_lease::heartbeat_loop(pool, lease_identity).await;
        });
        // No trading loop starts until every account has been reconciled (or marked
        // failed, which keeps its buys blocked). A failure of the reconciliation itself
        // is retried; trading stays paused meanwhile.
        loop {
            match pommarket::gdsm::control::startup_reconcile_all(&pool).await {
                Ok(detail) => {
                    tracing::info!(summary = %detail, "startup reconciliation finished");
                    pommarket::worker_lease::record_startup_reconciliation(
                        &pool,
                        lease_identity,
                        detail,
                    )
                    .await;
                    break;
                }
                Err(err) => {
                    tracing::error!(
                        error = %pommarket::security::redact(&err),
                        "startup reconciliation failed; trading stays paused, retrying in 5s"
                    );
                    pommarket::worker_lease::record_startup_reconciliation(
                        &pool,
                        lease_identity,
                        json!({ "error": pommarket::security::redact(&err) }),
                    )
                    .await;
                    let mut wait_stop = shutdown_rx.clone();
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                        _ = wait_stop.changed() => {
                            tracing::info!("worker stopped before startup reconciliation succeeded");
                            let _ = pommarket::worker_lease::release(
                                &pool,
                                lease_identity,
                                pommarket::worker_lease::TRADING_LEASE,
                            )
                            .await;
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    let pipeline = PipelineConfig {
        clob_host: cfg.clob_host.clone(),
        confirm_live: cfg.confirm_live_trading,
        default_fee_rate: cfg.fee_rate,
        default_fee_exponent: cfg.fee_exponent,
        paper_allow_synthetic_fills: cfg.paper_allow_synthetic_fills,
    };
    let vault = Vault::new(
        &cfg.encryption_master_key,
        &cfg.encryption_key_id,
        cfg.previous_encryption_key.as_deref(),
        cfg.previous_encryption_key_id.as_deref(),
    )?;
    let rtds_db = db.clone();
    let rtds_books = HttpBooks(client.clone());
    let rtds_pipeline = pipeline.clone();
    let rtds_vault = vault.clone();
    let rtds_url = cfg.rtds_url.clone();
    let rtds_client = client.clone();
    let rtds_app_cfg = cfg.clone();
    tokio::spawn(async move {
        rtds::run_rtds(rtds_url, move |trades| {
            let db = rtds_db.clone();
            let books = rtds_books.clone();
            let vault = rtds_vault.clone();
            let rtds_client = rtds_client.clone();
            let rtds_app_cfg = rtds_app_cfg.clone();
            let pipe = rtds_pipeline.clone();
            async move {
                if !pommarket::worker_lease::held() {
                    return;
                }
                let pool = db.pool().await;
                for trade in trades {
                    if let Err(err) = handle_trade(
                        &pool,
                        &vault,
                        &books,
                        &pipe,
                        &rtds_client,
                        &rtds_app_cfg,
                        trade,
                    )
                    .await
                    {
                        refresh_if_transient(&db, &err.to_string()).await;
                        tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "rtds trade failed");
                    }
                }
            }
        })
        .await;
    });
    let mut polygon_cursor = latest_block(&client, cfg.polygon_rpc_url.as_deref())
        .await
        .unwrap_or(0);
    // Paper GDSM ticks on their own clock. Copy-wallet ingest and the RTDS
    // capital-identity errors stay on the main loop and the RTDS task.
    {
        let pool = db.pool().await;
        match pommarket::gdsm::recover_orphaned_selection_scans(&pool).await {
            Ok(0) => {}
            Ok(recovered) => tracing::warn!(
                recovered,
                "released selection scans orphaned by a previous worker"
            ),
            Err(err) => tracing::warn!(
                error = %pommarket::security::redact(&err),
                "selection scan recovery failed"
            ),
        }
    }
    let gdsm_db = db.clone();
    let gdsm_client = client.clone();
    let gdsm_data_api = cfg.data_api_host.clone();
    let gdsm_every = Duration::from_secs(cfg.worker_poll_seconds.max(1));
    let gdsm_selection_db = db.clone();
    let gdsm_selection_client = client.clone();
    let gdsm_selection_gamma = cfg.gamma_host.clone();
    let gdsm_selection_data = cfg.data_api_host.clone();
    let gdsm_selection_every = Duration::from_secs(cfg.gdsm_selection_poll_seconds.max(15));
    let lab_db = db.clone();
    tokio::spawn(async move {
        loop {
            let pool = lab_db.pool().await;
            if let Err(err) = pommarket::strategy_lab::tick_strategy_lab_experiments(&pool).await {
                refresh_if_transient(&lab_db, &err).await;
                tracing::warn!(error = %pommarket::security::redact(&err), "strategy lab orchestration tick failed");
            }
            sleep(Duration::from_secs(2)).await;
        }
    });
    let event_execution = pommarket::gdsm::EventExecutionSettings::from_env();
    let event_execution_enabled = event_execution.is_some();
    let event_loop = event_execution.map(|settings| {
        tokio::spawn(pommarket::gdsm::run_event_execution(
            pommarket::db_resilience::LivePool::resilient(db.clone()),
            client.clone(),
            cfg.data_api_host.clone(),
            settings,
            shutdown_rx.clone(),
        ))
    });
    let mut paper_stop = shutdown_rx.clone();
    let paper_loop = tokio::spawn(async move {
        let mut last_log = Instant::now() - Duration::from_secs(60);
        loop {
            if *paper_stop.borrow() {
                break;
            }
            if !pommarket::worker_lease::held() {
                tokio::select! {
                    _ = paper_stop.changed() => break,
                    _ = sleep(gdsm_every) => {}
                }
                continue;
            }
            let pool = gdsm_db.pool().await;
            let started = Instant::now();
            let result = if event_execution_enabled {
                Ok(())
            } else {
                pommarket::gdsm::tick_running(&pool, &gdsm_client, &gdsm_data_api).await
            };
            if let Err(err) =
                pommarket::gdsm::liquidation_ops::process_operations(&pool, &gdsm_client).await
            {
                refresh_if_transient(&gdsm_db, &err).await;
                tracing::warn!(error = %pommarket::security::redact(&err), "gdsm hard close tick failed");
            }
            if let Err(err) = pommarket::gdsm::control::observe_all_accounts(&pool).await {
                refresh_if_transient(&gdsm_db, &err).await;
                tracing::warn!(error = %pommarket::security::redact(&err), "account control observation failed");
            }
            let elapsed = started.elapsed();
            if let Err(err) = &result {
                refresh_if_transient(&gdsm_db, err).await;
                tracing::warn!(error = %pommarket::security::redact(err), "gdsm paper tick failed");
            }
            // Once a minute, and on any slow pass, so a stalled copy ingest is visible
            // without a log line on every idle poll.
            if elapsed >= Duration::from_secs(5) || last_log.elapsed() >= Duration::from_secs(60) {
                tracing::info!(
                    elapsed_ms = elapsed.as_millis() as u64,
                    ok = result.is_ok(),
                    "gdsm paper loop"
                );
                last_log = Instant::now();
            }
            tokio::select! {
                _ = paper_stop.changed() => break,
                _ = sleep(gdsm_every) => {}
            }
        }
        tracing::info!("gdsm paper loop stopped");
    });
    let mut selection_stop = shutdown_rx.clone();
    let selection_loop = tokio::spawn(async move {
        loop {
            if *selection_stop.borrow() {
                break;
            }
            if !pommarket::worker_lease::held() {
                tokio::select! {
                    _ = selection_stop.changed() => break,
                    _ = sleep(gdsm_selection_every) => {}
                }
                continue;
            }
            let pool = gdsm_selection_db.pool().await;
            if let Err(err) = pommarket::gdsm::tick_selection(
                &pool,
                &gdsm_selection_client,
                &gdsm_selection_gamma,
                &gdsm_selection_data,
            )
            .await
            {
                refresh_if_transient(&gdsm_selection_db, &err).await;
                tracing::warn!(
                    error = %pommarket::security::redact(&err),
                    "gdsm selection loop tick failed"
                );
            }
            tokio::select! {
                _ = selection_stop.changed() => break,
                _ = sleep(gdsm_selection_every) => {}
            }
        }
        tracing::info!("gdsm selection loop stopped");
    });
    // Retention of the detailed GDSM selection journal (2026-12-12). Its own task: never
    // inside the paper tick or a selection scan; small batches, short transactions.
    let retention_cfg = pommarket::gdsm::selection_retention::RetentionConfig::from_env();
    tracing::info!(
        retention_days = retention_cfg.retention_days,
        batch_rows = retention_cfg.batch_rows,
        interval_s = retention_cfg.interval.as_secs(),
        "gdsm selection decision retention configured"
    );
    let retention_db = db.clone();
    let mut retention_stop = shutdown_rx.clone();
    tokio::spawn(async move {
        // Let startup reconciliation and the first ticks go first.
        tokio::select! {
            _ = retention_stop.changed() => return,
            _ = sleep(Duration::from_secs(60)) => {}
        }
        loop {
            if *retention_stop.borrow() {
                break;
            }
            if retention_cfg.enabled() && pommarket::worker_lease::held() {
                let pool = retention_db.pool().await;
                match pommarket::gdsm::selection_retention::prune_once(
                    &pool,
                    &retention_cfg,
                    chrono::Utc::now(),
                )
                .await
                {
                    Ok(summary) if summary.deleted > 0 || !summary.caught_up => {
                        tracing::info!(?summary, "gdsm selection decision retention pass")
                    }
                    Ok(_) => {}
                    Err(err) => {
                        refresh_if_transient(&retention_db, &err).await;
                        tracing::warn!(
                            error = %pommarket::security::redact(&err),
                            "gdsm selection decision retention pass failed"
                        );
                    }
                }
            }
            tokio::select! {
                _ = retention_stop.changed() => break,
                _ = sleep(retention_cfg.interval) => {}
            }
        }
    });
    let mut last_watchlist_retention = Instant::now() - Duration::from_secs(3_600);
    loop {
        let pool = db.pool().await;
        heartbeat(&pool).await;
        if !pommarket::worker_lease::held() {
            // Lease lost (another instance took it after expiry): no trading work until it
            // is ours again.
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    tracing::info!("worker main loop stopping");
                    break;
                }
                _ = sleep(Duration::from_secs(cfg.worker_poll_seconds)) => {}
            }
            continue;
        }
        if let Err(err) =
            pommarket::source_trader_analytics::run_pending_syncs(&pool, &client).await
        {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "source trader analytics sync failed");
        }
        match poll_data_api(&pool, &client, &vault, &books, &pipeline, &cfg).await {
            Ok(()) => set_collector(&pool, "data_api", "ok").await,
            Err(err) => {
                refresh_if_transient(&db, &err.to_string()).await;
                tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "data api poll failed");
                set_collector(&pool, "data_api", "error").await;
            }
        }
        if cfg.polygon_logs_enabled {
            if let Some(rpc) = &cfg.polygon_rpc_url {
                match poll_polygon(
                    &pool,
                    &client,
                    &vault,
                    &books,
                    &pipeline,
                    rpc,
                    &cfg,
                    &mut polygon_cursor,
                )
                .await
                {
                    Ok(()) => set_collector(&pool, "polygon", "ok").await,
                    Err(err) => {
                        refresh_if_transient(&db, &err.to_string()).await;
                        tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "polygon poll failed");
                        set_collector(&pool, "polygon", "error").await;
                    }
                }
            }
        }
        if let Err(err) = pommarket::hard_close::process_pending_operations(
            &pool,
            &books,
            &client,
            pipeline.default_fee_rate,
            pipeline.default_fee_exponent,
        )
        .await
        {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "hard close tick failed");
        }
        if let Err(err) =
            pommarket::paper_settlement::process_open_positions(&pool, &client, 40).await
        {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "paper settlement tick failed");
        }
        if let Err(err) = pommarket::liquidity_retry::process_liquidity_retries(
            &pool, &vault, &books, &pipeline, &client, &cfg,
        )
        .await
        {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "liquidity retry tick failed");
        }
        if let Err(err) = pommarket::pipeline::reconcile_live_orders(
            &pool,
            &vault,
            &cfg.clob_host,
            cfg.reconciliation_seconds as i64,
        )
        .await
        {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "reconciliation failed");
        }
        if let Err(err) = pommarket::pipeline::refresh_confirmed_marks(&pool, &books).await {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "live mark refresh failed");
        }
        if let Err(err) = pommarket::backtest::process_backtests(&pool).await {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "backtest tick failed");
        }
        if let Err(err) = pommarket::pipeline::reconcile_wallet_positions(&pool, &client).await {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "wallet position reconcile failed");
        }
        if let Err(err) =
            pommarket::strategy_analytics::record_snapshots_for_enabled_strategies(&pool, &cfg)
                .await
        {
            refresh_if_transient(&db, &err.to_string()).await;
            tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "strategy analytics snapshot failed");
        }
        if pommarket::historical_data::retention::retention_env_enabled() {
            let interval = std::env::var("HISTORICAL_WATCHLIST_RETENTION_INTERVAL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(3600);
            if last_watchlist_retention.elapsed() >= Duration::from_secs(interval) {
                let explicit = std::env::var("CLOB_CAPTURE_DATA_DIR")
                    .ok()
                    .map(std::path::PathBuf::from);
                match pommarket::clob_capture::resolve_capture_dir(explicit.as_deref()) {
                    Ok(root) => {
                        match pommarket::historical_data::retention::run_all_watchlist_retention(
                            &pool, &root,
                        )
                        .await
                        {
                            Ok(summary) => {
                                tracing::info!(?summary, "historical watchlist retention tick")
                            }
                            Err(err) => {
                                refresh_if_transient(&db, &err).await;
                                tracing::warn!(error = %err, "historical watchlist retention tick failed");
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "historical watchlist retention: bad capture dir")
                    }
                }
                last_watchlist_retention = Instant::now();
            }
        }
        tokio::select! {
            _ = shutdown_rx.changed() => {
                tracing::info!("worker main loop stopping");
                break;
            }
            _ = sleep(Duration::from_secs(cfg.worker_poll_seconds)) => {}
        }
    }
    let _ = paper_loop.await;
    if let Some(event_loop) = event_loop {
        let _ = event_loop.await;
    }
    let _ = selection_loop.await;
    // Graceful stop: every loop has finished its tick, so release the lease and let the
    // next instance take over immediately.
    {
        let pool = db.pool().await;
        match pommarket::worker_lease::release(
            &pool,
            lease_identity,
            pommarket::worker_lease::TRADING_LEASE,
        )
        .await
        {
            Ok(_) => {
                tracing::info!(instance = %lease_identity.instance_id, "worker trading lease released")
            }
            Err(err) => {
                tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "worker lease release failed; it expires on its own")
            }
        }
    }
    tracing::info!(
        revision = pommarket::gdsm::STALE_ISOLATION_REVISION,
        "worker stopped"
    );
    Ok(())
}

async fn refresh_if_transient(db: &ResilientDbPool, err: &str) {
    if !is_transient_db_error(err) {
        return;
    }
    tracing::warn!(
        error = %pommarket::security::redact(err),
        "worker postgres connection failed; refreshing pool"
    );
    if let Err(refresh) = db.ensure_healthy().await {
        tracing::warn!(
            error = %pommarket::security::redact(&refresh),
            "worker postgres refresh failed"
        );
    }
}

async fn handle_trade(
    pool: &PgPool,
    vault: &Vault,
    books: &impl Books,
    pipeline: &PipelineConfig,
    data: &PublicClient,
    app_cfg: &Config,
    trade: pommarket::polymarket::RawTrade,
) -> anyhow::Result<()> {
    let watched = wallet_watched(pool, &trade.source_wallet).await?;
    if !watched {
        return Ok(());
    }
    let outcome = ingest(pool, &trade).await?;
    if outcome.created || !outcome.duplicate_fragment {
        process_event(
            pool,
            vault,
            books,
            pipeline,
            data,
            app_cfg,
            outcome.event_id,
        )
        .await?;
    }
    Ok(())
}

async fn wallet_watched(pool: &PgPool, wallet: &str) -> anyhow::Result<bool> {
    let mut tx = begin_as(pool, None, "worker").await?;
    let watched: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM source_traders WHERE lower(wallet_address) = $1 AND monitoring_enabled)",
    )
    .bind(wallet)
    .fetch_one(&mut *tx)
    .await?;
    Ok(watched)
}

async fn poll_data_api(
    pool: &PgPool,
    client: &PublicClient,
    vault: &Vault,
    books: &impl Books,
    pipeline: &PipelineConfig,
    app_cfg: &Config,
) -> anyhow::Result<()> {
    let mut tx = begin_as(pool, None, "worker").await?;
    let wallets: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT lower(wallet_address) FROM source_traders WHERE monitoring_enabled",
    )
    .fetch_all(&mut *tx)
    .await?;
    drop(tx);
    let max_pages = std::env::var("WORKER_INGEST_MAX_PAGES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MAX_PAGES_PER_TICK);
    let mut checkpoints = load_checkpoint_store(pool).await.unwrap_or_default();
    let mut diagnostics = IngestPollDiagnostics::default();
    let mut first_err: Option<anyhow::Error> = None;
    for wallet in wallets {
        match ingest_wallet_pages(
            pool,
            vault,
            books,
            pipeline,
            client,
            app_cfg,
            &wallet,
            max_pages,
            &mut checkpoints,
        )
        .await
        {
            Ok(wallet_diag) => diagnostics.merge_wallet(&wallet, wallet_diag),
            Err(err) => {
                let redacted = pommarket::security::redact(&err.to_string());
                let mut wallet_diag = WalletIngestDiagnostics::default();
                wallet_diag.error = Some(redacted.clone());
                diagnostics.merge_wallet(&wallet, wallet_diag);
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    if let Err(err) = save_checkpoint_store(pool, &checkpoints).await {
        tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "checkpoint save failed");
    }
    if first_err.is_some() {
        diagnostics.mark_error(&pommarket::security::redact(
            &first_err.as_ref().unwrap().to_string(),
        ));
    } else {
        diagnostics.mark_success();
    }
    if let Err(err) = persist_ingest_diagnostics(pool, &diagnostics).await {
        tracing::warn!(error = %pommarket::security::redact(&err.to_string()), "ingest diagnostics persist failed");
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn ingest_wallet_pages(
    pool: &PgPool,
    vault: &Vault,
    books: &impl Books,
    pipeline: &PipelineConfig,
    client: &PublicClient,
    app_cfg: &Config,
    wallet: &str,
    max_pages: usize,
    checkpoints: &mut pommarket::data_api_ingest::IngestCheckpointStore,
) -> anyhow::Result<WalletIngestDiagnostics> {
    let mut wallet_diag = WalletIngestDiagnostics::default();
    let mut first_err: Option<anyhow::Error> = None;
    for stream in [IngestStream::Activity, IngestStream::Trades] {
        match ingest_wallet_stream(
            pool,
            vault,
            books,
            pipeline,
            client,
            app_cfg,
            wallet,
            stream,
            max_pages,
            checkpoints,
        )
        .await
        {
            Ok(stream_diag) => match stream {
                IngestStream::Activity => wallet_diag.activity = stream_diag,
                IngestStream::Trades => wallet_diag.trades = stream_diag,
            },
            Err(err) => {
                let msg = pommarket::security::redact(&err.to_string());
                wallet_diag.error = Some(msg);
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(wallet_diag),
    }
}

#[allow(clippy::too_many_arguments)]
async fn ingest_wallet_stream(
    pool: &PgPool,
    vault: &Vault,
    books: &impl Books,
    pipeline: &PipelineConfig,
    client: &PublicClient,
    app_cfg: &Config,
    wallet: &str,
    stream: IngestStream,
    max_pages: usize,
    checkpoints: &mut pommarket::data_api_ingest::IngestCheckpointStore,
) -> anyhow::Result<StreamTickCounters> {
    let cp = stream_checkpoint_mut(checkpoints, wallet, stream);
    let mut counters = StreamTickCounters {
        resume_cursor_before: cp.resume_cursor.clone(),
        ..Default::default()
    };
    let mut cursor = cp.resume_cursor.clone();
    let mut seen_cursors = std::collections::HashSet::new();
    let mut stop_reason = PaginationStopReason::EndOfFeed;
    let mut resume_after: Option<String> = None;

    for page_index in 0..max_pages {
        let (trades, next) = match stream {
            IngestStream::Activity => client.activity_page(wallet, cursor.as_deref()).await,
            IngestStream::Trades => client.trades_page(wallet, cursor.as_deref()).await,
        }
        .map_err(anyhow::Error::msg)?;

        counters.pages_fetched += 1;
        let page_len = trades.len();
        counters.rows_fetched += page_len as u64;

        let mut all_rows_were_duplicates = page_len > 0;
        for trade in trades {
            let watched = wallet_watched(pool, &trade.source_wallet).await?;
            if !watched {
                all_rows_were_duplicates = false;
                continue;
            }
            let outcome = ingest(pool, &trade).await?;
            if outcome.duplicate_fragment {
                counters.duplicate_fragments += 1;
            } else {
                all_rows_were_duplicates = false;
            }
            if trade.side == "sell" {
                counters.persisted_sell += 1;
            } else {
                counters.persisted_buy += 1;
            }
            if outcome.created || !outcome.duplicate_fragment {
                process_event(
                    pool,
                    vault,
                    books,
                    pipeline,
                    client,
                    app_cfg,
                    outcome.event_id,
                )
                .await?;
            }
        }

        let has_next = next.as_ref().is_some_and(|s| !s.is_empty());
        if let Some(stop) = decide_pagination_stop(
            page_len,
            DATA_API_PAGE_SIZE,
            page_index,
            max_pages,
            all_rows_were_duplicates,
            has_next,
        ) {
            stop_reason = stop;
            resume_after = next;
            break;
        }

        let Some(next_cursor) = next else {
            stop_reason = PaginationStopReason::EndOfFeed;
            break;
        };
        if !seen_cursors.insert(next_cursor.clone()) {
            stop_reason = PaginationStopReason::RepeatedCursor;
            break;
        }
        cursor = Some(next_cursor);
    }

    let cp = stream_checkpoint_mut(checkpoints, wallet, stream);
    finish_stream_checkpoint(cp, stop_reason, resume_after);
    counters.stop_reason = Some(format!("{stop_reason:?}"));
    counters.resume_cursor_after = cp.resume_cursor.clone();
    Ok(counters)
}

#[allow(clippy::too_many_arguments)]
async fn poll_polygon(
    pool: &PgPool,
    client: &PublicClient,
    vault: &Vault,
    books: &impl Books,
    pipeline: &PipelineConfig,
    rpc: &str,
    cfg: &Config,
    cursor: &mut u64,
) -> anyhow::Result<()> {
    let head = latest_block(client, Some(rpc)).await?.saturating_sub(2);
    if *cursor == 0 {
        *cursor = head.saturating_sub(20);
    }
    if head <= *cursor {
        return Ok(());
    }
    let from = *cursor + 1;
    let to = head.min(from + 200);
    let topic = format!("0x{}", hex::encode(order_filled_topic()));
    for address in [&cfg.ctf_exchange, &cfg.neg_risk_exchange] {
        let logs = client
            .polygon_logs(rpc, address, &topic, from, to)
            .await
            .map_err(anyhow::Error::msg)?;
        for log in logs {
            if log.get("removed").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            let topics = log
                .get("topics")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let data = log.get("data").and_then(|v| v.as_str()).unwrap_or("");
            let tx = log
                .get("transactionHash")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if let Some(decoded) = decode_order_filled(&topics, data, tx) {
                let trade = decoded_to_trade(decoded, log);
                handle_trade(pool, vault, books, pipeline, client, cfg, trade).await?;
            }
        }
    }
    *cursor = to;
    Ok(())
}

async fn latest_block(_client: &PublicClient, rpc: Option<&str>) -> anyhow::Result<u64> {
    let Some(rpc) = rpc else { return Ok(0) };
    let response = reqwest::Client::new()
        .post(rpc)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}))
        .send()
        .await?;
    let body: serde_json::Value = response.json().await?;
    let hex_value = body.get("result").and_then(|v| v.as_str()).unwrap_or("0x0");
    Ok(u64::from_str_radix(hex_value.trim_start_matches("0x"), 16).unwrap_or(0))
}

async fn heartbeat(pool: &PgPool) {
    let Ok(mut tx) = begin_as(pool, None, "worker").await else {
        return;
    };
    let _ = sqlx::query(
        "UPDATE system_settings SET value = $1, updated_at = now() WHERE key = 'worker_heartbeat'",
    )
    .bind(json!({"at": Utc::now().to_rfc3339(), "second": Utc::now().second()}))
    .execute(&mut *tx)
    .await;
    let _ = tx.commit().await;
}

async fn set_collector(pool: &PgPool, field: &str, status: &str) {
    let Ok(mut tx) = begin_as(pool, None, "worker").await else {
        return;
    };
    let _ = sqlx::query(
        "UPDATE system_settings SET value = value || jsonb_build_object($1::text, $2::text), updated_at = now() WHERE key = 'collector_status'",
    )
    .bind(field)
    .bind(status)
    .execute(&mut *tx)
    .await;
    let _ = tx.commit().await;
}
