use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::capture_supervisor::{
    admin_recording_status, admin_recording_status_label, process_running, recording_phase,
    recording_state_label, RecordingPhase,
};
use crate::clob_capture::{
    desired_tokens, health, open_gap_count, settings, supervisor_state, watchlist, Health, Settings,
};
use crate::db::Tx;
use crate::historical_backtest::{load_catalog, Catalog, MarketEntry};
use crate::historical_data::grouping::{
    group_market_items, group_matches_query, market_matches_query, paginate_catalog_rows,
};
use crate::historical_data::recording_events::recording_quality_summary;
use crate::historical_data::sources::{sources_payload, unified_markets, UnifiedMarket};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarketCatalogScope {
    Watchlist,
    Archive,
    All,
}

impl MarketListQuery {
    pub fn resolved_scope(&self) -> MarketCatalogScope {
        match self
            .scope
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some(s) if s == "archive" => MarketCatalogScope::Archive,
            Some(s) if s == "all" => MarketCatalogScope::All,
            _ => MarketCatalogScope::Watchlist,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct MarketListQuery {
    pub q: Option<String>,
    pub recording: Option<String>,
    pub quality: Option<String>,
    pub backtest_ready: Option<bool>,
    pub sort: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    /// `watchlist` (default) | `archive` | `all`
    pub scope: Option<String>,
}

/// Catalog bucket for a unified market row (watchlist membership is `watch_id`, not `record_enabled` alone).
pub fn catalog_membership(
    row: &UnifiedMarket,
    catalog: &Catalog,
    has_segment_stats: bool,
) -> &'static str {
    if row.watch_id.is_some() {
        "watchlist"
    } else if row.sources.contains("archive")
        || catalog.markets.contains_key(&row.condition_id)
        || has_segment_stats
    {
        "archive"
    } else {
        "other"
    }
}

fn scope_matches(scope: MarketCatalogScope, membership: &str) -> bool {
    match scope {
        MarketCatalogScope::Watchlist => membership == "watchlist",
        MarketCatalogScope::Archive => membership == "archive",
        MarketCatalogScope::All => true,
    }
}

#[derive(Clone, sqlx::FromRow, Default)]
struct ConditionStats {
    condition_id: String,
    events: i64,
    bytes: i64,
    gaps: i64,
    segments: i64,
    first_ms: Option<i64>,
    last_ms: Option<i64>,
    capturing: i64,
}

pub struct RecordingFlags {
    pub global_enabled: bool,
    pub record_requested: bool,
    pub token_subscribed: bool,
    pub websocket_phase: String,
    pub events_received: bool,
    pub parquet_persisted: bool,
    pub recording_active: bool,
}

pub fn recording_flags(
    prefs: &Settings,
    health: &Health,
    record_enabled: bool,
    tokens_subscribed: bool,
    capturing: bool,
    segment_bytes: i64,
) -> RecordingFlags {
    let global_enabled = prefs.enabled;
    let token_subscribed = tokens_subscribed;
    let live = matches!(
        health.connection_status.as_str(),
        "live" | "resubscribed" | "reconnecting" | "awaiting_snapshot" | "connected"
    );
    let events_received = health.last_event_at.is_some();
    let parquet_persisted = segment_bytes > 0 || health.parquet_bytes > 0;
    let recording_active =
        global_enabled && record_enabled && token_subscribed && live && capturing;
    RecordingFlags {
        global_enabled,
        record_requested: record_enabled,
        token_subscribed,
        websocket_phase: health.connection_status.clone(),
        events_received,
        parquet_persisted,
        recording_active,
    }
}

pub async fn status_overview(tx: &mut Tx<'_>) -> Result<Value, String> {
    let prefs = settings(tx).await?;
    let sup = supervisor_state(tx).await?;
    let live = health(tx).await?;
    let watches = watchlist(tx).await?;
    let target_token_count = desired_tokens(tx).await?.len() as i64;
    let token_targets: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clob_capture_subscriptions WHERE ended_at IS NULL",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let running = process_running(&live);
    let open_gaps = open_gap_count(tx).await?;
    let heartbeat_fresh = live
        .last_heartbeat_at
        .map(|at| Utc::now().signed_duration_since(at) <= chrono::Duration::seconds(45))
        .unwrap_or(false);
    let phase = recording_phase(&live, running, target_token_count, open_gaps);
    let phase_str = recording_phase_label(&phase);
    let admin_status = admin_recording_status(
        &live,
        &phase,
        running,
        open_gaps,
        sup.supervisor_last_error.as_deref(),
    );
    let admin_status_str = admin_recording_status_label(&admin_status);
    let quality = recording_quality_summary(tx).await?;
    let service_warning = sup.supervisor_desired == "running"
        && matches!(
            phase,
            RecordingPhase::Stopped | RecordingPhase::Error | RecordingPhase::Starting
        )
        && prefs.enabled;
    Ok(json!({
        "capture_enabled": prefs.enabled,
        "capture_permission_enabled": prefs.enabled,
        "supervisor_desired": sup.supervisor_desired,
        "supervisor_version": sup.supervisor_version,
        "supervisor_operation": sup.supervisor_operation,
        "supervisor_last_error": sup.supervisor_last_error,
        "supervisor_last_error_stage": sup.supervisor_last_error_stage,
        "supervisor_last_reconcile_at": sup.supervisor_last_reconcile_at,
        "recording_phase": phase_str,
        "recording_state": recording_state_label(&phase),
        "admin_recording_status": admin_status_str,
        "target_token_count": target_token_count,
        "capture_process_running": running,
        "heartbeat_fresh": heartbeat_fresh,
        "process_observed_via_heartbeat": running,
        "capture_process_status": if running { "running" } else { "stopped" },
        "database_desired_state": sup.supervisor_desired,
        "connection_status": live.connection_status,
        "websocket_status": live.connection_status,
        "last_heartbeat_at": live.last_heartbeat_at,
        "last_event_at": live.last_event_at,
        "subscribed_tokens": live.subscribed_tokens,
        "subscribed_markets": live.subscribed_markets,
        "events_today": live.events_today,
        "parquet_bytes": live.parquet_bytes,
        "gap_count": live.gap_count,
        "open_gaps": open_gaps,
        "degraded": live.degraded,
        "disk_warning": live.disk_warning,
        "detail": live.detail,
        "catalog_markets": watches.len(),
        "active_subscriptions": token_targets,
        "recording_configured": prefs.enabled && watches.iter().any(|w| w.record_enabled),
        "recording_active": matches!(phase, RecordingPhase::RecordingActive | RecordingPhase::Degraded),
        "capture_service_warning": service_warning,
        "capture_service_warning_note": if service_warning {
            "Recording was requested, but capture is not fully active yet. Check supervisor errors and HDD mount on the capture host."
        } else {
            ""
        },
        "data_quality": quality,
        "capture_workflow": [
            "Import markets and enable per-market recording.",
            "Use Start recording to set desired state and start pom-clob-capture via the capture supervisor on the host.",
            "Confirm recording phase is active, subscribed tokens match targets, and parquet bytes increase.",
            "Use Stop recording for graceful shutdown; supervisor resumes after reboot only if recording was started.",
        ],
    }))
}

fn recording_phase_label(phase: &RecordingPhase) -> &'static str {
    match phase {
        RecordingPhase::Stopped => "stopped",
        RecordingPhase::Starting => "starting",
        RecordingPhase::Connecting => "connecting",
        RecordingPhase::RecordingActive => "recording_active",
        RecordingPhase::Degraded => "degraded",
        RecordingPhase::Stopping => "stopping",
        RecordingPhase::Error => "error",
    }
}

