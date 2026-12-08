//! Separate public CLOB capture process. It does not trade and does not run inside pom-api or pom-worker.
//! Capture stays idle until an administrator enables it. `probe` records one public socket without a database.

use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use pommarket::clob_capture::{
    close_open_gaps, close_session, desired_tokens, health, insert_gap, insert_segment,
    interrupt_capturing, load_capture_v2_tokens, open_session, reconcile_capture, run_drive,
    set_settings, settings, subscription_should_restart, sync_subscriptions, update_segment,
    write_health, DriveEvent, DriveOptions, DriveReport, Health, PartRecord, Progress,
    SegmentWrite, TokenLoad, SCHEMA_VERSION,
};
use pommarket::db::{begin_as, connect, migrate};
use pommarket::db_resilience::{is_transient_anyhow, PoolConnectOptions, ResilientDbPool};
use std::sync::Arc;

async fn with_worker_pool<T, F, Fut>(db: &Arc<ResilientDbPool>, mut f: F) -> anyhow::Result<T>
where
    F: FnMut(sqlx::PgPool) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let mut last = anyhow::anyhow!("database unavailable");
    for _ in 0..4u32 {
        let pool = db.pool().await;
        match f(pool).await {
            Ok(value) => return Ok(value),
            Err(err) if is_transient_anyhow(&err) => {
                last = err;
                db.force_reconnect().await.map_err(anyhow::Error::msg)?;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last)
}
use serde_json::json;
use tokio::sync::watch;
use uuid::Uuid;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("probe") => {
            pommarket::init_tracing("text");
            return probe(args.collect()).await;
        }
        Some("rtds") | Some("data-api") | Some("polygon") => {
            let command = std::env::args().nth(1).unwrap_or_default();
            return run_archive_command(&command).await;
        }
        Some("retain") | Some("rollup") => {
            let command = std::env::args().nth(1).unwrap_or_default();
            let apply = std::env::args().any(|arg| arg == "--apply");
            let cache =
                pommarket::clob_capture::resolve_capture_dir(None).map_err(anyhow::Error::msg)?;
            let cfg = pommarket::config::Config::from_env()?;
            let pool = connect(&cfg.worker_database_url).await?;
            let report = if command == "retain" {
                pommarket::clob_capture::market_data_store::run_retention(&pool, &cache, !apply)
                    .await
                    .map_err(anyhow::Error::msg)?
            } else {
                pommarket::clob_capture::market_data_store::run_rollup(&pool, &cache, !apply)
                    .await
                    .map_err(anyhow::Error::msg)?
            };
            println!("{command} {}. The market socket was not opened.", report);
            return Ok(());
        }
        _ => {}
    }
    let cache = pommarket::clob_capture::resolve_capture_dir(None).map_err(anyhow::Error::msg)?;
    if std::env::var("CAPTURE_RECORDER").unwrap_or_default() == "v2" {
        let cfg = pommarket::config::Config::from_env()?;
        pommarket::init_tracing(&cfg.log_format);
        // Same HDD check as the V1 recorder. This branch does not migrate and
        // does not delete or rewrite the V1 tree. The store is cache/v2.
        pommarket::clob_capture::resolve_capture_dir(Some(&cache)).map_err(anyhow::Error::msg)?;
        return run_capture_v2(cache, cfg).await;
    }
    let cfg = pommarket::config::Config::from_env()?;
    pommarket::init_tracing(&cfg.log_format);
    if std::env::var("POM_SKIP_STARTUP_MIGRATION").unwrap_or_default() != "true" {
        migrate(&cfg.migration_database_url).await?;
    }
    let db = Arc::new(
        ResilientDbPool::bootstrap(
            cfg.worker_database_url.clone(),
            PoolConnectOptions::capture_from_env(),
        )
        .await,
    );
    db.clone().spawn_watchdog();
    let recovery = reconcile_capture(&cache);
    let mut startup_recovery = Some(recovery.clone());
    let gaps = recovery.fresh_gaps.clone();
    let _ = with_worker_pool(&db, |pool| {
        let gaps = gaps.clone();
        async move {
            let mut tx = begin_as(&pool, None, "worker").await?;
            for gap in &gaps {
                let detail = format!(
                    "{{\"backfill\":\"{}\",\"recoverable\":{},\"path\":{}}}",
                    gap.backfill,
                    gap.recoverable,
                    serde_json::to_string(&gap.path).unwrap_or_else(|_| "\"\"".into())
                );
                let _ = insert_gap(&mut tx, None, None, None, &gap.reason, Some(&detail)).await;
            }
            tx.commit().await?;
            Ok(())
        }
    })
    .await;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut terminate =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(signal) => signal,
                Err(_) => return,
            };
        let mut interrupt =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()) {
                Ok(signal) => signal,
                Err(_) => return,
            };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        let _ = shutdown_tx.send(true);
    });
    loop {
        if *shutdown_rx.borrow() {
            return Ok(());
        }
        let (prefs, tokens, kind_filters) = with_worker_pool(&db, |pool| async move {
            let mut tx = begin_as(&pool, None, "worker").await?;
            let prefs = settings(&mut tx).await.map_err(anyhow::Error::msg)?;
            let (tokens, kind_filters) =
                match pommarket::clob_capture::market_data_store::capture_targets(&mut tx).await {
                    Ok(pair) => pair,
                    Err(_) => (
                        desired_tokens(&mut tx).await.unwrap_or_default(),
                        std::collections::BTreeMap::new(),
                    ),
                };
            tx.commit().await?;
            Ok((prefs, tokens, kind_filters))
        })
        .await?;
        if !prefs.enabled || tokens.is_empty() {
            let enabled = prefs.enabled;
            let token_count = tokens.len() as i32;
            with_worker_pool(&db, |pool| {
                let enabled = enabled;
                async move {
                    let mut tx = begin_as(&pool, None, "worker").await?;
                    let mut row = health(&mut tx).await.unwrap_or_else(|_| idle_health());
                    row.connection_status = "stopped".into();
                    row.subscribed_tokens = token_count;
                    row.detail = Some(if enabled {
                        "no tokens".into()
                    } else {
                        "disabled".into()
                    });
                    let _ = write_health(&mut tx, &row).await;
                    tx.commit().await?;
                    Ok(())
                }
            })
            .await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        let tokens_for_sync = tokens.clone();
        with_worker_pool(&db, |pool| {
            let tokens_for_sync = tokens_for_sync.clone();
            async move {
                let mut tx = begin_as(&pool, None, "worker").await?;
                let _ = interrupt_capturing(&mut tx).await;
                let _ = sync_subscriptions(&mut tx, &tokens_for_sync).await;
                tx.commit().await?;
                Ok(())
            }
        })
        .await?;
        if std::env::var("CLOB_CAPTURE_DEBUG").ok().as_deref() == Some("1") {
            eprintln!("capture-tokens {}", tokens.len());
        }
        let (token_tx, token_rx) = watch::channel(tokens.clone());
        let (halt_tx, halt_rx) = watch::channel(false);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let drive = tokio::spawn(run_drive(
            DriveOptions {
                url: "wss://ws-subscriptions-clob.polymarket.com/ws/market".into(),
                cache_dir: cache.clone(),
                heartbeat: Duration::from_secs(10),
                capacity: 1024,
                max_run: None,
                reconnect_delay: Duration::from_secs(1),
                warn_bytes: prefs.warn_bytes.max(0) as u64,
                limit_bytes: prefs.limit_bytes.max(0) as u64,
                free_floor_bytes: prefs.free_floor_bytes.max(0) as u64,
                pace: Duration::ZERO,
                segment_max_rows: std::env::var("CLOB_CAPTURE_SEGMENT_ROWS")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(5_000),
                segment_max_age: Duration::from_secs(
                    std::env::var("CLOB_CAPTURE_SEGMENT_SECS")
                        .ok()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(60),
                ),
                halt: Some(halt_rx),
                events: Some(event_tx),
                kind_filters: kind_filters,
                startup_recovery: startup_recovery.take(),
            },
            token_rx,
        ));
        tokio::pin!(drive);
        let mut events_open = true;
        let report = loop {
            tokio::select! {
                event = event_rx.recv(), if events_open => {
                    match event {
                        Some(event) => {
                            let db = db.clone();
                            let event = event.clone();
                            with_worker_pool(&db, |pool| {
                                let event = event.clone();
                                async move {
                                let mut tx = begin_as(&pool, None, "worker").await?;
                                apply_event(&mut tx, event).await;
                                tx.commit().await?;
                                Ok(())
                                }
                            })
                            .await?;
                        }
                        None => events_open = false,
                    }
                }
                _ = shutdown_rx.changed() => {
                    let _ = halt_tx.send(true);
                }
                _ = tokio::time::sleep(Duration::from_secs(2)) => {
                    let db = db.clone();
                    let (enabled, stop, next) = with_worker_pool(&db, |pool| async move {
                        let mut tx = begin_as(&pool, None, "worker").await?;
                        let current = settings(&mut tx).await.map_err(anyhow::Error::msg)?;
                        let next = pommarket::clob_capture::market_data_store::capture_targets(&mut tx)
                            .await
                            .map(|(tokens, _)| tokens)
                            .unwrap_or_default();
                        let _ = sync_subscriptions(&mut tx, &next).await;
                        if let Ok(mut row) = health(&mut tx).await {
                            row.subscribed_tokens = next.len() as i32;
                            row.subscribed_markets = next
                                .iter()
                                .map(|t| t.condition_id.clone())
                                .collect::<std::collections::BTreeSet<_>>()
                                .len() as i32;
                            let _ = write_health(&mut tx, &row).await;
                        }
                        tx.commit().await?;
                        Ok((current.enabled, !current.enabled || next.is_empty(), next))
                    })
                    .await?;
                    if stop {
                        let _ = halt_tx.send(true);
                    } else if enabled {
                        let _ = token_tx.send(next);
                    }
                }
                result = &mut drive => {
                    while let Ok(event) = event_rx.try_recv() {
                        let db = db.clone();
                        with_worker_pool(&db, |pool| {
                            let event = event.clone();
                            async move {
                            let mut tx = begin_as(&pool, None, "worker").await?;
                            apply_event(&mut tx, event).await;
                            tx.commit().await?;
                            Ok(())
                            }
                        })
                        .await?;
                    }
                    break result.map_err(|err| anyhow::anyhow!(err.to_string()))?;
                }
            }
        };
        let report_json = report_detail(&report);
        let report_json_work = report_json.clone();
        let report_status = report.status.clone();
        let report_disk = report.disk.clone();
        let report_gaps = report.gaps;
        let report_pings = report.pings_sent;
        let report_last_event = report.last_event_us.is_some();
        let token_sync = json!(report
            .token_states
            .iter()
            .map(|(id, state)| json!({"token_id": id, "state": state}))
            .collect::<Vec<_>>());
        let token_sync_work = token_sync.clone();
        let shutdown_now = *shutdown_rx.borrow();
        let subscribed_markets = tokens
            .iter()
            .map(|t| t.condition_id.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .len() as i32;
        let subscribed_tokens = tokens.len() as i32;
        with_worker_pool(&db, |pool| {
            let report_status = report_status.clone();
            let report_disk = report_disk.clone();
            let report_json_work = report_json_work.clone();
            let token_sync_work = token_sync_work.clone();
            async move {
                let mut tx = begin_as(&pool, None, "worker").await?;
                let mut row = health(&mut tx).await.unwrap_or_else(|_| idle_health());
                row.connection_status = if report_status == "insufficient_storage" {
                    "insufficient_storage".into()
                } else if report_status == "storage_unavailable" {
                    "storage_unavailable".into()
                } else if shutdown_now {
                    "stopped".into()
                } else if report_gaps > 0 {
                    "degraded".into()
                } else {
                    "stopped".into()
                };
                row.last_heartbeat_at = if report_pings > 0 {
                    Some(Utc::now())
                } else {
                    row.last_heartbeat_at
                };
                row.last_event_at = if report_last_event {
                    Some(Utc::now())
                } else {
                    row.last_event_at
                };
                row.degraded = report_gaps > 0;
                row.disk_warning = report_disk == "warn" || report_status == "insufficient_storage";
                row.subscribed_markets = subscribed_markets;
                row.subscribed_tokens = subscribed_tokens;
                row.token_sync = token_sync_work;
                row.detail = Some(report_json_work);
                let _ = write_health(&mut tx, &row).await;
                tx.commit().await?;
                Ok(())
            }
        })
        .await?;
        if report.status == "storage_unavailable" {
            anyhow::bail!("capture HDD is unavailable; confirmed segments were left in place");
        }
        if *shutdown_rx.borrow() {
            return Ok(());
        }
        if report.status == "insufficient_storage" {
            with_worker_pool(&db, |pool| async move {
                let mut tx = begin_as(&pool, None, "worker").await?;
                let current = settings(&mut tx).await.map_err(anyhow::Error::msg)?;
                let _ = set_settings(
                    &mut tx,
                    false,
                    current.warn_bytes,
                    current.limit_bytes,
                    current.free_floor_bytes,
                )
                .await;
                tx.commit().await?;
                Ok(())
            })
            .await?;
        }
        startup_recovery = Some(reconcile_capture(&cache));
    }
}

async fn apply_event(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, event: DriveEvent) {
    match event {
        DriveEvent::SessionOpen { id } => {
            let Ok(sid) = Uuid::parse_str(&id) else {
                return;
            };
            let _ = open_session(tx, sid).await;
            if let Ok(mut row) = health(tx).await {
                row.connection_status = "awaiting_snapshot".into();
                let _ = write_health(tx, &row).await;
            }
        }
        DriveEvent::SegmentOpen {
            session_id,
            segment_id,
            condition_id,
            token_id,
            path,
        } => {
            let (Ok(sid), Ok(id)) = (Uuid::parse_str(&session_id), Uuid::parse_str(&segment_id))
            else {
                return;
            };
            let _ = insert_segment(
                tx,
                &SegmentWrite {
                    id,
                    session_id: sid,
                    condition_id,
                    token_id,
                    capture_date: Utc::now().date_naive(),
                    status: "capturing".into(),
                    data_start_ms: None,
                    data_end_ms: None,
                    row_count: 0,
                    snapshot_count: 0,
                    delta_count: 0,
                    trade_count: 0,
                    gap_count: 0,
                    byte_size: 0,
                    checksum: None,
                    schema_version: SCHEMA_VERSION.into(),
                    path,
                    detail: None,
                },
            )
            .await;
        }
        DriveEvent::SegmentClosed(part) => {
            let _ = remember_closed(tx, &part).await;
        }
        DriveEvent::Gap {
            session_id,
            reason,
            detail,
        } => {
            let sid = Uuid::parse_str(&session_id).ok();
            let _ = insert_gap(tx, sid, None, None, &reason, Some(&detail)).await;
            if let Ok(mut row) = health(tx).await {
                row.connection_status = "reconnecting".into();
                row.gap_count += 1;
                row.degraded = true;
                row.detail = Some(detail);
                let _ = write_health(tx, &row).await;
            }
        }
        DriveEvent::Lifecycle { phase, detail, .. } => {
            if phase == "resubscribed" {
                let _ = close_open_gaps(tx).await;
            }
            if let Ok(mut row) = health(tx).await {
                row.connection_status = phase;
                row.detail = Some(detail);
                if row.connection_status == "resubscribed" {
                    row.connection_status = "live".into();
                }
                let _ = write_health(tx, &row).await;
            }
        }
        DriveEvent::Progress(progress) => {
            if let Ok(mut row) = health(tx).await {
                apply_progress(&mut row, &progress);
                let _ = write_health(tx, &row).await;
            }
        }
        DriveEvent::SessionClosed { id, status } => {
            let Ok(sid) = Uuid::parse_str(&id) else {
                return;
            };
            let _ = close_session(tx, sid, &status).await;
        }
    }
}

async fn remember_closed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    part: &PartRecord,
) -> Result<(), String> {
    let sid = Uuid::parse_str(&part.session_id).map_err(|err| err.to_string())?;
    let id = Uuid::parse_str(&part.segment_id).map_err(|err| err.to_string())?;
    let row = SegmentWrite {
        id,
        session_id: sid,
        condition_id: part.condition_id.clone(),
        token_id: part.token_id.clone(),
        capture_date: Utc::now().date_naive(),
        status: part.status.clone(),
        data_start_ms: part.data_start_ms,
        data_end_ms: part.data_end_ms,
        row_count: part.rows as i64,
        snapshot_count: part.snapshots as i64,
        delta_count: part.deltas as i64,
        trade_count: part.trades as i64,
        gap_count: part.gaps as i64,
        byte_size: part.bytes as i64,
        checksum: Some(part.sha256.clone()),
        schema_version: SCHEMA_VERSION.into(),
        path: part.path.clone(),
        detail: None,
    };
    if update_segment(tx, &row).await.unwrap_or(0) == 0 {
        insert_segment(tx, &row).await?;
    }
    if let Ok(mut health_row) = health(tx).await {
        health_row.events_today += part.rows as i64;
        health_row.parquet_bytes += part.bytes as i64;
        health_row.gap_count += part.gaps as i64;
        let _ = write_health(tx, &health_row).await;
    }
    Ok(())
}

