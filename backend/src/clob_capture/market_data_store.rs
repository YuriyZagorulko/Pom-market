//! Database access for per-user market data preferences.
//! Segment paths are read only by the retention and rollup jobs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::clob_capture::logic::DesiredToken;
use crate::clob_capture::market_data::{
    book_quote, coverage, daily_forecast, fate_for_policy, kind_catalog, normalize_kinds,
    normalize_retention, shared_fate, trade_stats, RetentionPolicy, SegmentFate, SegmentSpan,
    SUPPORTED_KINDS,
};
use crate::clob_capture::{desired_tokens, health, settings};
use crate::db::Tx;

#[derive(sqlx::FromRow)]
struct PrefRow {
    condition_id: String,
    question: Option<String>,
    category: Option<String>,
    yes_token_id: Option<String>,
    no_token_id: Option<String>,
    capture_enabled: bool,
    kinds: Value,
    retention_days: Option<i32>,
    auto_delete: bool,
}

#[derive(sqlx::FromRow)]
struct StatRow {
    condition_id: String,
    rows: i64,
    bytes: i64,
    snapshots: i64,
    deltas: i64,
    trades: i64,
    gaps: i64,
    segments: i64,
    first_ms: Option<i64>,
    last_ms: Option<i64>,
    capturing: i64,
}

pub async fn preference_targets(tx: &mut Tx<'_>) -> Result<Vec<DesiredToken>, String> {
    let rows: Vec<(Uuid, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT user_id, condition_id, yes_token_id, no_token_id FROM market_data_preferences WHERE capture_enabled",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let mut out = Vec::new();
    for (user_id, condition_id, yes, no) in rows {
        for (token, outcome) in [
            (yes.unwrap_or_default(), "yes"),
            (no.unwrap_or_default(), "no"),
        ] {
            if token.is_empty() {
                continue;
            }
            let mut consumers = BTreeSet::new();
            consumers.insert(format!("user:{user_id}"));
            out.push(DesiredToken {
                condition_id: condition_id.clone(),
                token_id: token,
                outcome: outcome.into(),
                consumers,
            });
        }
    }
    Ok(out)
}

pub async fn kind_filters(tx: &mut Tx<'_>) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT condition_id, kinds FROM market_data_preferences WHERE capture_enabled",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (condition, kinds) in rows {
        let names = kinds
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        out.entry(condition).or_default().extend(names);
    }
    Ok(out)
}

pub async fn capture_targets(
    tx: &mut Tx<'_>,
) -> Result<(Vec<DesiredToken>, BTreeMap<String, BTreeSet<String>>), String> {
    let tokens = desired_tokens(tx).await?;
    Ok((tokens, BTreeMap::new()))
}