pub async fn list_markets(
    tx: &mut Tx<'_>,
    catalog: &Catalog,
    query: &MarketListQuery,
) -> Result<Value, String> {
    let mut unified = unified_markets(tx, catalog).await?;
    let stats = stats_map(tx).await?;
    for (condition_id, _) in &stats {
        unified
            .entry(condition_id.clone())
            .or_insert_with(|| UnifiedMarket::new(condition_id.clone()));
    }
    let scope = query.resolved_scope();
    let mut total_active = 0usize;
    let mut total_archive = 0usize;
    let mut total_other = 0usize;
    for row in unified.values() {
        let has_stats = stats.contains_key(&row.condition_id);
        match catalog_membership(row, catalog, has_stats) {
            "watchlist" => total_active += 1,
            "archive" => total_archive += 1,
            _ => total_other += 1,
        }
    }
    let total_all = total_active + total_archive + total_other;
    let subs = subscribed_tokens(tx).await?;
    let sub_conditions = subscribed_conditions(tx).await?;
    let prefs = settings(tx).await?;
    let live = health(tx).await?;
    let needle = query.q.as_deref().unwrap_or("").trim().to_lowercase();
    let mut items: Vec<Value> = Vec::new();
    for row in unified.into_values() {
        let has_stats = stats.contains_key(&row.condition_id);
        let membership = catalog_membership(&row, catalog, has_stats);
        if !scope_matches(scope, membership) {
            continue;
        }
        let stat = stats
            .get(&row.condition_id)
            .cloned()
            .unwrap_or_else(|| ConditionStats {
                condition_id: row.condition_id.clone(),
                ..Default::default()
            });
        let catalog_entry = catalog.markets.get(&row.condition_id);
        let flags = build_flags(&prefs, &live, &row, &subs, &sub_conditions, &stat);
        let backtest = backtest_ready(catalog_entry, &row);
        if query.backtest_ready == Some(true) && !backtest.ready {
            continue;
        }
        let recording = recording_label(&flags);
        if let Some(filter) = query.recording.as_deref() {
            if !recording_filter_matches(filter, &flags, &recording) {
                continue;
            }
        }
        let quality = quality_label(catalog_entry, &stat, backtest.ready);
        if let Some(filter) = query.quality.as_deref() {
            if !quality.starts_with(filter) && filter != quality {
                continue;
            }
        }
        let mut payload = market_json(
            &row,
            &stat,
            catalog_entry,
            &flags,
            &recording,
            &quality,
            backtest,
        );
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("kind".into(), json!("market"));
            obj.insert("catalog_scope".into(), json!(membership));
            obj.insert("in_capture_scope".into(), json!(row.watch_id.is_some()));
        }
        items.push(payload);
    }
    sort_items(&mut items, query.sort.as_deref());
    let total_markets = items.len();
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let offset = query.offset.unwrap_or(0).max(0) as usize;
    let (groups, standalone) = group_market_items(items);
    let mut catalog_rows: Vec<Value> = groups;
    catalog_rows.extend(standalone);
    if !needle.is_empty() {
        catalog_rows.retain(|row| {
            if row.get("kind").and_then(|v| v.as_str()) == Some("event_group") {
                group_matches_query(row, &needle)
            } else {
                market_matches_query(row, &needle)
            }
        });
    }
    let total_rows = catalog_rows.len();
    let page = paginate_catalog_rows(catalog_rows, offset, limit as usize);
    let scope_label = match scope {
        MarketCatalogScope::Watchlist => "watchlist",
        MarketCatalogScope::Archive => "archive",
        MarketCatalogScope::All => "all",
    };
    Ok(json!({
        "total": total_rows,
        "total_markets": total_markets,
        "total_active": total_active,
        "total_archive": total_archive,
        "total_all": total_all,
        "scope": scope_label,
        "items": page,
        "catalog_indexed": catalog.indexed,
        "view": "grouped",
    }))
}