async fn probe(args: Vec<String>) -> anyhow::Result<()> {
    let mut tokens = Vec::new();
    let mut condition = "unknown".to_string();
    let mut seconds = 12u64;
    let mut cache = None;
    let mut i = 0;
    while i + 1 < args.len() {
        match args[i].as_str() {
            "--token" => tokens.push(args[i + 1].clone()),
            "--condition" => condition = args[i + 1].clone(),
            "--seconds" => seconds = args[i + 1].parse().unwrap_or(12),
            "--cache" => cache = Some(PathBuf::from(&args[i + 1])),
            _ => {}
        }
        i += 2;
    }
    let desired = tokens
        .iter()
        .enumerate()
        .map(|(index, token)| pommarket::clob_capture::DesiredToken {
            condition_id: condition.clone(),
            token_id: token.clone(),
            outcome: if index == 0 { "yes" } else { "no" }.into(),
            consumers: Default::default(),
        })
        .collect();
    let (sender, receiver) = watch::channel(desired);
    let report = run_drive(
        DriveOptions {
            url: "wss://ws-subscriptions-clob.polymarket.com/ws/market".into(),
            cache_dir: pommarket::clob_capture::resolve_capture_dir(cache.as_deref())
                .map_err(anyhow::Error::msg)?,
            heartbeat: Duration::from_secs(10),
            capacity: 1024,
            max_run: Some(Duration::from_secs(seconds)),
            reconnect_delay: Duration::from_secs(1),
            warn_bytes: u64::MAX / 4,
            limit_bytes: u64::MAX / 2,
            free_floor_bytes: 0,
            pace: Duration::ZERO,
            segment_max_rows: 5_000,
            segment_max_age: Duration::from_secs(60),
            halt: None,
            events: None,
            kind_filters: std::collections::BTreeMap::new(),
            startup_recovery: None,
        },
        receiver,
    )
    .await;
    drop(sender);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "sessions": report.sessions,
            "rows": report.rows,
            "gaps": report.gaps,
            "snapshots": report.snapshots,
            "deltas": report.deltas,
            "trades": report.trades,
            "bytes": report.bytes,
            "status": report.status,
            "sha256": report.sha256,
            "synced_tokens": report.synced_tokens,
            "disk": report.disk,
            "pings": report.pings,
            "pings_sent": report.pings_sent,
            "gap_reasons": report.gap_reasons,
            "parts": report.parts.len(),
            "rotations": report.rotations,
            "queue_high_water": report.queue_high_water,
            "token_states": report.token_states,
        }))?
    );
    Ok(())
}

