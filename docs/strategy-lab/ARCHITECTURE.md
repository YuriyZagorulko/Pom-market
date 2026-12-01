# Strategy Lab — architecture

Strategy Lab orchestrates **existing** GDSM Historical Replay runs. It does not implement a second trading engine, worker loop, PnL ledger, decision audit, or analytics builder.

## Boundaries

| Reused as-is | Not duplicated |
|--------------|----------------|
| `historical_backtest::run_gdsm_with_records`, `gdsm::step` | Live GDSM (`gdsm_strategies`) |
| `historical_replay` worker (`tick_replay_runs`) | `historical_backtest_runs` worker |
| `gdsm_replay_runs`, decisions, journal | New replay engine |
| `HistoricalReport`, `build_analytics_report` | Approximate comparison metrics |
| Parquet catalog / `load_events` | |

## Core entities

- **`gdsm_strategy_experiments`** — one fair comparison context (dataset window, capital, execution settings, baseline GDSM).
- **`gdsm_strategy_experiment_variants`** — immutable replay `config_snapshot` per variant after lock; optional `replay_run_id` when executed.

Deleting an experiment is **soft** (`deleted_at`). Linked `gdsm_replay_runs` and analytics are **never** cascade-deleted.

## Fair comparison

All variants of an experiment share the **fairness bundle** (experiment level):

- Markets (`condition_id`, tokens, `end_ts`, …)
- `from_ms` / `to_ms`, `sources`
- `capital`, `fee_bps`, `slippage_bps`, `latency_ms`
- `sim_mode`, `quote_mode`
- `batch_steps`, `playback_speed` (Lab uses `max`)

Variants differ only via **allowlisted** `GdsmConfig` overrides (see `GDSM_CONFIG_ALLOWLIST.md` in this folder).

## Fingerprints

| Name | Includes GDSM? | Purpose |
|------|----------------|---------|
| **`dataset_fingerprint`** | **No** | Tape identity: conditions, window, sources, sorted segment SHAs (`strategy-lab-dataset-1`). |
| **`config_hash`** | Yes (full replay JSON) | Immutable variant snapshot after lock. |
| **`report.fingerprint`** | Yes (RunSpec + segments) | Per-run idempotency; identical configs on identical dataset → identical value. |

## Lifecycle

Experiment statuses: `draft` → `queued` → `running` → `completed` | `failed` | `cancelled`.

P2 runs variants **sequentially** via the existing worker (one global replay claim at a time). No parallel replay in P2.

**Lock** (`POST .../lock`): computes `dataset_fingerprint`, freezes `fairness_bundle`, materializes each variant `config_snapshot` + `config_hash`; no further edits to fairness or variant params.

## Replay config and `max_daily_loss_usd`

Historical replay historically forced `max_daily_loss_usd = 0` so multi-day tapes would not halt on calendar “daily” stops.

**Policy (orchestration only):**

- If the user did **not** supply `gdsm_config` in replay JSON → still default `max_daily_loss_usd = 0` (unchanged behaviour).
- If the user **did** supply `gdsm_config` (including Strategy Lab locked snapshots) → **preserve** `max_daily_loss_usd` from that snapshot (including explicit `0` to disable).

Implemented in `historical_replay::apply_replay_gdsm_defaults` (worker + HTTP spec builders).

## Security

Row-level security: `user_id = app_user_id()` for experiments and variants (via experiment ownership).

## API surface (P1+)

Base path: `/api/v1/strategy-lab/...`

See implementation in `backend/src/api/strategy_lab_http.rs`.

## UI

User app routes under `/strategy-lab` (list, create). Comparison, grid search, and reports follow in later phases.

## Determinism requirements

1. Two variants with the **same** locked `config_snapshot` on the **same** `dataset_fingerprint` → same `report.fingerprint` and PnL (integration test in P2+).
2. `dataset_fingerprint` must not depend on `GdsmConfig`.
3. Config snapshots after lock are immutable.
4. Soft-deleting an experiment must not remove access to individual `/historical-replay/{id}` analytics.

## Phase map

| Phase | Deliverable |
|-------|-------------|
| P0 | This doc + allowlist |
| P1 | Migration 0062, CRUD experiments/variants, list/create UI |
| P2 | Sequential batch orchestration (`tick_strategy_lab_experiments`), start/cancel/progress API, `cancel_requested` status (migration 0063) |
| P3 | Comparison metrics API |
| P4 | Charts + experiment report |
| P5 | Grid search |
| P6 | Time slices / robustness |