pub async fn market_detail(
    tx: &mut Tx<'_>,
    catalog: &Catalog,
    condition_id: &str,
) -> Result<Value, String> {
    let map = unified_markets(tx, catalog).await?;
    let Some(row) = map.get(condition_id).cloned() else {
        return Err("market not found in unified catalog".into());
    };
    let stat = stats_map(tx)
        .await?
        .get(condition_id)
        .cloned()
        .unwrap_or_else(|| ConditionStats {
            condition_id: condition_id.into(),
            ..Default::default()
        });
    let subs = subscribed_tokens(tx).await?;
    let sub_conditions = subscribed_conditions(tx).await?;
    let prefs = settings(tx).await?;
    let live = health(tx).await?;
    let catalog_entry = catalog.markets.get(condition_id);
    let flags = build_flags(&prefs, &live, &row, &subs, &sub_conditions, &stat);
    let backtest = backtest_ready(catalog_entry, &row);
    let segments: Vec<Value> = sqlx::query_as::<_, (Uuid, Option<i64>, Option<i64>, i64, i64, String, i64)>(
        "SELECT id, data_start_ms, data_end_ms, row_count, byte_size, status, gap_count
         FROM clob_capture_segments WHERE condition_id = $1 ORDER BY loaded_at DESC LIMIT 200",
    )
    .bind(condition_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?
    .into_iter()
    .map(|(id, start, end, events, bytes, status, gaps)| {
        json!({
            "id": id, "start_ms": start, "end_ms": end, "events": events, "bytes": bytes, "status": status, "gaps": gaps,
        })
    })
    .collect();
    let gaps: Vec<Value> = sqlx::query_as::<_, (Uuid, String, Option<String>, DateTime<Utc>, Option<DateTime<Utc>>)>(
        "SELECT id, reason, detail, started_at, ended_at FROM clob_capture_gaps WHERE condition_id = $1 ORDER BY started_at DESC LIMIT 50",
    )
    .bind(condition_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?
    .into_iter()
    .map(|(id, reason, detail, started, ended)| json!({
        "id": id, "reason": reason, "detail": detail, "started_at": started, "ended_at": ended,
    }))
    .collect();
    let recording = recording_label(&flags);
    let quality = quality_label(catalog_entry, &stat, backtest.ready);
    let event_kinds = segment_event_kind_totals(tx, condition_id).await?;
    let by_token = segment_totals_by_token(tx, condition_id).await?;
    let retention_history =
        crate::historical_data::retention::retention_history(tx, condition_id, 20)
            .await
            .unwrap_or_default();
    let capture_progress = parse_capture_progress(&live);
    Ok(json!({
        "market": market_json(&row, &stat, catalog_entry, &flags, &recording, &quality, backtest),
        "overview": market_overview_json(&row, &stat, &flags, &subs, condition_id, &recording),
        "storage": market_storage_json(&row, &stat, &by_token),
        "events_by_kind": event_kinds,
        "capture_progress": capture_progress,
        "quality_detail": market_quality_json(&live, &stat, catalog_entry),
        "retention": {
            "max_storage_bytes": row.max_storage_bytes,
            "retention_days": row.retention_days,
            "retention_enabled": row.retention_enabled,
            "history": retention_history,
        },
        "segments": segments,
        "gaps": gaps,
        "stats_updated_at": Utc::now(),
        "timeline_note": "Segment rows are the accumulation timeline. Wall-clock gap intervals are listed separately.",
    }))
}

fn parse_capture_progress(live: &Health) -> Value {
    let parsed: Value = live
        .detail
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(json!({}));
    json!({
        "websocket_received": parsed.get("events_received"),
        "persisted": parsed.get("events_persisted"),
        "duplicates": parsed.get("duplicates"),
        "parse_errors": parsed.get("parse_errors"),
        "reconnects": parsed.get("reconnects"),
        "note": "Global capture process metrics; not per-market.",
    })
}

fn market_overview_json(
    row: &UnifiedMarket,
    stat: &ConditionStats,
    flags: &RecordingFlags,
    subs: &BTreeSet<String>,
    condition_id: &str,
    recording: &str,
) -> Value {
    json!({
        "question": row.question,
        "condition_id": condition_id,
        "recording_status": recording,
        "record_enabled": row.record_enabled,
        "subscribed_tokens": row.outcomes.iter().filter(|(_, t)| subs.contains(t)).count(),
        "outcome_count": row.outcomes.len(),
        "events": stat.events,
        "bytes": stat.bytes,
        "segments_complete": stat.segments,
        "capturing_segments": stat.capturing,
        "first_ms": stat.first_ms,
        "last_ms": stat.last_ms,
        "subscription_active": flags.token_subscribed,
        "websocket_status": flags.websocket_phase,
    })
}

fn market_storage_json(row: &UnifiedMarket, stat: &ConditionStats, by_token: &[Value]) -> Value {
    let cap = row.max_storage_bytes.filter(|c| *c > 0);
    json!({
        "used_bytes": stat.bytes,
        "max_bytes": cap,
        "fill_pct": cap.map(|c| (stat.bytes as f64 / c as f64 * 100.0).min(100.0)),
        "unlimited_storage": cap.is_none(),
        "by_token": by_token,
    })
}

fn market_quality_json(
    live: &Health,
    stat: &ConditionStats,
    catalog_entry: Option<&MarketEntry>,
) -> Value {
    json!({
        "gaps": stat.gaps.max(catalog_entry.map(|e| e.gaps as i64).unwrap_or(0)),
        "lifetime_gap_count": live.gap_count,
        "degraded": live.degraded,
        "connection_status": live.connection_status,
    })
}

async fn segment_event_kind_totals(tx: &mut Tx<'_>, condition_id: &str) -> Result<Value, String> {
    let row: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(snapshot_count),0), COALESCE(SUM(delta_count),0), COALESCE(SUM(trade_count),0), COALESCE(SUM(row_count),0)
         FROM clob_capture_segments WHERE condition_id = $1 AND status = 'complete'",
    )
    .bind(condition_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    let (snap, delta, trade, rows) = row;
    let other = rows.saturating_sub(snap + delta + trade);
    Ok(json!({
        "book": { "rows": snap, "note": "snapshot_count in segment manifests" },
        "price_change": { "rows": delta, "note": "delta_count maps to price_change rows" },
        "last_trade_price": { "rows": trade },
        "other_kinds": { "rows": other.max(0) },
        "total_rows": rows,
    }))
}

async fn segment_totals_by_token(
    tx: &mut Tx<'_>,
    condition_id: &str,
) -> Result<Vec<Value>, String> {
    let rows: Vec<(String, i64, i64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT token_id, COUNT(*)::bigint, COALESCE(SUM(row_count),0), COALESCE(SUM(byte_size),0),
                COALESCE(SUM(snapshot_count),0), COALESCE(SUM(delta_count),0), COALESCE(SUM(trade_count),0)
         FROM clob_capture_segments WHERE condition_id = $1 AND status = 'complete'
         GROUP BY token_id ORDER BY token_id",
    )
    .bind(condition_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(token_id, files, rows, bytes, snap, delta, trade)| {
            json!({
                "token_id": token_id,
                "segment_count": files,
                "rows": rows,
                "bytes": bytes,
                "snapshots": snap,
                "deltas": delta,
                "trades": trade,
            })
        })
        .collect())
}