fn apply_progress(row: &mut Health, progress: &Progress) {
    row.connection_status = progress.phase.clone();
    row.degraded = progress.gap_open_ms.is_some() || progress.parse_errors > 0;
    row.disk_warning = progress.phase == "insufficient_storage";
    row.detail = Some(serde_json::to_string(progress).unwrap_or_else(|_| "{}".into()));
    row.last_heartbeat_at = Some(Utc::now());
    if progress.last_event_us.is_some() {
        row.last_event_at = Some(Utc::now());
    }
    if progress.events_persisted > row.events_today.max(0) as u64 {
        row.events_today = progress.events_persisted as i64;
    }
}

fn report_detail(report: &DriveReport) -> String {
    serde_json::json!({
        "phase": report.status,
        "events_received": report.rows + report.duplicates,
        "events_persisted": report.parts.iter().map(|part| part.rows).sum::<u64>(),
        "duplicates": report.duplicates,
        "parse_errors": report.parse_errors,
        "reconnects": report.sessions.saturating_sub(1),
        "rest_errors": 0,
        "backfill": if report.backfill.is_empty() { "unavailable" } else { report.backfill.as_str() },
        "disk": report.disk,
        "checkpoint": report.checkpoint,
        "manifest_ok": report.manifest_ok,
        "gaps": report.gap_reasons,
        "source": "polymarket_clob_ws",
    })
    .to_string()
}