pub async fn save_market(
    tx: &mut Tx<'_>,
    user_id: Uuid,
    condition_id: &str,
    question: Option<&str>,
    category: Option<&str>,
    yes_token_id: Option<&str>,
    no_token_id: Option<&str>,
    capture_enabled: bool,
    kinds: &[String],
    retention_days: Option<i32>,
    auto_delete: bool,
) -> Result<(), String> {
    if !condition_id.starts_with("0x") {
        return Err("condition id is required".into());
    }
    let kinds = normalize_kinds(kinds)?;
    let retention_days = normalize_retention(retention_days)?;
    let kind_json = json!(kinds.iter().collect::<Vec<_>>());
    sqlx::query(
        "INSERT INTO market_data_preferences (user_id, condition_id, question, category, yes_token_id, no_token_id, capture_enabled, kinds, retention_days, auto_delete)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
         ON CONFLICT (user_id, condition_id) DO UPDATE SET question = EXCLUDED.question, category = EXCLUDED.category, yes_token_id = EXCLUDED.yes_token_id,
           no_token_id = EXCLUDED.no_token_id, capture_enabled = EXCLUDED.capture_enabled, kinds = EXCLUDED.kinds, retention_days = EXCLUDED.retention_days,
           auto_delete = EXCLUDED.auto_delete, updated_at = now()",
    )
    .bind(user_id)
    .bind(condition_id)
    .bind(question)
    .bind(category)
    .bind(yes_token_id)
    .bind(no_token_id)
    .bind(capture_enabled)
    .bind(kind_json)
    .bind(retention_days)
    .bind(auto_delete)
    .execute(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn remove_markets(
    tx: &mut Tx<'_>,
    user_id: Uuid,
    conditions: &[String],
) -> Result<u64, String> {
    let result = sqlx::query(
        "DELETE FROM market_data_preferences WHERE user_id = $1 AND condition_id = ANY($2)",
    )
    .bind(user_id)
    .bind(conditions)
    .execute(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(result.rows_affected())
}

pub async fn set_capture(
    tx: &mut Tx<'_>,
    user_id: Uuid,
    conditions: &[String],
    enabled: bool,
) -> Result<u64, String> {
    let result = sqlx::query("UPDATE market_data_preferences SET capture_enabled = $3, updated_at = now() WHERE user_id = $1 AND condition_id = ANY($2)")
        .bind(user_id)
        .bind(conditions)
        .bind(enabled)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    Ok(result.rows_affected())
}

pub async fn list_markets(
    tx: &mut Tx<'_>,
    user_id: Uuid,
    query: &str,
    category: &str,
    capture: &str,
    limit: i64,
    offset: i64,
) -> Result<Value, String> {
    let rows: Vec<PrefRow> = sqlx::query_as(
        "SELECT condition_id, question, category, yes_token_id, no_token_id, capture_enabled, kinds, retention_days, auto_delete
         FROM market_data_preferences
         WHERE user_id = $1
           AND ($2 = '' OR question ILIKE '%' || $2 || '%' OR condition_id ILIKE '%' || $2 || '%')
           AND ($3 = '' OR category = $3)
           AND ($4 = '' OR ($4 = 'on' AND capture_enabled) OR ($4 = 'off' AND NOT capture_enabled))
         ORDER BY question NULLS LAST, condition_id
         LIMIT $5 OFFSET $6",
    )
    .bind(user_id)
    .bind(query)
    .bind(category)
    .bind(capture)
    .bind(limit.clamp(1, 100))
    .bind(offset.max(0))
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM market_data_preferences WHERE user_id = $1
           AND ($2 = '' OR question ILIKE '%' || $2 || '%' OR condition_id ILIKE '%' || $2 || '%')
           AND ($3 = '' OR category = $3)
           AND ($4 = '' OR ($4 = 'on' AND capture_enabled) OR ($4 = 'off' AND NOT capture_enabled))",
    )
    .bind(user_id)
    .bind(query)
    .bind(category)
    .bind(capture)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let stats = stats_for(tx, user_id).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| market_json(&row, stats.get(&row.condition_id)))
        .collect();
    Ok(
        json!({ "items": items, "total": total, "kinds": kind_catalog(), "retention_choices": [7, 30, 60, 90, 180] }),
    )
}

pub async fn market_detail(
    tx: &mut Tx<'_>,
    user_id: Uuid,
    condition_id: &str,
) -> Result<Value, String> {
    let row: Option<PrefRow> = sqlx::query_as(
        "SELECT condition_id, question, category, yes_token_id, no_token_id, capture_enabled, kinds, retention_days, auto_delete
         FROM market_data_preferences WHERE user_id = $1 AND condition_id = $2",
    )
    .bind(user_id)
    .bind(condition_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let Some(row) = row else {
        return Err("market not found".into());
    };
    let stats = stats_for(tx, user_id).await?;
    let segments: Vec<(
        Uuid,
        Option<i64>,
        Option<i64>,
        i64,
        i64,
        String,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT s.id, s.data_start_ms, s.data_end_ms, s.row_count, s.byte_size, s.status, st.state
         FROM clob_capture_segments s
         LEFT JOIN market_data_segment_state st ON st.segment_id = s.id
         WHERE s.condition_id = $1
         ORDER BY s.data_start_ms NULLS LAST
         LIMIT 200",
    )
    .bind(condition_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let plan = cleanup_plan(tx, user_id, condition_id).await?;
    let quote = book_quote(None, None, None, None);
    let trades = trade_stats(&[]);
    Ok(json!({
        "market": market_json(&row, stats.get(condition_id)),
        "segments": segments.into_iter().map(|(id, start, end, rows, bytes, status, state)| json!({
            "id": id, "start_ms": start, "end_ms": end, "events": rows, "bytes": bytes, "status": status, "lifecycle": state.unwrap_or_else(|| "active".into())
        })).collect::<Vec<_>>(),
        "cleanup": plan,
        "metrics": {
            "mid": quote.mid, "spread": quote.spread, "spread_ratio": quote.spread_ratio, "imbalance": quote.imbalance,
            "volume": trades.volume, "volatility": crate::clob_capture::market_data::realized_volatility(&[]),
            "note": "Price, spread, volume, and volatility stay insufficient until a segment rollup exists. Opening this page does not scan Parquet."
        },
        "rollups": rollups_for(tx, condition_id).await?
    }))
}

pub async fn storage_view(tx: &mut Tx<'_>, user_id: Uuid) -> Result<Value, String> {
    let prefs = settings(tx).await?;
    let live = health(tx).await?;
    let mine: (i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(s.byte_size), 0), COUNT(s.id), COALESCE(SUM(s.row_count), 0)
         FROM clob_capture_segments s
         JOIN market_data_preferences p ON p.condition_id = s.condition_id AND p.user_id = $1
         WHERE NOT EXISTS (SELECT 1 FROM market_data_segment_state st WHERE st.segment_id = s.id AND st.state = 'deleted')",
    )
    .bind(user_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let by_day: Vec<(i64,)> = sqlx::query_as(
        "SELECT COALESCE(SUM(s.byte_size), 0) FROM clob_capture_segments s
         JOIN market_data_preferences p ON p.condition_id = s.condition_id AND p.user_id = $1
         WHERE s.status <> 'capturing'
           AND NOT EXISTS (SELECT 1 FROM market_data_segment_state st WHERE st.segment_id = s.id AND st.state = 'deleted')
         GROUP BY s.capture_date ORDER BY s.capture_date DESC LIMIT 14",
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let days: Vec<u64> = by_day
        .into_iter()
        .map(|(bytes,)| bytes.max(0) as u64)
        .collect();
    let forecast = daily_forecast(&days, None);
    let freed: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(st.freed_bytes), 0) FROM market_data_segment_state st
         JOIN clob_capture_segments s ON s.id = st.segment_id
         JOIN market_data_preferences p ON p.condition_id = s.condition_id AND p.user_id = $1
         WHERE st.state = 'deleted'",
    )
    .bind(user_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(json!({
        "warn_bytes": prefs.warn_bytes,
        "limit_bytes": prefs.limit_bytes,
        "free_floor_bytes": prefs.free_floor_bytes,
        "capture_enabled": prefs.enabled,
        "parquet_bytes": live.parquet_bytes,
        "connection_status": live.connection_status,
        "user_bytes": mine.0,
        "user_segments": mine.1,
        "user_events": mine.2,
        "freed_bytes": freed,
        "disk_warning": live.disk_warning,
        "forecast": forecast,
        "limits_note": "The 5 GiB warning, 20 GiB stop, and 1 GiB free-space floor stay in force. This page cannot lower them."
    }))
}

pub async fn quality_view(tx: &mut Tx<'_>, user_id: Uuid) -> Result<Value, String> {
    let stats = stats_for(tx, user_id).await?;
    let items: Vec<Value> = stats
        .values()
        .map(|row| {
            let covered = coverage(row.rows.max(0) as u64, row.gaps.max(0) as u64);
            json!({
                "condition_id": row.condition_id,
                "gaps": row.gaps,
                "segments": row.segments,
                "capturing": row.capturing,
                "coverage": covered,
                "checksums_present": true,
            })
        })
        .collect();
    Ok(
        json!({ "items": items, "reconnects": "Reconnect counts stay on the capture health row and are not invented per market." }),
    )
}

pub async fn cleanup_plan(
    tx: &mut Tx<'_>,
    user_id: Uuid,
    condition_id: &str,
) -> Result<Value, String> {
    let owned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM market_data_preferences WHERE user_id = $1 AND condition_id = $2",
    )
    .bind(user_id)
    .bind(condition_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    if owned == 0 {
        return Err("market not found".into());
    }
    let policies: Vec<(Option<i32>, bool)> =
        sqlx::query_as("SELECT retention_days, auto_delete FROM market_data_peer_policies($1)")
            .bind(condition_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(|err| err.to_string())?;
    let segments: Vec<(Uuid, Option<i64>, Option<i64>, String, i64, Option<String>)> =
        sqlx::query_as(
            "SELECT s.id, s.data_start_ms, s.data_end_ms, s.status, s.byte_size, st.state
         FROM clob_capture_segments s
         LEFT JOIN market_data_segment_state st ON st.segment_id = s.id
         WHERE s.condition_id = $1",
        )
        .bind(condition_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    let now_ms = Utc::now().timestamp_millis();
    let mut delete_bytes = 0_u64;
    let mut repack = 0_u64;
    let mut items = Vec::new();
    for (id, start, end, status, bytes, state) in segments {
        let already = state.as_deref() == Some("deleted");
        let span = SegmentSpan {
            id: id.to_string(),
            start_ms: start,
            end_ms: end,
            status,
            bytes: bytes.max(0) as u64,
        };
        let fates: Vec<SegmentFate> = policies
            .iter()
            .map(|(days, auto)| {
                fate_for_policy(
                    &span,
                    RetentionPolicy {
                        days: *days,
                        auto_delete: *auto,
                    },
                    now_ms,
                )
            })
            .collect();
        let fate = shared_fate(&fates);
        let releasable = if already {
            0
        } else {
            crate::clob_capture::market_data::deletion_bytes(fate, span.bytes, false)
        };
        if fate == SegmentFate::Delete && !already {
            delete_bytes = delete_bytes.saturating_add(releasable);
        }
        if fate == SegmentFate::Repack {
            repack += 1;
        }
        items.push(json!({
            "id": id,
            "fate": match fate { SegmentFate::Keep => "keep", SegmentFate::Delete => "delete", SegmentFate::Repack => "repack" },
            "bytes": releasable,
            "already_deleted": already,
        }));
    }
    Ok(json!({
        "condition_id": condition_id,
        "dry_run": true,
        "delete_bytes": delete_bytes,
        "repack_segments": repack,
        "items": items,
        "note": "Overlapping segments are repacked later and are not deleted. A segment another user still retains is kept. Physical deletion is not performed by this request."
    }))
}

pub async fn record_cleanup(
    tx: &mut Tx<'_>,
    user_id: Uuid,
    condition_id: &str,
    dry_run: bool,
) -> Result<Value, String> {
    let mut plan = cleanup_plan(tx, user_id, condition_id).await?;
    let bytes = plan
        .get("delete_bytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as i64;
    let status = if dry_run { "planned" } else { "blocked" };
    sqlx::query(
        "INSERT INTO market_data_cleanup_runs (user_id, dry_run, status, planned_bytes, freed_bytes, detail) VALUES ($1, $2, $3, $4, 0, $5)",
    )
    .bind(user_id)
    .bind(dry_run)
    .bind(status)
    .bind(bytes)
    .bind(&plan)
    .execute(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    if !dry_run {
        plan["note"] = json!("Physical files stay in place. The retention worker is not running, and this request cannot mark a shared segment deleted.");
    }
    plan["status"] = json!(status);
    Ok(plan)
}

pub async fn cleanup_history(tx: &mut Tx<'_>, user_id: Uuid) -> Result<Vec<Value>, String> {
    let rows: Vec<(Uuid, bool, String, i64, i64, DateTime<Utc>, String)> = sqlx::query_as(
        "SELECT id, dry_run, status, planned_bytes, freed_bytes, created_at, COALESCE(detail->>'actor', 'user')
         FROM market_data_cleanup_runs WHERE user_id = $1 ORDER BY created_at DESC LIMIT 50",
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(rows.into_iter().map(|(id, dry, status, planned, freed, at, actor)| json!({
        "id": id, "dry_run": dry, "status": status, "planned_bytes": planned, "freed_bytes": freed, "created_at": at, "actor": actor
    })).collect())
}

async fn rollups_for(tx: &mut Tx<'_>, condition_id: &str) -> Result<Vec<Value>, String> {
    let rows: Vec<(String, String, String, Option<String>, i64, i64)> = sqlx::query_as(
        "SELECT r.token_id, r.metric, r.quality, r.value::text, r.bucket_ms, r.bucket_start_ms
         FROM market_data_rollups r
         JOIN clob_capture_segments s ON s.id = r.segment_id
         LEFT JOIN market_data_segment_state st ON st.segment_id = s.id
         WHERE s.condition_id = $1
           AND COALESCE(st.state, 'active') = 'active'
         ORDER BY r.bucket_start_ms, r.bucket_ms, r.token_id, r.metric
         LIMIT 500",
    )
    .bind(condition_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(rows.into_iter().map(|(token, metric, quality, value, bucket, bucket_start)| json!({
        "token_id": token, "metric": metric, "quality": quality, "value": value, "bucket_ms": bucket, "bucket_start_ms": bucket_start
    })).collect())
}

pub async fn save_rollups(
    tx: &mut Tx<'_>,
    segment_id: Uuid,
    checksum: &str,
    points: &[(String, i64, i64, String, String, Option<String>)],
) -> Result<u64, String> {
    let (existing, same): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*)::bigint, COUNT(*) FILTER (WHERE source_checksum = $2)::bigint FROM market_data_rollups WHERE segment_id = $1",
    )
    .bind(segment_id)
    .bind(checksum)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    if existing == same && existing == points.len() as i64 {
        return Ok(0);
    }
    sqlx::query("DELETE FROM market_data_rollups WHERE segment_id = $1")
        .bind(segment_id)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    for (token, bucket_ms, bucket_start, metric, quality, value) in points {
        sqlx::query(
            "INSERT INTO market_data_rollups (segment_id, token_id, bucket_ms, bucket_start_ms, metric, quality, value, source_checksum)
             VALUES ($1,$2,$3,$4,$5,$6,$7::numeric,$8)",
        )
        .bind(segment_id)
        .bind(token)
        .bind(bucket_ms)
        .bind(bucket_start)
        .bind(metric)
        .bind(quality)
        .bind(value)
        .bind(checksum)
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    }
    Ok(points.len() as u64)
}

fn market_json(row: &PrefRow, stats: Option<&StatRow>) -> Value {
    let stat = stats;
    json!({
        "condition_id": row.condition_id,
        "question": row.question,
        "category": row.category,
        "yes_token_id": row.yes_token_id,
        "no_token_id": row.no_token_id,
        "capture_enabled": row.capture_enabled,
        "kinds": row.kinds,
        "retention_days": row.retention_days,
        "auto_delete": row.auto_delete,
        "events": stat.map(|s| s.rows).unwrap_or(0),
        "bytes": stat.map(|s| s.bytes).unwrap_or(0),
        "snapshots": stat.map(|s| s.snapshots).unwrap_or(0),
        "deltas": stat.map(|s| s.deltas).unwrap_or(0),
        "trades": stat.map(|s| s.trades).unwrap_or(0),
        "gaps": stat.map(|s| s.gaps).unwrap_or(0),
        "segments": stat.map(|s| s.segments).unwrap_or(0),
        "first_ms": stat.and_then(|s| s.first_ms),
        "last_ms": stat.and_then(|s| s.last_ms),
        "capturing": stat.map(|s| s.capturing).unwrap_or(0) > 0,
        "supported_kinds": SUPPORTED_KINDS,
    })
}

async fn stats_for(tx: &mut Tx<'_>, user_id: Uuid) -> Result<BTreeMap<String, StatRow>, String> {
    let rows: Vec<StatRow> = sqlx::query_as(
        "SELECT p.condition_id AS condition_id,
                COALESCE(SUM(s.row_count), 0)::bigint AS rows,
                COALESCE(SUM(s.byte_size), 0)::bigint AS bytes,
                COALESCE(SUM(s.snapshot_count), 0)::bigint AS snapshots,
                COALESCE(SUM(s.delta_count), 0)::bigint AS deltas,
                COALESCE(SUM(s.trade_count), 0)::bigint AS trades,
                COALESCE(SUM(s.gap_count), 0)::bigint AS gaps,
                COUNT(s.id)::bigint AS segments,
                MIN(s.data_start_ms) AS first_ms,
                MAX(s.data_end_ms) AS last_ms,
                COALESCE(SUM(CASE WHEN s.status = 'capturing' THEN 1 ELSE 0 END), 0)::bigint AS capturing
         FROM market_data_preferences p
         LEFT JOIN clob_capture_segments s ON s.condition_id = p.condition_id
           AND NOT EXISTS (SELECT 1 FROM market_data_segment_state st WHERE st.segment_id = s.id AND st.state = 'deleted')
         WHERE p.user_id = $1
         GROUP BY p.condition_id",
    )
    .bind(user_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| (row.condition_id.clone(), row))
        .collect())
}

#[derive(Clone, sqlx::FromRow)]
struct JobSegment {
    id: Uuid,
    condition_id: String,
    status: String,
    data_start_ms: Option<i64>,
    data_end_ms: Option<i64>,
    byte_size: i64,
    path: Option<String>,
    checksum: Option<String>,
    state: Option<String>,
    detail: Value,
}

#[derive(Clone, Debug)]
pub struct WatchlistRetentionExecutePolicy {
    pub watchlist_id: Uuid,
    pub condition_id: String,
    pub retention_enabled: bool,
    pub retention_days: Option<i32>,
    pub max_storage_bytes: Option<i64>,
}

/// Per-watchlist historical retention for admin catalog. Does not touch `market_data_preferences`.
pub async fn run_watchlist_capture_retention(
    pool: &sqlx::PgPool,
    root: &Path,
    policy: &WatchlistRetentionExecutePolicy,
    dry_run: bool,
) -> Result<Value, String> {
    if !policy.retention_enabled {
        return Ok(json!({
            "condition_id": policy.condition_id,
            "skipped": true,
            "reason": "retention_disabled",
        }));
    }
    let now_ms = Utc::now().timestamp_millis();
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let floor = settings(&mut tx).await?.free_floor_bytes.max(0) as u64;
    let segments: Vec<JobSegment> = sqlx::query_as(
        "SELECT s.id, s.condition_id, s.status, s.data_start_ms, s.data_end_ms, s.byte_size, s.path, s.checksum, st.state,
                COALESCE(st.detail, '{}'::jsonb) AS detail
         FROM clob_capture_segments s
         LEFT JOIN market_data_segment_state st ON st.segment_id = s.id
         WHERE s.condition_id = $1",
    )
    .bind(&policy.condition_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;

    let plan_input: Vec<(Uuid, String, Option<i64>, Option<i64>, i64)> = segments
        .iter()
        .map(|s| {
            (
                s.id,
                s.status.clone(),
                s.data_start_ms,
                s.data_end_ms,
                s.byte_size,
            )
        })
        .collect();
    let plan_policy = crate::clob_capture::market_data::WatchlistRetentionPolicy {
        retention_enabled: policy.retention_enabled,
        retention_days: policy.retention_days,
        max_storage_bytes: policy.max_storage_bytes,
    };
    let planned_ids = crate::clob_capture::market_data::plan_watchlist_retention(
        &plan_input,
        &plan_policy,
        now_ms,
    );
    let trigger_reason = if policy.retention_days.is_some() && policy.max_storage_bytes.is_some() {
        "age_and_storage"
    } else if policy.max_storage_bytes.is_some() {
        "storage_limit"
    } else {
        "age_limit"
    };
    if dry_run {
        let bytes: i64 = segments
            .iter()
            .filter(|s| planned_ids.contains(&s.id))
            .map(|s| s.byte_size.max(0))
            .sum();
        return Ok(json!({
            "condition_id": policy.condition_id,
            "watchlist_id": policy.watchlist_id,
            "dry_run": true,
            "trigger_reason": trigger_reason,
            "segments_deleted": planned_ids.len(),
            "bytes_freed": bytes,
            "planned_ids": planned_ids,
        }));
    }
    let free = crate::clob_capture::parquet::free_bytes(root);
    let mut freed = 0_i64;
    let mut deleted = 0_i64;
    for segment in segments.iter().filter(|s| planned_ids.contains(&s.id)) {
        if segment.status == "capturing" {
            continue;
        }
        let Some(path) = segment
            .path
            .as_deref()
            .and_then(|path| confined(root, Path::new(path)))
        else {
            continue;
        };
        let Some(guard) =
            super::segment_lock::SegmentGuard::try_acquire(pool, vec![segment.id]).await?
        else {
            continue;
        };
        let outcome = apply_delete(pool, segment, &path, SegmentFate::Delete, free, floor).await;
        guard.release().await;
        match outcome {
            Ok(bytes) => {
                freed += bytes;
                deleted += 1;
            }
            Err(err) => {
                return Ok(json!({
                    "condition_id": policy.condition_id,
                    "error": err,
                    "trigger_reason": trigger_reason,
                    "segments_deleted": deleted,
                    "bytes_freed": freed,
                }));
            }
        }
    }
    Ok(json!({
        "condition_id": policy.condition_id,
        "watchlist_id": policy.watchlist_id,
        "dry_run": false,
        "trigger_reason": trigger_reason,
        "segments_deleted": deleted,
        "bytes_freed": freed,
    }))
}

pub async fn run_retention(
    pool: &sqlx::PgPool,
    root: &Path,
    dry_run: bool,
) -> Result<Value, String> {
    let now_ms = Utc::now().timestamp_millis();
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let floor = settings(&mut tx).await?.free_floor_bytes.max(0) as u64;
    let policies: Vec<(String, Option<i32>, bool)> = sqlx::query_as(
        "SELECT condition_id, retention_days, auto_delete FROM market_data_preferences",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    let mut segments: Vec<JobSegment> = sqlx::query_as(
        "SELECT s.id, s.condition_id, s.status, s.data_start_ms, s.data_end_ms, s.byte_size, s.path, s.checksum, st.state,
                COALESCE(st.detail, '{}'::jsonb) AS detail
         FROM clob_capture_segments s
         LEFT JOIN market_data_segment_state st ON st.segment_id = s.id",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;

    let mut by_condition: BTreeMap<String, Vec<RetentionPolicy>> = BTreeMap::new();
    for (condition, days, auto_delete) in policies {
        by_condition
            .entry(condition)
            .or_default()
            .push(RetentionPolicy { days, auto_delete });
    }
    segments.sort_by_key(|segment| segment.id);
    let free = crate::clob_capture::parquet::free_bytes(root);
    let mut planned = 0_i64;
    let mut freed = 0_i64;
    let mut items = Vec::new();
    for segment in segments {
        let pols = by_condition
            .get(&segment.condition_id)
            .cloned()
            .unwrap_or_default();
        let span = SegmentSpan {
            id: segment.id.to_string(),
            start_ms: segment.data_start_ms,
            end_ms: segment.data_end_ms,
            status: segment.status.clone(),
            bytes: segment.byte_size.max(0) as u64,
        };
        let fates: Vec<SegmentFate> = pols
            .iter()
            .copied()
            .map(|policy| fate_for_policy(&span, policy, now_ms))
            .collect();
        let fate = shared_fate(&fates);
        let in_progress = matches!(segment.state.as_deref(), Some("deleting") | Some("repack"));
        if !in_progress && fate == SegmentFate::Keep {
            continue;
        }
        if segment.status == "capturing" {
            items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": "skip", "reason": "segment is still capturing"}));
            continue;
        }
        if segment.path.is_none() && segment.state.as_deref() == Some("deleting") {
            let bytes = segment
                .detail
                .get("planned_bytes")
                .and_then(|value| value.as_i64())
                .unwrap_or(0);
            if !dry_run {
                if let Err(err) = finalize_deleted(pool, &segment, bytes, false).await {
                    items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": "error", "reason": err}));
                    continue;
                }
            }
            items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": "delete", "bytes": bytes, "applied": !dry_run}));
            continue;
        }
        let Some(path) = segment
            .path
            .as_deref()
            .and_then(|path| confined(root, Path::new(path)))
        else {
            items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": "skip", "reason": "path is outside the capture directory"}));
            continue;
        };
        let cutoff = shared_cutoff(&pols, now_ms);
        let action_name = if segment.state.as_deref() == Some("deleting") {
            "delete"
        } else if segment.state.as_deref() == Some("repack") || fate == SegmentFate::Repack {
            "repack"
        } else {
            "delete"
        };
        if action_name == "delete" && segment.state.as_deref() != Some("deleted") {
            planned += span.bytes as i64;
        }
        if dry_run {
            items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": action_name, "bytes": span.bytes, "applied": false}));
            continue;
        }
        if segment.state.as_deref() == Some("deleted")
            && !path.exists()
            && !path.with_extension("deleting").exists()
        {
            items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": "delete", "bytes": 0, "applied": false, "reason": "already deleted"}));
            continue;
        }
        if action_name == "repack" && segment.state.as_deref() != Some("repack") && free < floor {
            items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": "skip", "reason": "free space is below the floor"}));
            continue;
        }
        let Some(guard) =
            super::segment_lock::SegmentGuard::try_acquire(pool, vec![segment.id]).await?
        else {
            items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": "busy", "reason": "segment lock is held"}));
            continue;
        };
        let outcome = if action_name == "repack" {
            apply_repack(
                pool,
                &segment,
                &path,
                cutoff.unwrap_or(i64::MIN),
                free,
                floor,
            )
            .await
        } else {
            apply_delete(pool, &segment, &path, fate, free, floor).await
        };
        guard.release().await;
        match outcome {
            Ok(released) => {
                freed += released;
                items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": action_name, "bytes": released, "applied": true}));
            }
            Err(err) => items.push(json!({"id": segment.id, "condition_id": segment.condition_id, "action": "error", "reason": err})),
        }
    }
    let status = if dry_run { "planned" } else { "completed" };
    let detail =
        json!({"actor": "system", "items": items, "free_bytes": free, "free_floor_bytes": floor});
    record_retention_history(pool, dry_run, status, planned, freed, &detail).await?;
    Ok(
        json!({"dry_run": dry_run, "status": status, "planned_bytes": planned, "freed_bytes": freed, "items": detail["items"]}),
    )
}

pub async fn run_rollup(pool: &sqlx::PgPool, root: &Path, dry_run: bool) -> Result<Value, String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let segments: Vec<JobSegment> = sqlx::query_as(
        "SELECT s.id, s.condition_id, s.status, s.data_start_ms, s.data_end_ms, s.byte_size, s.path, s.checksum, st.state,
                COALESCE(st.detail, '{}'::jsonb) AS detail
         FROM clob_capture_segments s
         LEFT JOIN market_data_segment_state st ON st.segment_id = s.id
         WHERE s.status <> 'capturing'",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    let mut considered = 0_i64;
    let mut written = 0_i64;
    let mut busy = 0_i64;
    let mut errors = Vec::new();
    let mut by_condition: BTreeMap<String, Vec<JobSegment>> = BTreeMap::new();
    for segment in segments {
        if matches!(
            segment.state.as_deref(),
            Some("deleted") | Some("deleting") | Some("repack")
        ) || segment.checksum.is_none()
        {
            continue;
        }
        if segment
            .path
            .as_deref()
            .and_then(|path| confined(root, Path::new(path)))
            .is_none()
        {
            continue;
        }
        by_condition
            .entry(segment.condition_id.clone())
            .or_default()
            .push(segment);
    }
    for (_condition, mut group) in by_condition {
        group.sort_by_key(|segment| segment.id);
        for cluster in overlap_clusters(&group) {
            if cluster_is_current(pool, &cluster).await? {
                continue;
            }
            considered += cluster.len() as i64;
            if dry_run {
                continue;
            }
            let ids: Vec<Uuid> = cluster.iter().map(|segment| segment.id).collect();
            let Some(guard) = super::segment_lock::SegmentGuard::try_acquire(pool, ids).await?
            else {
                busy += cluster.len() as i64;
                continue;
            };
            let outcome = rewrite_cluster(&cluster).await;
            let saved = match outcome {
                Ok(count) => save_cluster(pool, &count).await,
                Err(err) => Err(err),
            };
            guard.release().await;
            match saved {
                Ok(rows) => written += rows,
                Err(err) => errors.push(err),
            }
        }
    }
    Ok(
        json!({"dry_run": dry_run, "segments": considered, "written": written, "busy": busy, "errors": errors}),
    )
}

async fn save_cluster(
    pool: &sqlx::PgPool,
    count: &[(
        JobSegment,
        Vec<(String, i64, i64, String, String, Option<String>)>,
    )],
) -> Result<i64, String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    let mut added = 0_i64;
    for (segment, points) in count {
        added += save_rollups(
            &mut tx,
            segment.id,
            segment.checksum.as_deref().unwrap_or(""),
            points,
        )
        .await? as i64;
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(added)
}

async fn rewrite_cluster(
    cluster: &[&JobSegment],
) -> Result<
    Vec<(
        JobSegment,
        Vec<(String, i64, i64, String, String, Option<String>)>,
    )>,
    String,
> {
    let mut loaded = Vec::new();
    for segment in cluster {
        let path = segment
            .path
            .as_deref()
            .ok_or_else(|| "segment path is missing".to_string())?;
        let rows = crate::clob_capture::parquet::load_part(Path::new(path))?;
        loaded.push((
            segment.id.to_string(),
            rows.into_iter().map(|row| row.row).collect::<Vec<_>>(),
        ));
    }
    let owners = crate::clob_capture::analytics::hash_owners(&loaded);
    let mut out = Vec::new();
    for (segment, (_id, rows)) in cluster.iter().zip(loaded) {
        let owned =
            crate::clob_capture::analytics::rows_owned_by(&segment.id.to_string(), &rows, &owners);
        let hashless = cluster.len() > 1
            && owned.iter().any(|row| {
                row.event_kind == "last_trade_price"
                    && row
                        .source_hash
                        .as_ref()
                        .map(|hash| hash.is_empty())
                        .unwrap_or(true)
            });
        let points = crate::clob_capture::analytics::rollup(
            &owned,
            segment.checksum.as_deref().unwrap_or(""),
        )
        .into_iter()
        .map(|(point, _checksum)| {
            let quality = if hashless
                && (point.metric == "volume" || point.metric == "trade_count")
                && point.quality == "ok"
            {
                "partial"
            } else {
                point.quality
            };
            (
                point.token_id,
                point.bucket_ms,
                point.bucket_start_ms,
                point.metric.to_string(),
                quality.to_string(),
                point.value.map(|value| value.to_string()),
            )
        })
        .collect();
        out.push(((*segment).clone(), points));
    }
    Ok(out)
}

fn shared_cutoff(policies: &[RetentionPolicy], now_ms: i64) -> Option<i64> {
    if policies.is_empty() {
        return None;
    }
    let mut cutoff = i64::MAX;
    for policy in policies {
        let days = policy.days?;
        if !policy.auto_delete {
            return None;
        }
        cutoff = cutoff.min(now_ms.saturating_sub(i64::from(days).saturating_mul(86_400_000)));
    }
    Some(cutoff)
}

fn confined(root: &Path, path: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let parent = path.parent()?.canonicalize().ok()?;
    if !parent.starts_with(&root) {
        return None;
    }
    Some(parent.join(path.file_name()?))
}

async fn apply_delete(
    pool: &sqlx::PgPool,
    segment: &JobSegment,
    path: &Path,
    fate: SegmentFate,
    free: u64,
    floor: u64,
) -> Result<i64, String> {
    if fate == SegmentFate::Keep && delete_reversible(path) {
        let journal = path.with_extension("journal");
        if journal.exists() {
            std::fs::remove_file(&journal).map_err(|err| err.to_string())?;
            crate::clob_capture::parquet::sync_parent(&journal)?;
        }
        set_state(pool, segment.id, "active", 0, json!({"action": "kept"})).await?;
        return Ok(0);
    }
    if segment.state.as_deref() != Some("deleting") {
        set_state(
            pool,
            segment.id,
            "deleting",
            0,
            json!({"planned_bytes": segment.byte_size.max(0)}),
        )
        .await?;
    }
    let effect = crate::clob_capture::retention::execute(
        path,
        &segment.status,
        crate::clob_capture::retention::FileAction::Delete,
        free,
        floor,
    )?;
    if path.exists() {
        return Err("parquet is still present, so the manifest was not marked deleted".into());
    }
    let bytes = match effect {
        crate::clob_capture::retention::FileEffect::Deleted { bytes, .. } if bytes > 0 => {
            bytes as i64
        }
        crate::clob_capture::retention::FileEffect::Deleted { .. } => segment
            .detail
            .get("planned_bytes")
            .and_then(|value| value.as_i64())
            .unwrap_or(segment.byte_size.max(0)),
        crate::clob_capture::retention::FileEffect::Skipped { reason } => return Err(reason.into()),
        crate::clob_capture::retention::FileEffect::Repacked { .. } => 0,
    };
    finalize_deleted(pool, segment, bytes, fate == SegmentFate::Keep).await?;
    Ok(bytes)
}

fn delete_reversible(path: &Path) -> bool {
    path.exists() && !path.with_extension("deleting").exists()
}

async fn apply_repack(
    pool: &sqlx::PgPool,
    segment: &JobSegment,
    path: &Path,
    cutoff_ms: i64,
    free: u64,
    floor: u64,
) -> Result<i64, String> {
    if segment.state.as_deref() != Some("repack") {
        set_state(
            pool,
            segment.id,
            "repack",
            0,
            json!({"cutoff_ms": cutoff_ms}),
        )
        .await?;
    }
    let before = segment.byte_size.max(0);
    let effect = crate::clob_capture::retention::execute(
        path,
        &segment.status,
        crate::clob_capture::retention::FileAction::Repack { cutoff_ms },
        free,
        floor,
    )?;
    match effect {
        crate::clob_capture::retention::FileEffect::Repacked {
            bytes,
            start_ms,
            end_ms,
            sha256,
            ..
        } => {
            let loaded = crate::clob_capture::parquet::load_part(path)?;
            let rows = loaded.len() as i64;
            let snapshots = loaded
                .iter()
                .filter(|row| row.row.event_kind == "book")
                .count() as i64;
            let deltas = loaded
                .iter()
                .filter(|row| row.row.event_kind == "price_change")
                .count() as i64;
            let trades = loaded
                .iter()
                .filter(|row| row.row.event_kind == "last_trade_price")
                .count() as i64;
            let gaps = loaded
                .iter()
                .filter(|row| row.row.event_kind == "gap")
                .count() as i64;
            let mut tx = crate::db::begin_as(pool, None, "worker")
                .await
                .map_err(|err| err.to_string())?;
            sqlx::query(
                "UPDATE clob_capture_segments
                 SET data_start_ms = $2, data_end_ms = $3, row_count = $4, snapshot_count = $5, delta_count = $6,
                     trade_count = $7, gap_count = $8, byte_size = $9, checksum = $10, updated_at = now()
                 WHERE id = $1 AND status <> 'capturing'",
            )
            .bind(segment.id)
            .bind(start_ms)
            .bind(end_ms)
            .bind(rows)
            .bind(snapshots)
            .bind(deltas)
            .bind(trades)
            .bind(gaps)
            .bind(bytes as i64)
            .bind(sha256)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
            tx.commit().await.map_err(|err| err.to_string())?;
            set_state(
                pool,
                segment.id,
                "active",
                before.saturating_sub(bytes as i64),
                json!({"action": "repack"}),
            )
            .await?;
            Ok(before.saturating_sub(bytes as i64))
        }
        crate::clob_capture::retention::FileEffect::Deleted { bytes, .. } => {
            if path.exists() {
                return Err(
                    "parquet is still present, so the manifest was not marked deleted".into(),
                );
            }
            let freed = if bytes > 0 { bytes as i64 } else { before };
            finalize_deleted(pool, segment, freed, false).await?;
            Ok(freed)
        }
        crate::clob_capture::retention::FileEffect::Skipped { .. } => {
            set_state(
                pool,
                segment.id,
                "active",
                0,
                json!({"action": "repack-skipped"}),
            )
            .await?;
            Ok(0)
        }
    }
}

async fn set_state(
    pool: &sqlx::PgPool,
    id: Uuid,
    state: &str,
    freed: i64,
    detail: Value,
) -> Result<(), String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(
        "INSERT INTO market_data_segment_state (segment_id, state, freed_bytes, detail)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (segment_id) DO UPDATE
         SET state = EXCLUDED.state,
             freed_bytes = CASE WHEN market_data_segment_state.state = 'deleted' THEN market_data_segment_state.freed_bytes ELSE EXCLUDED.freed_bytes END,
             detail = EXCLUDED.detail,
             updated_at = now()",
    )
    .bind(id)
    .bind(state)
    .bind(freed)
    .bind(detail)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

async fn finalize_deleted(
    pool: &sqlx::PgPool,
    segment: &JobSegment,
    freed: i64,
    policy_kept: bool,
) -> Result<(), String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(
        "UPDATE clob_capture_segments
         SET byte_size = 0, path = NULL, row_count = 0, snapshot_count = 0, delta_count = 0, trade_count = 0, gap_count = 0, checksum = NULL, updated_at = now()
         WHERE id = $1 AND status <> 'capturing'",
    )
    .bind(segment.id)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    sqlx::query("DELETE FROM market_data_rollups WHERE segment_id = $1")
        .bind(segment.id)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(
        "DELETE FROM market_data_rollups
         WHERE segment_id IN (
           SELECT s.id
           FROM clob_capture_segments s
           LEFT JOIN market_data_segment_state st ON st.segment_id = s.id
           WHERE s.condition_id = $2
             AND s.id <> $1
             AND COALESCE(st.state, 'active') <> 'deleted'
             AND (
               s.data_start_ms IS NULL OR s.data_end_ms IS NULL
               OR $3::bigint IS NULL OR $4::bigint IS NULL
               OR (s.data_start_ms <= $4 AND $3 <= s.data_end_ms)
             )
         )",
    )
    .bind(segment.id)
    .bind(&segment.condition_id)
    .bind(segment.data_start_ms)
    .bind(segment.data_end_ms)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    sqlx::query(
        "INSERT INTO market_data_segment_state (segment_id, state, freed_bytes, detail)
         VALUES ($1, 'deleted', $2, $3)
         ON CONFLICT (segment_id) DO UPDATE
         SET state = 'deleted',
             freed_bytes = CASE WHEN market_data_segment_state.state = 'deleted' THEN market_data_segment_state.freed_bytes ELSE EXCLUDED.freed_bytes END,
             detail = EXCLUDED.detail,
             updated_at = now()",
    )
    .bind(segment.id)
    .bind(freed)
    .bind(json!({"action": "delete", "irreversible": policy_kept}))
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

async fn record_retention_history(
    pool: &sqlx::PgPool,
    dry_run: bool,
    status: &str,
    planned: i64,
    freed: i64,
    detail: &Value,
) -> Result<(), String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query("INSERT INTO market_data_cleanup_runs (user_id, dry_run, status, planned_bytes, freed_bytes, detail) VALUES (NULL, $1, $2, $3, $4, $5)")
        .bind(dry_run)
        .bind(status)
        .bind(planned)
        .bind(freed)
        .bind(detail)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    let items = detail
        .get("items")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    let conditions: Vec<String> = items
        .iter()
        .filter_map(|item| {
            item.get("condition_id")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
        .collect();
    let owners: Vec<(Uuid, String)> = if conditions.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as("SELECT user_id, condition_id FROM market_data_preferences WHERE condition_id = ANY($1)")
            .bind(&conditions)
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| err.to_string())?
    };
    let mut by_user: BTreeMap<Uuid, Vec<Value>> = BTreeMap::new();
    for (user_id, condition_id) in owners {
        let mine: Vec<Value> = items
            .iter()
            .filter(|item| {
                item.get("condition_id").and_then(|value| value.as_str())
                    == Some(condition_id.as_str())
            })
            .cloned()
            .collect();
        by_user.entry(user_id).or_default().extend(mine);
    }
    for (user_id, mine) in by_user {
        let user_freed: i64 = mine
            .iter()
            .map(|item| {
                item.get("bytes")
                    .and_then(|value| value.as_i64())
                    .unwrap_or(0)
            })
            .sum();
        let user_detail = json!({"actor": "system", "items": mine});
        sqlx::query("INSERT INTO market_data_cleanup_runs (user_id, dry_run, status, planned_bytes, freed_bytes, detail) VALUES ($1, $2, $3, $4, $5, $6)")
            .bind(user_id)
            .bind(dry_run)
            .bind(status)
            .bind(user_freed)
            .bind(user_freed)
            .bind(&user_detail)
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

async fn cluster_is_current(pool: &sqlx::PgPool, cluster: &[&JobSegment]) -> Result<bool, String> {
    let mut tx = crate::db::begin_as(pool, None, "worker")
        .await
        .map_err(|err| err.to_string())?;
    for segment in cluster {
        let checksum = segment.checksum.as_deref().unwrap_or("");
        let (existing, same): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*)::bigint, COUNT(*) FILTER (WHERE source_checksum = $2)::bigint FROM market_data_rollups WHERE segment_id = $1",
        )
        .bind(segment.id)
        .bind(checksum)
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
        let depth: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1 AND metric = 'bid_depth'")
            .bind(segment.id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
        if existing == 0 || existing != same || depth == 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

fn overlap_clusters(segments: &[JobSegment]) -> Vec<Vec<&JobSegment>> {
    let mut parent: Vec<usize> = (0..segments.len()).collect();
    fn find(parent: &mut [usize], mut index: usize) -> usize {
        while parent[index] != index {
            parent[index] = parent[parent[index]];
            index = parent[index];
        }
        index
    }
    for left in 0..segments.len() {
        for right in (left + 1)..segments.len() {
            if ranges_overlap(&segments[left], &segments[right]) {
                let left_root = find(&mut parent, left);
                let right_root = find(&mut parent, right);
                parent[right_root] = left_root;
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<&JobSegment>> = BTreeMap::new();
    for (index, segment) in segments.iter().enumerate() {
        groups
            .entry(find(&mut parent, index))
            .or_default()
            .push(segment);
    }
    groups.into_values().collect()
}

fn ranges_overlap(left: &JobSegment, right: &JobSegment) -> bool {
    match (
        left.data_start_ms,
        left.data_end_ms,
        right.data_start_ms,
        right.data_end_ms,
    ) {
        (Some(left_start), Some(left_end), Some(right_start), Some(right_end)) => {
            left_start <= right_end && right_start <= left_end
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clob_capture::logic::CapturedRow;
    use crate::clob_capture::parquet::{store_part, PartRow};
    use crate::db::{connect, migrate};

    fn part(ts: i64, token: &str, kind: &str) -> PartRow {
        PartRow {
            ordinal: ts,
            received_at_us: ts,
            session_id: "s".into(),
            row: CapturedRow {
                event_kind: kind.into(),
                exchange_ts_ms: Some(ts),
                condition_id: Some("0xabc".into()),
                token_id: Some(token.into()),
                price_raw: Some("0.40".into()),
                size_raw: Some("2".into()),
                side: Some("BUY".into()),
                source_hash: Some("h".into()),
                best_bid_raw: Some("0.40".into()),
                best_ask_raw: Some("0.42".into()),
                bids_json: Some(r#"[{"price":"0.40","size":"5"}]"#.into()),
                asks_json: Some(r#"[{"price":"0.42","size":"5"}]"#.into()),
                tick_size_raw: None,
                detail_raw: None,
                raw_payload: "{}".into(),
            },
        }
    }

    async fn insert_segment(
        pool: &sqlx::PgPool,
        condition: &str,
        status: &str,
        path: &Path,
        start: i64,
        end: i64,
        checksum: &str,
        bytes: u64,
    ) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO clob_capture_segments (condition_id, token_id, capture_date, status, data_start_ms, data_end_ms, row_count, byte_size, checksum, schema_version, path)
             VALUES ($1, 'yes', CURRENT_DATE, $2, $3, $4, 2, $5, $6, 'clob-capture-1', $7) RETURNING id",
        )
        .bind(condition)
        .bind(status)
        .bind(start)
        .bind(end)
        .bind(bytes as i64)
        .bind(checksum)
        .bind(path.display().to_string())
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
    async fn retention_repack_and_rollup_are_idempotent() {
        let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
        let db = url.rsplit('/').next().unwrap().split('?').next().unwrap();
        assert_eq!(db, "pommarket_test");
        assert!(url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"));
        migrate(&url).await.unwrap();
        let pool = connect(&url).await.unwrap();
        let stamp = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("pom-retain-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        let old_c = format!("0x{stamp:x}old");
        let repack_c = format!("0x{stamp:x}repack");
        let live_c = format!("0x{stamp:x}live");
        let shared_c = format!("0x{stamp:x}shared");
        let roll_c = format!("0x{stamp:x}roll");
        let user = sqlx::query_scalar::<_, Uuid>("INSERT INTO users (email, display_name, role, status) VALUES ($1, 'Retention', 'user', 'active') RETURNING id")
            .bind(format!("retain-{stamp}@example.com"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let keeper = sqlx::query_scalar::<_, Uuid>("INSERT INTO users (email, display_name, role, status) VALUES ($1, 'Keeper', 'user', 'active') RETURNING id")
            .bind(format!("keep-{stamp}@example.com"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let kinds = vec!["book".into(), "last_trade_price".into()];
        for condition in [&old_c, &repack_c, &live_c, &shared_c, &roll_c] {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                condition,
                Some("Q"),
                None,
                Some("yes"),
                None,
                false,
                &kinds,
                Some(1),
                true,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        {
            let mut tx = crate::db::begin_as(&pool, Some(keeper), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                keeper,
                &shared_c,
                Some("Q"),
                None,
                Some("yes"),
                None,
                false,
                &kinds,
                None,
                false,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let now = Utc::now().timestamp_millis();
        let (old_sha, old_len) = store_part(
            &root.join("old.parquet"),
            &[
                part(1, "yes", "last_trade_price"),
                part(2, "yes", "last_trade_price"),
            ],
        )
        .unwrap();
        let (repack_sha, repack_len) = store_part(
            &root.join("repack.parquet"),
            &[part(1, "yes", "book"), part(now, "yes", "book")],
        )
        .unwrap();
        let (live_sha, live_len) = store_part(
            &root.join("live.parquet"),
            &[part(1, "yes", "last_trade_price")],
        )
        .unwrap();
        let (shared_sha, shared_len) = store_part(
            &root.join("shared.parquet"),
            &[
                part(1, "yes", "last_trade_price"),
                part(2, "yes", "last_trade_price"),
            ],
        )
        .unwrap();
        let (roll_sha, roll_len) = store_part(
            &root.join("roll.parquet"),
            &[part(now, "yes", "gap"), part(now, "no", "best_bid_ask")],
        )
        .unwrap();
        let old_id = insert_segment(
            &pool,
            &old_c,
            "complete",
            &root.join("old.parquet"),
            1,
            2,
            &old_sha,
            old_len,
        )
        .await;
        let repack_id = insert_segment(
            &pool,
            &repack_c,
            "complete",
            &root.join("repack.parquet"),
            1,
            now,
            &repack_sha,
            repack_len,
        )
        .await;
        let _live_id = insert_segment(
            &pool,
            &live_c,
            "capturing",
            &root.join("live.parquet"),
            1,
            2,
            &live_sha,
            live_len,
        )
        .await;
        let _shared_id = insert_segment(
            &pool,
            &shared_c,
            "complete",
            &root.join("shared.parquet"),
            1,
            2,
            &shared_sha,
            shared_len,
        )
        .await;
        let roll_id = insert_segment(
            &pool,
            &roll_c,
            "complete",
            &root.join("roll.parquet"),
            now,
            now,
            &roll_sha,
            roll_len,
        )
        .await;

        let dry = run_retention(&pool, &root, true).await.unwrap();
        assert_eq!(dry["dry_run"], true);
        assert!(root.join("old.parquet").exists());
        let applied = run_retention(&pool, &root, false).await.unwrap();
        assert_eq!(applied["status"], "completed");
        assert!(!root.join("old.parquet").exists());
        assert!(root.join("live.parquet").exists());
        assert!(root.join("shared.parquet").exists());
        let repack_rows: i64 =
            sqlx::query_scalar("SELECT row_count FROM clob_capture_segments WHERE id = $1")
                .bind(repack_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let repack_start: i64 =
            sqlx::query_scalar("SELECT data_start_ms FROM clob_capture_segments WHERE id = $1")
                .bind(repack_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(repack_rows, 1);
        assert_eq!(repack_start, now);
        let freed_once: i64 = sqlx::query_scalar(
            "SELECT freed_bytes FROM market_data_segment_state WHERE segment_id = $1",
        )
        .bind(old_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(freed_once > 0);

        {
            let mut tx = crate::db::begin_as(&pool, Some(keeper), "user")
                .await
                .unwrap();
            remove_markets(&mut tx, keeper, &[shared_c.clone()])
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        let crash = root.join("crash.parquet");
        let (crash_sha, crash_len) = store_part(
            &crash,
            &[
                part(1, "yes", "last_trade_price"),
                part(2, "yes", "last_trade_price"),
            ],
        )
        .unwrap();
        let crash_c = format!("0x{stamp:x}crash");
        {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                &crash_c,
                Some("Q"),
                None,
                Some("yes"),
                None,
                false,
                &kinds,
                Some(1),
                true,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let crash_id = insert_segment(
            &pool, &crash_c, "complete", &crash, 1, 2, &crash_sha, crash_len,
        )
        .await;
        std::fs::rename(&crash, crash.with_extension("deleting")).unwrap();
        std::fs::write(
            crash.with_extension("journal"),
            format!("deleting {crash_len}"),
        )
        .unwrap();
        sqlx::query("INSERT INTO market_data_segment_state (segment_id, state, freed_bytes) VALUES ($1, 'deleting', 0)")
            .bind(crash_id)
            .execute(&pool)
            .await
            .unwrap();
        run_retention(&pool, &root, false).await.unwrap();
        assert!(!crash.exists());
        assert!(!root.join("shared.parquet").exists());
        assert!(root.join("live.parquet").exists());
        let crash_freed: i64 = sqlx::query_scalar(
            "SELECT freed_bytes FROM market_data_segment_state WHERE segment_id = $1",
        )
        .bind(crash_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(crash_freed, crash_len as i64);
        let gone_c = format!("0x{stamp:x}gone");
        {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                &gone_c,
                Some("Q"),
                None,
                Some("yes"),
                None,
                false,
                &kinds,
                Some(1),
                true,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let gone_id = insert_segment(
            &pool,
            &gone_c,
            "complete",
            &root.join("gone.parquet"),
            1,
            2,
            "gone",
            40,
        )
        .await;
        sqlx::query("INSERT INTO market_data_segment_state (segment_id, state, freed_bytes, detail) VALUES ($1, 'deleting', 0, '{\"planned_bytes\":40}')")
            .bind(gone_id)
            .execute(&pool)
            .await
            .unwrap();
        run_retention(&pool, &root, false).await.unwrap();
        let gone_freed: i64 = sqlx::query_scalar(
            "SELECT freed_bytes FROM market_data_segment_state WHERE segment_id = $1",
        )
        .bind(gone_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(gone_freed, 40);
        run_retention(&pool, &root, false).await.unwrap();
        let crash_again: i64 = sqlx::query_scalar(
            "SELECT freed_bytes FROM market_data_segment_state WHERE segment_id = $1",
        )
        .bind(crash_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let gone_again: i64 = sqlx::query_scalar(
            "SELECT freed_bytes FROM market_data_segment_state WHERE segment_id = $1",
        )
        .bind(gone_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(crash_again, crash_freed);
        assert_eq!(gone_again, 40);

        let preview = run_rollup(&pool, &root, true).await.unwrap();
        assert_eq!(preview["written"], 0);
        let first = run_rollup(&pool, &root, false).await.unwrap();
        assert!(first["written"].as_i64().unwrap() > 0);
        let second = run_rollup(&pool, &root, false).await.unwrap();
        assert_eq!(second["written"], 0);
        let gap: Vec<(Option<String>, String)> = sqlx::query_as("SELECT value::text, quality FROM market_data_rollups WHERE segment_id = $1 AND metric = 'mid' AND token_id = 'yes'")
            .bind(roll_id)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(!gap.is_empty());
        assert!(gap.iter().all(|row| row.0.is_none() && row.1 == "gap"));
        let no_mid: Vec<(Option<String>, String)> = sqlx::query_as("SELECT value::text, quality FROM market_data_rollups WHERE segment_id = $1 AND metric = 'mid' AND token_id = 'no'")
            .bind(roll_id)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(!no_mid.is_empty());
        assert!(no_mid.iter().all(|row| row.0.is_some() && row.1 == "ok"));

        sqlx::query("DELETE FROM clob_capture_segments WHERE condition_id LIKE $1")
            .bind(format!("0x{stamp:x}%"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM market_data_preferences WHERE condition_id LIKE $1")
            .bind(format!("0x{stamp:x}%"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "DELETE FROM market_data_cleanup_runs WHERE user_id IS NULL AND detail::text LIKE $1",
        )
        .bind(format!("%{stamp}%"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM users WHERE id IN ($1, $2)")
            .bind(user)
            .bind(keeper)
            .execute(&pool)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
    async fn integrity_locks_keep_repack_and_dedup() {
        let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
        let db = url.rsplit('/').next().unwrap().split('?').next().unwrap();
        assert_eq!(db, "pommarket_test");
        assert!(url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"));
        migrate(&url).await.unwrap();
        let pool = connect(&url).await.unwrap();
        let stamp = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("pom-integrity-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        let condition = format!("0x{stamp:x}");
        let user = sqlx::query_scalar::<_, Uuid>("INSERT INTO users (email, display_name, role, status) VALUES ($1, 'Integrity', 'user', 'active') RETURNING id")
            .bind(format!("integrity-{stamp}@example.com"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let keeper = sqlx::query_scalar::<_, Uuid>("INSERT INTO users (email, display_name, role, status) VALUES ($1, 'Keeper', 'user', 'active') RETURNING id")
            .bind(format!("integrity-keep-{stamp}@example.com"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let kinds = vec!["last_trade_price".into()];
        {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                &condition,
                Some("Q"),
                None,
                Some("yes"),
                Some("no"),
                false,
                &kinds,
                Some(1),
                true,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let now = Utc::now().timestamp_millis();
        let old = root.join("old.parquet");
        let (old_sha, old_len) = store_part(
            &old,
            &[
                part(1, "yes", "last_trade_price"),
                part(2, "yes", "last_trade_price"),
            ],
        )
        .unwrap();
        let old_id =
            insert_segment(&pool, &condition, "complete", &old, 1, 2, &old_sha, old_len).await;
        run_rollup(&pool, &root, false).await.unwrap();
        let (left, right) = tokio::join!(
            run_retention(&pool, &root, false),
            run_retention(&pool, &root, false)
        );
        assert!(left.is_ok() && right.is_ok());
        assert!(!old.exists());
        let (bytes, path): (i64, Option<String>) =
            sqlx::query_as("SELECT byte_size, path FROM clob_capture_segments WHERE id = $1")
                .bind(old_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let state: String =
            sqlx::query_scalar("SELECT state FROM market_data_segment_state WHERE segment_id = $1")
                .bind(old_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let rollups: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1")
                .bind(old_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let freed: i64 = sqlx::query_scalar(
            "SELECT freed_bytes FROM market_data_segment_state WHERE segment_id = $1",
        )
        .bind(old_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(bytes, 0);
        assert!(path.is_none());
        assert_eq!(state, "deleted");
        assert_eq!(rollups, 0);
        assert_eq!(freed, old_len as i64);
        let system_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM market_data_cleanup_runs WHERE user_id = $1 AND detail->>'actor' = 'system'")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(system_rows > 0);

        let kept = root.join("kept.parquet");
        let (kept_sha, kept_len) =
            store_part(&kept, &[part(1, "yes", "last_trade_price")]).unwrap();
        let kept_id = insert_segment(
            &pool, &condition, "complete", &kept, 1, 2, &kept_sha, kept_len,
        )
        .await;
        sqlx::query("INSERT INTO market_data_segment_state (segment_id, state, freed_bytes) VALUES ($1, 'deleting', 0)")
            .bind(kept_id)
            .execute(&pool)
            .await
            .unwrap();
        {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                &condition,
                Some("Q"),
                None,
                Some("yes"),
                Some("no"),
                false,
                &kinds,
                None,
                false,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        run_retention(&pool, &root, false).await.unwrap();
        assert!(kept.exists());
        let kept_state: String =
            sqlx::query_scalar("SELECT state FROM market_data_segment_state WHERE segment_id = $1")
                .bind(kept_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kept_state, "active");

        let retired = root.join("retired.parquet");
        let (retired_sha, retired_len) =
            store_part(&retired, &[part(1, "yes", "last_trade_price")]).unwrap();
        let retired_id = insert_segment(
            &pool,
            &condition,
            "complete",
            &retired,
            1,
            2,
            &retired_sha,
            retired_len,
        )
        .await;
        std::fs::rename(&retired, retired.with_extension("deleting")).unwrap();
        std::fs::write(
            retired.with_extension("journal"),
            format!("deleting {retired_len}"),
        )
        .unwrap();
        sqlx::query("INSERT INTO market_data_segment_state (segment_id, state, freed_bytes, detail) VALUES ($1, 'deleting', 0, '{\"planned_bytes\":1}')")
            .bind(retired_id)
            .execute(&pool)
            .await
            .unwrap();
        run_retention(&pool, &root, false).await.unwrap();
        assert!(!retired.exists());
        let retired_state: String =
            sqlx::query_scalar("SELECT state FROM market_data_segment_state WHERE segment_id = $1")
                .bind(retired_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(retired_state, "deleted");

        {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                &condition,
                Some("Q"),
                None,
                Some("yes"),
                Some("no"),
                false,
                &kinds,
                Some(1),
                true,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let broken = root.join("broken.parquet");
        store_part(&broken, &[part(1, "yes", "book"), part(now, "yes", "book")]).unwrap();
        std::fs::write(&broken, b"not parquet").unwrap();
        let broken_id =
            insert_segment(&pool, &condition, "complete", &broken, 1, now, "broken", 11).await;
        let sibling = root.join("sibling.parquet");
        let (sibling_sha, sibling_len) =
            store_part(&sibling, &[part(1, "yes", "last_trade_price")]).unwrap();
        let sibling_id = insert_segment(
            &pool,
            &condition,
            "complete",
            &sibling,
            1,
            2,
            &sibling_sha,
            sibling_len,
        )
        .await;
        let report = run_retention(&pool, &root, false).await.unwrap();
        assert!(report["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["action"] == "error"));
        assert!(broken.exists());
        let broken_rows: i64 =
            sqlx::query_scalar("SELECT row_count FROM clob_capture_segments WHERE id = $1")
                .bind(broken_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(broken_rows, 2);
        assert!(!sibling.exists());
        let _ = sibling_id;

        let mut left_row = part(now, "yes", "last_trade_price");
        left_row.row.source_hash = Some("trade-1".into());
        left_row.row.size_raw = Some("2".into());
        let right_row = left_row.clone();
        let overlap = format!("{condition}aa");
        let left_path = root.join("left.parquet");
        let right_path = root.join("right.parquet");
        let (left_sha, left_len) = store_part(&left_path, &[left_row]).unwrap();
        let (right_sha, right_len) = store_part(&right_path, &[right_row]).unwrap();
        let left_id = insert_segment(
            &pool, &overlap, "complete", &left_path, now, now, &left_sha, left_len,
        )
        .await;
        let right_id = insert_segment(
            &pool,
            &overlap,
            "complete",
            &right_path,
            now,
            now,
            &right_sha,
            right_len,
        )
        .await;
        run_rollup(&pool, &root, false).await.unwrap();
        let volume: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(value), 0)::bigint FROM market_data_rollups WHERE metric = 'volume' AND segment_id IN ($1, $2)")
            .bind(left_id)
            .bind(right_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(volume, 10);
        let again = run_rollup(&pool, &root, false).await.unwrap();
        assert_eq!(again["written"], 0);

        let shared = root.join("shared.parquet");
        let (shared_sha, shared_len) =
            store_part(&shared, &[part(1, "yes", "last_trade_price")]).unwrap();
        let shared_id = insert_segment(
            &pool,
            &overlap,
            "complete",
            &shared,
            1,
            2,
            &shared_sha,
            shared_len,
        )
        .await;
        {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                &overlap,
                Some("Q"),
                None,
                Some("yes"),
                Some("no"),
                false,
                &kinds,
                Some(1),
                true,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        {
            let mut tx = crate::db::begin_as(&pool, Some(keeper), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                keeper,
                &overlap,
                Some("Q"),
                None,
                Some("yes"),
                Some("no"),
                false,
                &kinds,
                None,
                false,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        run_retention(&pool, &root, false).await.unwrap();
        assert!(shared.exists());
        run_rollup(&pool, &root, false).await.unwrap();
        sqlx::query("DELETE FROM market_data_preferences WHERE user_id = $1 AND condition_id = $2")
            .bind(keeper)
            .bind(&overlap)
            .execute(&pool)
            .await
            .unwrap();
        run_retention(&pool, &root, false).await.unwrap();
        assert!(!shared.exists());
        let shared_rollups: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1")
                .bind(shared_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(shared_rollups, 0);

        sqlx::query(
            "DELETE FROM clob_capture_segments WHERE condition_id = $1 OR condition_id = $2",
        )
        .bind(&condition)
        .bind(&overlap)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "DELETE FROM market_data_preferences WHERE condition_id = $1 OR condition_id = $2",
        )
        .bind(&condition)
        .bind(&overlap)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM market_data_cleanup_runs WHERE detail::text LIKE $1")
            .bind(format!("%{stamp}%"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM users WHERE id IN ($1, $2)")
            .bind(user)
            .bind(keeper)
            .execute(&pool)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
    async fn repack_recovery_and_parallel_rollup_replace_stale_buckets() {
        let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
        let db = url.rsplit('/').next().unwrap().split('?').next().unwrap();
        assert_eq!(db, "pommarket_test");
        assert!(url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"));
        migrate(&url).await.unwrap();
        let pool = connect(&url).await.unwrap();
        let stamp = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("pom-repack-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        let condition = format!("0x{stamp:x}");
        let user = sqlx::query_scalar::<_, Uuid>("INSERT INTO users (email, display_name, role, status) VALUES ($1, 'Repack', 'user', 'active') RETURNING id")
            .bind(format!("repack-{stamp}@example.com"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let kinds = vec!["book".into(), "last_trade_price".into()];
        {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                &condition,
                Some("Q"),
                None,
                Some("yes"),
                Some("no"),
                false,
                &kinds,
                Some(1),
                true,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let now = Utc::now().timestamp_millis();
        let path = root.join("span.parquet");
        let (sha, len) = store_part(
            &path,
            &[part(1, "yes", "book"), part(now, "yes", "last_trade_price")],
        )
        .unwrap();
        let id = insert_segment(&pool, &condition, "complete", &path, 1, now, &sha, len).await;
        run_rollup(&pool, &root, false).await.unwrap();
        let stale_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1 AND bucket_start_ms < $2")
            .bind(id)
            .bind(now - 86_400_000)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(stale_before > 0);
        let kept = part(now, "yes", "last_trade_price");
        store_part(&path.with_extension("next"), &[kept]).unwrap();
        std::fs::write(path.with_extension("journal"), "repack-written").unwrap();
        sqlx::query("INSERT INTO market_data_segment_state (segment_id, state, freed_bytes) VALUES ($1, 'repack', 0)")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        run_retention(&pool, &root, false).await.unwrap();
        let loaded = crate::clob_capture::parquet::load_part(&path).unwrap();
        assert!(loaded
            .iter()
            .all(|row| row.row.exchange_ts_ms.unwrap_or(0) >= now - 86_400_000));
        assert!(!path.with_extension("next").exists());
        assert!(!path.with_extension("journal").exists());
        let (first, second) = tokio::join!(
            run_rollup(&pool, &root, false),
            run_rollup(&pool, &root, false)
        );
        assert!(first.is_ok() && second.is_ok());
        let stale_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1 AND bucket_start_ms < $2")
            .bind(id)
            .bind(now - 86_400_000)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stale_after, 0);
        let checksum: String =
            sqlx::query_scalar("SELECT checksum FROM clob_capture_segments WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let mismatched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1 AND source_checksum <> $2")
            .bind(id)
            .bind(&checksum)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mismatched, 0);
        let repeat = run_rollup(&pool, &root, false).await.unwrap();
        assert_eq!(repeat["written"], 0);

        let doomed = root.join("doomed.parquet");
        let (doomed_sha, doomed_len) =
            store_part(&doomed, &[part(1, "yes", "last_trade_price")]).unwrap();
        let doomed_id = insert_segment(
            &pool,
            &condition,
            "complete",
            &doomed,
            1,
            2,
            &doomed_sha,
            doomed_len,
        )
        .await;
        let (retain, roll) = tokio::join!(
            run_retention(&pool, &root, false),
            run_rollup(&pool, &root, false)
        );
        assert!(retain.is_ok() && roll.is_ok());
        assert!(!doomed.exists());
        let doomed_rollups: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1")
                .bind(doomed_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(doomed_rollups, 0);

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
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user)
            .execute(&pool)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[ignore = "requires local PostgreSQL pommarket_test on port 5440"]
    async fn dedup_moves_to_the_remaining_segment_after_owner_delete() {
        let url = std::env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL");
        let db = url.rsplit('/').next().unwrap().split('?').next().unwrap();
        assert_eq!(db, "pommarket_test");
        assert!(url.contains("@127.0.0.1:5440/") || url.contains("@localhost:5440/"));
        migrate(&url).await.unwrap();
        let pool = connect(&url).await.unwrap();
        let stamp = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("pom-dedup-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        let user = sqlx::query_scalar::<_, Uuid>("INSERT INTO users (email, display_name, role, status) VALUES ($1, 'Dedup', 'user', 'active') RETURNING id")
            .bind(format!("dedup-{stamp}@example.com"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let kinds = vec!["last_trade_price".into()];
        let owned = format!("0x{stamp:x}");
        let reverse = format!("{owned}bb");
        for condition in [&owned, &reverse] {
            let mut tx = crate::db::begin_as(&pool, Some(user), "user")
                .await
                .unwrap();
            save_market(
                &mut tx,
                user,
                condition,
                Some("Q"),
                None,
                Some("yes"),
                Some("no"),
                false,
                &kinds,
                None,
                false,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let now = Utc::now().timestamp_millis();
        let mut shared = part(now, "yes", "last_trade_price");
        shared.row.source_hash = Some("trade-owned".into());
        shared.row.size_raw = Some("2".into());
        let left_path = root.join("left.parquet");
        let right_path = root.join("right.parquet");
        let (left_sha, left_len) = store_part(&left_path, &[shared.clone()]).unwrap();
        let (right_sha, right_len) = store_part(&right_path, &[shared]).unwrap();
        let left_id = insert_segment(
            &pool, &owned, "complete", &left_path, now, now, &left_sha, left_len,
        )
        .await;
        let right_id = insert_segment(
            &pool,
            &owned,
            "complete",
            &right_path,
            now,
            now,
            &right_sha,
            right_len,
        )
        .await;
        let (owner_id, owner_path, owner_len, survivor_id) =
            if left_id.to_string() < right_id.to_string() {
                (left_id, left_path.clone(), left_len, right_id)
            } else {
                (right_id, right_path.clone(), right_len, left_id)
            };
        let mut solo = part(1, "yes", "last_trade_price");
        solo.row.source_hash = Some("trade-solo".into());
        let solo_path = root.join("solo.parquet");
        let (solo_sha, solo_len) = store_part(&solo_path, &[solo]).unwrap();
        let solo_id = insert_segment(
            &pool, &owned, "complete", &solo_path, 1, 2, &solo_sha, solo_len,
        )
        .await;

        let mut other = part(now, "yes", "last_trade_price");
        other.row.source_hash = Some("trade-reverse".into());
        other.row.size_raw = Some("2".into());
        let low_path = root.join("low.parquet");
        let high_path = root.join("high.parquet");
        let (low_sha, low_len) = store_part(&low_path, &[other.clone()]).unwrap();
        let (high_sha, high_len) = store_part(&high_path, &[other]).unwrap();
        let low_id = insert_segment(
            &pool, &reverse, "complete", &low_path, now, now, &low_sha, low_len,
        )
        .await;
        let high_id = insert_segment(
            &pool, &reverse, "complete", &high_path, now, now, &high_sha, high_len,
        )
        .await;
        let (keeper_id, dropped_id, dropped_path, dropped_len) =
            if low_id.to_string() < high_id.to_string() {
                (low_id, high_id, high_path.clone(), high_len)
            } else {
                (high_id, low_id, low_path.clone(), low_len)
            };

        run_rollup(&pool, &root, false).await.unwrap();
        assert_eq!(volume_of(&pool, owner_id).await, 10);
        assert_eq!(volume_of(&pool, survivor_id).await, 0);
        assert_eq!(volume_of(&pool, keeper_id).await, 10);
        assert_eq!(volume_of(&pool, dropped_id).await, 0);
        let solo_rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1")
                .bind(solo_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(solo_rows > 0);

        retire_segment(&owner_path, owner_id, owner_len, &pool).await;
        run_retention(&pool, &root, false).await.unwrap();
        assert!(!owner_path.exists());
        let survivor_path = if survivor_id == left_id {
            &left_path
        } else {
            &right_path
        };
        assert!(survivor_path.exists());
        let solo_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM market_data_rollups WHERE segment_id = $1")
                .bind(solo_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(solo_after, solo_rows);
        let rebuilt = run_rollup(&pool, &root, false).await.unwrap();
        assert!(rebuilt["written"].as_i64().unwrap() > 0);
        assert_eq!(volume_of(&pool, owner_id).await, 0);
        assert_eq!(volume_of(&pool, survivor_id).await, 10);
        let again = run_rollup(&pool, &root, false).await.unwrap();
        assert_eq!(again["written"], 0);

        retire_segment(&dropped_path, dropped_id, dropped_len, &pool).await;
        run_retention(&pool, &root, false).await.unwrap();
        assert!(!dropped_path.exists());
        let keeper_path = if keeper_id == low_id {
            &low_path
        } else {
            &high_path
        };
        assert!(keeper_path.exists());
        run_rollup(&pool, &root, false).await.unwrap();
        assert_eq!(volume_of(&pool, dropped_id).await, 0);
        assert_eq!(volume_of(&pool, keeper_id).await, 10);
        let steady = run_rollup(&pool, &root, false).await.unwrap();
        assert_eq!(steady["written"], 0);

        sqlx::query(
            "DELETE FROM clob_capture_segments WHERE condition_id = $1 OR condition_id = $2",
        )
        .bind(&owned)
        .bind(&reverse)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "DELETE FROM market_data_preferences WHERE condition_id = $1 OR condition_id = $2",
        )
        .bind(&owned)
        .bind(&reverse)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user)
            .execute(&pool)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    async fn volume_of(pool: &sqlx::PgPool, id: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COALESCE(SUM(value), 0)::bigint FROM market_data_rollups WHERE metric = 'volume' AND segment_id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn retire_segment(path: &Path, id: Uuid, len: u64, pool: &sqlx::PgPool) {
        std::fs::rename(path, path.with_extension("deleting")).unwrap();
        std::fs::write(path.with_extension("journal"), format!("deleting {len}")).unwrap();
        sqlx::query("INSERT INTO market_data_segment_state (segment_id, state, freed_bytes, detail) VALUES ($1, 'deleting', 0, '{\"planned_bytes\":1}')")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }
}