pub async fn quality_overview(tx: &mut Tx<'_>, catalog: &Catalog) -> Result<Value, String> {
    let unified = unified_markets(tx, catalog).await?;
    let stats = stats_map(tx).await?;
    let live = health(tx).await?;
    let items: Vec<Value> = unified
        .values()
        .map(|row| {
            let stat = stats.get(&row.condition_id);
            let entry = catalog.markets.get(&row.condition_id);
            json!({
                "condition_id": row.condition_id,
                "question": row.question,
                "sources": sources_payload(row),
                "gaps": stat.map(|s| s.gaps).unwrap_or(0),
                "segments": stat.map(|s| s.segments).unwrap_or(0),
                "capturing": stat.map(|s| s.capturing).unwrap_or(0),
                "l2_ready": entry.map(|e| e.l2_ready).unwrap_or(false),
                "backtest_ready": entry.map(|e| e.l2_ready && e.gaps == 0).unwrap_or(false),
            })
        })
        .collect();
    let quality = recording_quality_summary(tx).await?;
    Ok(json!({
        "items": items,
        "reconnects": format!("Connection status: {}", live.connection_status),
        "summary": quality,
    }))
}

pub fn storage_overview(catalog: &Catalog, capture_dir: &Path) -> Result<Value, String> {
    let mount = storage_mount_facts(capture_dir);
    let segment_count = catalog.segments.len();
    let archive_bytes: u64 = catalog.segments.values().map(|s| s.bytes).sum();
    Ok(json!({
        "capture_dir": capture_dir.to_string_lossy(),
        "catalog_indexed": catalog.indexed,
        "archive_bytes": archive_bytes,
        "segment_count": segment_count,
        "market_count": catalog.markets.len(),
        "mount": mount,
    }))
}