async fn run_archive_command(command: &str) -> anyhow::Result<()> {
    let cache = pommarket::clob_capture::resolve_capture_dir(None).map_err(anyhow::Error::msg)?;
    let (halt_tx, halt) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let mut terminate =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(signal) => signal,
                Err(_) => return,
            };
        let mut interrupt =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()) {
                Ok(signal) => signal,
                Err(_) => return,
            };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        let _ = halt_tx.send(true);
    });
    match command {
        "rtds" => {
            let cfg = pommarket::config::Config::from_env()?;
            pommarket::init_tracing(&cfg.log_format);
            pommarket::clob_capture::run_rtds_archive(cache, cfg.rtds_url, halt)
                .await
                .map_err(anyhow::Error::msg)
        }
        "data-api" => {
            let wallets = pommarket::clob_capture::archive_wallets();
            if wallets.is_empty() {
                println!("data-api archive idle: CAPTURE_ARCHIVE_WALLETS is empty");
                return Ok(());
            }
            let cfg = pommarket::config::Config::from_env()?;
            pommarket::init_tracing(&cfg.log_format);
            pommarket::clob_capture::run_data_api_archive(cache, cfg.data_api_host, wallets, halt)
                .await
                .map_err(anyhow::Error::msg)
        }
        "polygon" => {
            let cfg = pommarket::config::Config::from_env()?;
            pommarket::init_tracing(&cfg.log_format);
            let rpc = cfg
                .polygon_rpc_url
                .clone()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow::anyhow!("POLYGON_RPC_URL is required"))?;
            let depth = std::env::var("CAPTURE_POLYGON_CONFIRMATIONS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(pommarket::clob_capture::DEFAULT_CONFIRMATIONS);
            let span = std::env::var("CAPTURE_POLYGON_BLOCK_SPAN")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(pommarket::clob_capture::DEFAULT_BLOCK_SPAN);
            pommarket::clob_capture::run_polygon_archive(pommarket::clob_capture::PolygonJob {
                cache,
                rpc,
                chain_id: cfg.chain_id,
                addresses: vec![cfg.ctf_exchange, cfg.neg_risk_exchange],
                depth,
                span,
                halt,
            })
            .await
            .map_err(anyhow::Error::msg)
        }
        _ => unreachable!("archive command is matched before this call"),
    }
}

