# Historical watchlist retention (per market)

Admin-configured limits live on `clob_capture_watchlist`:

| Column | Meaning |
|--------|---------|
| `max_storage_bytes` | `NULL` = unlimited; else delete oldest **complete** segments until on-disk total for `condition_id` is at or below the cap (uses `byte_size` on manifests). |
| `retention_days` | `NULL` = no age limit; with `retention_enabled`, segments fully older than the window are deleted (same rules as `fate_for_policy` / repack path in user market-data retention). |
| `retention_enabled` | Worker may run cleanup for this market. Default **`false`** — existing markets unchanged. |

## Execution

- Implemented in `historical_data/retention.rs` + `clob_capture/market_data_store::run_watchlist_capture_retention`.
- Reuses `retention::execute`, `segment_lock`, and `market_data_segment_state` — same as user `market_data_preferences` retention.
- **Never** deletes `capturing` segments.
- Scope is **one `condition_id`** (all token outcomes).

## Worker (off by default)

```bash
# Plan only (dry-run), no files removed
HISTORICAL_WATCHLIST_RETENTION_ENABLED=1

# Apply deletes (requires ENABLED=1)
HISTORICAL_WATCHLIST_RETENTION_APPLY=1

# Default interval: 3600s
HISTORICAL_WATCHLIST_RETENTION_INTERVAL_SECS=3600
```

Audit rows: `clob_capture_retention_runs`.

## Soak / production safety

Do **not** set `APPLY=1` on a running soak until you explicitly approve. Migration `0057_historical_watchlist_retention.sql` only adds columns with safe defaults.

## API

- `PATCH /api/v1/historical-data/markets/{condition}` accepts `max_storage_bytes`, `retention_days`, `retention_enabled`.
- `GET .../markets/{condition}` returns `overview`, `storage`, `events_by_kind`, `retention.history`.