struct BacktestReadyView {
    ready: bool,
    reasons: Vec<String>,
    l2_yes: bool,
    l2_no: bool,
}

fn backtest_ready(entry: Option<&MarketEntry>, row: &UnifiedMarket) -> BacktestReadyView {
    let mut reasons = Vec::new();
    let no = row.no_token_id.as_deref().unwrap_or("");
    if row.yes_token_id.is_empty() || no.is_empty() {
        reasons.push("Missing YES or NO token metadata".into());
    }
    if row.end_ts_ms.unwrap_or(0) <= 0 {
        reasons.push("Missing expiration metadata".into());
    }
    let Some(entry) = entry else {
        reasons.push("No archive segments indexed for this market".into());
        return BacktestReadyView {
            ready: false,
            reasons,
            l2_yes: false,
            l2_no: false,
        };
    };
    let l2_yes = entry
        .tokens
        .get(&row.yes_token_id)
        .map(|t| t.books > 0)
        .unwrap_or(false);
    let l2_no = entry.tokens.get(no).map(|t| t.books > 0).unwrap_or(false);
    if !l2_yes {
        reasons.push("Missing YES L2".into());
    }
    if !l2_no {
        reasons.push("Missing NO L2".into());
    }
    if entry.gaps > 0 {
        reasons.push(format!("Data gaps ({})", entry.gaps));
    }
    if !entry.manifest_ok {
        reasons.push("Manifest or checksum problem".into());
    }
    BacktestReadyView {
        ready: reasons.is_empty() && entry.l2_ready,
        reasons,
        l2_yes,
        l2_no,
    }
}