async fn run_capture_v2(
    cache: PathBuf,
    cfg: pommarket::config::Config,
) -> anyhow::Result<()> {
    let explicit: Vec<String> = std::env::var("CAPTURE_V2_TOKENS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect();
    let db = if explicit.is_empty() {
        if std::env::var("POM_SKIP_STARTUP_MIGRATION").unwrap_or_default() != "true" {
            migrate(&cfg.migration_database_url).await?;
        }
        let db = Arc::new(
            ResilientDbPool::bootstrap(
                cfg.worker_database_url.clone(),
                PoolConnectOptions::capture_from_env(),
            )
            .await,
        );
        db.clone().spawn_watchdog();
        Some(db)
    } else {
        tracing::info!(
            tokens = explicit.len(),
            "capture v2 using CAPTURE_V2_TOKENS"
        );
        None
    };
    let url = std::env::var("CAPTURE_V2_WS_URL").unwrap_or_else(|_| {
        "wss://ws-subscriptions-clob.polymarket.com/ws/market".into()
    });
    let halt = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let halt_signal = Arc::clone(&halt);
    tokio::spawn(async move {
        let mut terminate = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        let mut interrupt = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        halt_signal.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    loop {
        if halt.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::info!("capture v2 stopped");
            return Ok(());
        }
        let mut tokens = match &db {
            Some(db) => match load_v2_tokens(db).await {
                TokenLoad::Ready(tokens) => tokens,
                TokenLoad::Unavailable(err) => {
                    tracing::warn!(error = %err, "capture v2 token load failed; retrying");
                    let _ = write_v2_health(db, "degraded", 0, &err).await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            },
            None => explicit.clone(),
        };
        tokens.sort();
        tokens.dedup();
        if tokens.is_empty() {
            tracing::info!("capture v2 idle: no tokens");
            if let Some(db) = &db {
                let _ = write_v2_health(db, "stopped", 0, "no tokens").await;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        if let Some(db) = &db {
            let _ = write_v2_health(db, "connected", tokens.len() as i32, "capture v2").await;
        }
        tracing::info!(tokens = tokens.len(), "capture v2 session starting");
        let session_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watch_stop = Arc::clone(&session_stop);
        let halt_watch = Arc::clone(&halt);
        let db_watch = db.clone();
        let expected = tokens.clone();
        let watch = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if halt_watch.load(std::sync::atomic::Ordering::Relaxed) {
                    watch_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                if let Some(db) = &db_watch {
                    let load = load_v2_tokens(db).await;
                    if subscription_should_restart(&expected, &load) {
                        let next = match &load {
                            TokenLoad::Ready(next) => next.len(),
                            TokenLoad::Unavailable(_) => expected.len(),
                        };
                        tracing::info!(
                            previous = expected.len(),
                            next,
                            "capture v2 token set changed; restarting the session"
                        );
                        watch_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                        break;
                    }
                    if let TokenLoad::Unavailable(err) = &load {
                        tracing::warn!(
                            error = %err,
                            "capture v2 kept the current subscription during a database outage"
                        );
                    }
                }
            }
        });
        let capture = cache.clone();
        let socket_url = url.clone();
        let session_tokens = tokens.clone();
        let stop = Arc::clone(&session_stop);
        let joined = tokio::task::spawn_blocking(move || {
            capture_v2::service::run_socket(&capture, &socket_url, &session_tokens, stop)
        })
        .await
        .map_err(|err| anyhow::anyhow!(err.to_string()))?;
        watch.abort();
        if let Err(err) = joined {
            tracing::error!(error = %err, "capture v2 session failed");
            if let Some(db) = &db {
                let _ = write_v2_health(db, "degraded", tokens.len() as i32, &err).await;
            }
            if halt.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(anyhow::anyhow!(err));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        if halt.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(db) = &db {
                let _ = write_v2_health(db, "stopped", tokens.len() as i32, "stopped").await;
            }
            tracing::info!("capture v2 stopped");
            return Ok(());
        }
        tracing::warn!("capture v2 session ended; starting another session");
    }
}

async fn load_v2_tokens(db: &Arc<ResilientDbPool>) -> TokenLoad {
    match with_worker_pool(db, |pool| async move {
        Ok(load_capture_v2_tokens(&pool).await)
    })
    .await
    {
        Ok(load) => load,
        Err(err) => TokenLoad::Unavailable(err.to_string()),
    }
}

async fn write_v2_health(
    db: &Arc<ResilientDbPool>,
    status: &str,
    tokens: i32,
    detail: &str,
) -> anyhow::Result<()> {
    let status = status.to_string();
    let detail = detail.to_string();
    with_worker_pool(db, |pool| {
        let status = status.clone();
        let detail = detail.clone();
        async move {
            let mut tx = begin_as(&pool, None, "worker").await?;
            let mut row = health(&mut tx).await.unwrap_or_else(|_| idle_health());
            row.connection_status = status;
            row.subscribed_tokens = tokens;
            row.last_heartbeat_at = Some(Utc::now());
            row.detail = Some(detail);
            row.degraded = row.connection_status == "degraded";
            let _ = write_health(&mut tx, &row).await;
            tx.commit().await?;
            Ok(())
        }
    })
    .await
}

fn idle_health() -> Health {
    Health {
        connection_status: "stopped".into(),
        last_heartbeat_at: None,
        last_event_at: None,
        subscribed_markets: 0,
        subscribed_tokens: 0,
        events_today: 0,
        parquet_bytes: 0,
        gap_count: 0,
        degraded: false,
        disk_warning: false,
        token_sync: json!([]),
        detail: None,
    }
}