fn market_json(
    row: &UnifiedMarket,
    stat: &ConditionStats,
    catalog_entry: Option<&MarketEntry>,
    flags: &RecordingFlags,
    recording: &str,
    quality: &str,
    backtest: BacktestReadyView,
) -> Value {
    let duration_ms = match (stat.first_ms, stat.last_ms) {
        (Some(a), Some(b)) if b >= a => Some(b - a),
        _ => None,
    };
    let storage_limit_pct = row
        .max_storage_bytes
        .filter(|cap| *cap > 0)
        .map(|cap| (stat.bytes as f64 / cap as f64 * 100.0).min(100.0));
    let outcomes: Vec<Value> = row
        .outcomes
        .iter()
        .map(|(name, token)| json!({ "name": name, "token_id": token }))
        .collect();
    let flag_payload = json!({
        "global_enabled": flags.global_enabled,
        "record_requested": flags.record_requested,
        "token_subscribed": flags.token_subscribed,
        "websocket_connected": matches!(flags.websocket_phase.as_str(), "live" | "resubscribed" | "reconnecting" | "awaiting_snapshot" | "connected"),
        "events_received": flags.events_received,
        "parquet_persisted": flags.parquet_persisted,
        "recording_active": flags.recording_active,
    });
    json!({
        "id": row.watch_id,
        "condition_id": row.condition_id,
        "question": row.question,
        "market_slug": row.market_slug,
        "event_slug": row.event_slug,
        "gamma_event_id": row.gamma_event_id,
        "gamma_event_title": row.gamma_event_title,
        "category": row.category,
        "icon_url": row.icon_url,
        "yes_token_id": row.yes_token_id,
        "no_token_id": row.no_token_id,
        "outcomes": outcomes,
        "outcome_count": row.outcomes.len(),
        "end_ts_ms": row.end_ts_ms,
        "end_ts_sec": row.end_ts_ms.map(|ms| ms / 1000),
        "record_enabled": row.record_enabled,
        "sources": sources_payload(row),
        "strategy_ids": row.strategy_ids.iter().cloned().collect::<Vec<_>>(),
        "subscription_active": flags.token_subscribed,
        "historical_recording_requested": row.record_enabled && row.watch_id.is_some(),
        "recording_status": recording,
        "connection_status": flags.websocket_phase,
        "first_ms": stat.first_ms,
        "last_ms": stat.last_ms,
        "duration_ms": duration_ms,
        "events": stat.events,
        "bytes": stat.bytes,
        "segments": stat.segments,
        "gaps": stat.gaps.max(catalog_entry.map(|e| e.gaps as i64).unwrap_or(0)),
        "l2_ready": catalog_entry.map(|e| e.l2_ready).unwrap_or(false),
        "l2_yes": backtest.l2_yes,
        "l2_no": backtest.l2_no,
        "backtest_ready": backtest.ready,
        "backtest_blockers": backtest.reasons,
        "data_quality": quality,
        "flags": flag_payload,
        "catalog_events": catalog_entry.map(|e| e.events).unwrap_or(0),
        "catalog_min_ms": catalog_entry.and_then(|e| e.min_ts_ms),
        "catalog_max_ms": catalog_entry.and_then(|e| e.max_ts_ms),
        "max_storage_bytes": row.max_storage_bytes,
        "retention_days": row.retention_days,
        "retention_enabled": row.retention_enabled,
        "storage_used_bytes": stat.bytes,
        "storage_limit_pct": storage_limit_pct,
    })
}

/// Recording flags for a catalog row (same path as `list_markets`).
pub async fn catalog_recording_flags(
    tx: &mut Tx<'_>,
    catalog: &Catalog,
    condition_id: &str,
) -> Result<RecordingFlags, String> {
    let map = unified_markets(tx, catalog).await?;
    let row = map
        .get(condition_id)
        .ok_or_else(|| format!("market {condition_id} not in catalog"))?;
    let subs = subscribed_tokens(tx).await?;
    let sub_conditions = subscribed_conditions(tx).await?;
    let stats = stats_map(tx).await?;
    let stat = stats
        .get(condition_id)
        .cloned()
        .unwrap_or_else(|| ConditionStats {
            condition_id: condition_id.to_string(),
            ..Default::default()
        });
    let prefs = settings(tx).await?;
    let live = health(tx).await?;
    Ok(build_flags(
        &prefs,
        &live,
        row,
        &subs,
        &sub_conditions,
        &stat,
    ))
}

fn build_flags(
    prefs: &Settings,
    live: &Health,
    row: &UnifiedMarket,
    subs: &BTreeSet<String>,
    sub_conditions: &BTreeSet<String>,
    stat: &ConditionStats,
) -> RecordingFlags {
    let condition_subscribed = sub_conditions.contains(&row.condition_id);
    let tokens_subscribed = if row.outcomes.len() > 1 {
        row.outcomes.iter().all(|(_, token)| subs.contains(token))
    } else {
        let no = row.no_token_id.as_deref().unwrap_or("");
        let yes_sub = !row.yes_token_id.is_empty() && subs.contains(&row.yes_token_id);
        let no_sub = no.is_empty() || subs.contains(no);
        condition_subscribed || (yes_sub && no_sub)
    };
    recording_flags(
        prefs,
        live,
        row.record_enabled && row.watch_id.is_some(),
        tokens_subscribed,
        stat.capturing > 0,
        stat.bytes,
    )
}

fn recording_label(flags: &RecordingFlags) -> String {
    if !flags.global_enabled {
        return "capture_off".into();
    }
    if !flags.record_requested {
        if flags.token_subscribed {
            return "subscribed_not_recording".into();
        }
        return "recording_disabled".into();
    }
    if !flags.token_subscribed {
        return "not_subscribed".into();
    }
    if flags.recording_active {
        return "recording".into();
    }
    if flags.parquet_persisted && flags.events_received {
        return "idle_with_data".into();
    }
    if matches!(
        flags.websocket_phase.as_str(),
        "live" | "reconnecting" | "awaiting_snapshot" | "resubscribed"
    ) {
        return "connected_no_segments".into();
    }
    "waiting".into()
}

fn quality_label(
    entry: Option<&MarketEntry>,
    stat: &ConditionStats,
    backtest_ready: bool,
) -> String {
    if backtest_ready {
        "ready_for_backtest".into()
    } else if stat.segments == 0 {
        "no_data".into()
    } else if stat.gaps > 0 || entry.is_some_and(|e| e.gaps > 0) {
        "gaps".into()
    } else if entry.is_some_and(|e| !e.l2_ready) {
        "incomplete_l2".into()
    } else {
        "accumulating".into()
    }
}

fn recording_filter_matches(filter: &str, flags: &RecordingFlags, label: &str) -> bool {
    match filter {
        "recording" => flags.recording_active,
        "enabled" => flags.record_requested && flags.global_enabled,
        "disabled" => !flags.record_requested || !flags.global_enabled,
        "ready" => label == "idle_with_data" || label == "recording",
        other => label == other,
    }
}

fn matches_query(row: &UnifiedMarket, needle: &str) -> bool {
    row.condition_id.to_lowercase().contains(needle)
        || row
            .question
            .as_deref()
            .is_some_and(|q| q.to_lowercase().contains(needle))
        || row
            .market_slug
            .as_deref()
            .is_some_and(|s| s.to_lowercase().contains(needle))
        || row
            .event_slug
            .as_deref()
            .is_some_and(|s| s.to_lowercase().contains(needle))
}

fn sort_items(items: &mut [Value], sort: Option<&str>) {
    let key = sort.unwrap_or("name");
    items.sort_by(|a, b| {
        let cmp = match key {
            "events" => a["events"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&b["events"].as_i64().unwrap_or(0)),
            "last" => a["last_ms"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&b["last_ms"].as_i64().unwrap_or(0)),
            "gaps" => a["gaps"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&b["gaps"].as_i64().unwrap_or(0)),
            "bytes" => a["bytes"]
                .as_i64()
                .unwrap_or(0)
                .cmp(&b["bytes"].as_i64().unwrap_or(0)),
            _ => a["question"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["question"].as_str().unwrap_or("").to_lowercase()),
        };
        cmp.reverse()
    });
}

async fn stats_map(tx: &mut Tx<'_>) -> Result<BTreeMap<String, ConditionStats>, String> {
    let rows: Vec<ConditionStats> = sqlx::query_as(
        "SELECT condition_id,
            COALESCE(SUM(row_count)::bigint, 0) AS events,
            COALESCE(SUM(byte_size)::bigint, 0) AS bytes,
            COALESCE(SUM(gap_count)::bigint, 0) AS gaps,
            COUNT(*)::bigint AS segments,
            MIN(data_start_ms) AS first_ms,
            MAX(data_end_ms) AS last_ms,
            COALESCE(SUM(CASE WHEN status = 'capturing' THEN 1 ELSE 0 END)::bigint, 0) AS capturing
         FROM clob_capture_segments
         GROUP BY condition_id",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(rows
        .into_iter()
        .map(|r| (r.condition_id.clone(), r))
        .collect())
}

async fn subscribed_conditions(tx: &mut Tx<'_>) -> Result<BTreeSet<String>, String> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT condition_id FROM clob_capture_subscriptions WHERE ended_at IS NULL AND condition_id IS NOT NULL",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(rows.into_iter().collect())
}

async fn subscribed_tokens(tx: &mut Tx<'_>) -> Result<BTreeSet<String>, String> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT token_id FROM clob_capture_subscriptions WHERE ended_at IS NULL",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(rows.into_iter().collect())
}

fn storage_mount_facts(capture_dir: &Path) -> Value {
    let guard = std::env::var("CLOB_CAPTURE_MOUNT_GUARD").ok().as_deref() == Some("1");
    let marker = capture_dir.join(crate::clob_capture::MARKER_NAME);
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mounted = if guard {
        crate::clob_capture::is_mount_point(&mountinfo, capture_dir)
    } else {
        capture_dir.is_dir()
    };
    json!({
        "mount_guard": guard,
        "hdd_marker_present": marker.is_file(),
        "mounted": mounted,
        "available": capture_dir.is_dir(),
    })
}

pub fn load_disk_catalog(capture_dir: &Path) -> Catalog {
    load_catalog(capture_dir)
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn recording_not_active_when_process_stopped() {
        let prefs = Settings {
            enabled: true,
            warn_bytes: 0,
            limit_bytes: 0,
            free_floor_bytes: 0,
        };
        let health = Health {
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
            token_sync: serde_json::json!({}),
            detail: None,
        };
        let flags = recording_flags(&prefs, &health, true, true, true, 10);
        assert!(!flags.recording_active);
        assert_eq!(recording_label(&flags), "waiting");
    }

    #[test]
    fn permission_on_is_not_process_running() {
        let stale = Utc::now() - chrono::Duration::seconds(120);
        let health = Health {
            connection_status: "stopped".into(),
            last_heartbeat_at: Some(stale),
            last_event_at: None,
            subscribed_markets: 0,
            subscribed_tokens: 0,
            events_today: 0,
            parquet_bytes: 0,
            gap_count: 0,
            degraded: false,
            disk_warning: false,
            token_sync: serde_json::json!({}),
            detail: None,
        };
        let process_running = health
            .last_heartbeat_at
            .map(|at| Utc::now().signed_duration_since(at) <= chrono::Duration::seconds(45))
            .unwrap_or(false)
            && !matches!(
                health.connection_status.as_str(),
                "stopped" | "idle" | "offline"
            );
        assert!(!process_running);
    }
}
