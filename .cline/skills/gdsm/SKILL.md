---
name: gdsm
description: >-
  Technical specification for GDSM (Geopolitical Dual-Sided + Merge) in POM Market.
  Use before changing backend/gdsm, GDSM API routes, worker paper loop, GDSM UI,
  historical GDSM backtests, or GDSM tests.
---

# GDSM — Geopolitical Dual-Sided + Merge

**Status:** Paper execution only. No live CLOB orders are placed from `backend/src/gdsm/`.

**Capture V2 independence (mandatory).** Capture V2 is an independent universal historical Polymarket archive, not part of GDSM or any trading strategy. GDSM's Universe, selections, configuration, open orders, positions and worker state must never control Capture V2's recorded market list or recording lifecycle; do not add dynamic GDSM → Capture V2 watchlist integration. Capture V2 owns its own market selection and keeps recording regardless of GDSM changes. Historical Replay is strategy-agnostic infrastructure; GDSM is one consumer (currently `gdsm::step` on recorded tapes). Capture V1 is permanently retired — never restore it or add V1 compatibility. Canonical rules: `AGENTS.md` → “Capture V2 — purpose and architectural philosophy”; implementation rules: `.cursor/skills/historical-data-recording/SKILL.md`.

**Code map**

| Area | Path |
|------|------|
| Engine (pure logic) | `backend/src/gdsm/engine.rs` |
| Residual policy / decision engine | `backend/src/gdsm/residual.rs` |
| Hold-First Residual Management | `backend/src/gdsm/hold_first.rs` (tests `hold_first_scenarios.rs`; doc `docs/GDSM-HOLD-FIRST-RESIDUAL-MANAGEMENT.md`) |
| Execution reprice / cancel class | `backend/src/gdsm/execution.rs` |
| Execution readiness | `backend/src/gdsm/readiness.rs` |
| Analytics / marks | `backend/src/gdsm/analytics.rs` |
| Paper runtime | `backend/src/gdsm/runtime.rs` |
| Persistence | `backend/src/gdsm/store.rs`; in-memory step cache and durable/reconstructible field classification `step_cache.rs`; per-market state rows `state_parts.rs`; doc `docs/GDSM-STATE-PERSISTENCE.md` |
| HTTP | `backend/src/api/gdsm_http.rs` |
| Worker loop | `backend/src/bin/worker.rs` (calls `gdsm::tick_running`) |
| Historical replay worker | `backend/src/bin/historical_replay_worker.rs` → `historical_replay/worker.rs` |
| Historical replay | `backend/src/historical_backtest/execute.rs` (`run_gdsm` → `gdsm::step`) |
| User UI | `apps/user/src/app/gdsm/`, `apps/user/src/app/gdsm/[id]/page.tsx` |
| Admin list | `apps/admin/src/app/gdsm/page.tsx` |
| Soak helper | `backend/examples/gdsm_soak.rs` |

---

## 1. Purpose and trading model

GDSM implements a **dual-sided accumulation** strategy on **binary Polymarket markets** (YES and NO outcome tokens):

1. Post **resting buy bids** on YES and/or NO (paper simulated).
2. Accumulate inventory on both legs when public **prints** cross resting bids (fill model).
3. **Pair size** per market is `min(YES shares, NO shares)`.
4. When average pair cost passes economics checks, **merge** paired shares into collateral (simulated `$1` per merged share minus fees), realizing PnL and freeing capital.
5. **Unpaired** inventory (one leg only) is tracked with limits and regimes to reduce risk.

**Polymarket usage**

- Each market in the strategy **universe** stores `condition_id`, `yes_token`, `no_token`, metadata (`ListedMarket` in `store.rs`).
- Worker loads **public order books** (CLOB) and **trade tape** (Data API `/v2/trades`) per tick — no order submission.

**Separation from copy trading**

- `gdsm_strategies` holds virtual cash and engine JSON; migration `0048_gdsm.sql` states copy-trading capital tables are unchanged.
- Creation requires a **`paper`** `trading_account_id` only (`store::create_strategy`).

---

## 2. Lifecycle (implementation path)

| Step | What happens | Code / API / DB |
|------|----------------|-----------------|
| 1. Create | Draft strategy, default config `paper_strategy_defaults()` (= `paper_10k()` + automatic selection, 300 s scan pause, recommended market rotation) unless `config` is supplied, empty universe. Create and patch run `engine::validate_settings` (scan interval 60..=86400 s, clip/horizon order, pair ceiling and edge inside a price, non-negative limits) | `POST /api/v1/gdsm` → `store::create_strategy` → `gdsm_strategies` |
| 2. Configure | Name, `quote_mode`, `sim_mode`, `GdsmConfig` JSON | `PATCH /api/v1/gdsm/{id}` → `patch_strategy` |
| 3. Add markets | User or scan picks markets; metadata screened | `POST /api/v1/gdsm/{id}/markets` → `add_market` + `screen_meta`; stored in `engine_state.universe` |
| 3b. Auto admission | Automatic mode only while `running` | Worker `tick_selection` → scan → `plan_lifecycle` → `add_market_worker` |
| 4. Start | Status `running` | `POST /api/v1/gdsm/{id}/start` → `set_status` (manual requires universe; automatic allows empty + immediate scan) |
| 5. Legacy worker tick | For each running id when event execution is disabled | `tick_running` → `collect_snaps` → `store::apply_snaps`. The step `now` is `CollectedSnaps::collected_at`, read after the book and print reads finish. `collect_snaps` reads prints first (Data API v2, 8 in flight, 15 requests/s, one jittered retry on timeout/429/5xx). Prints are paged through Data API v2: `limit=500`, cursor pagination, up to 5 pages, bounded 900 s lookback, duplicate print ids removed across pages; a full page cap or page failure sets `trade_saturated` and is logged as `trade_pages` / `trade_saturated` / `trade_oldest_age_max_s` in `gdsm paper tick` instead of pretending the sample is complete. Then books **last** in `POST /books` batches of 100 tokens (4 batches in flight), matched by `asset_id`; unrequested rows are dropped, a repeated token keeps the newer venue `timestamp`, and a token missing from its batch is read alone with `GET /book` (8 in flight). Every venue read holds a process-wide permit (16) and an 8 s timeout, so one slow or failed market never blocks the rest; a market without both books is a miss and is not stepped. Each market's reads are kept as a `MarketObservation` (read start/finish ms, venue book `timestamp`, `hash`, uncached `Date`, `cf-cache-status`, source batch/single, validation, trade pages/saturation) and pass-level `CollectStats` |
| 5b. Event execution | PAPER worker with `GDSM_EVENT_EXECUTION=true` | `event_runtime` shares CLOB WS books by physical token, applies scoped market observations with authoritative REST prints, and persists under the same trading locks. Discovery has its own rate and concurrency budget. P0/P1/P2 report separate rolling queue, processing, DB-work, commit and end-to-end metrics. A pressure spike pauses new admission immediately; soft capacity downshifts only after 30 s sustained pressure (10% / at least 5 markets, 45 s cooldown, floor 20 or lower configured ceiling) and recovers after 60 s stable (5 markets). Required markets remain routed. Commit latency and book feed-lag pressure samples expire after 30 s, including when low-volume traffic still commits. Book pressure is the venue-to-process delivery delay of websocket `price_change` events, sampled once per event at ingestion (`book_feed_lag_ms`; more than 1 % of at least 20 updates in 30 s above 2 s; a `book` snapshot is not sampled because its timestamp is the book's last change); the age of the book at decision time (`decision_book_age_ms`) is logged but is not a pressure signal, because a quiet market's book is old without any load (2026-12-17). This tuning is not certification; the default certified limit stays 20. See [GDSM event execution](../../../docs/GDSM-EVENT-EXECUTION.md). |
| 6. Regime | Quiet / Trending / Event / ReduceOnly / Halted | `detect_regime` in `engine.rs` |
| 7. Screen | Per-snapshot liquidity, spread, depth, staleness | `screen_market` |
| 8. Quote | Reprice or place resting bids per `QuoteMode` | `quote` → `manage_resting_leg` → `place_leg` |
| 9. Fills | Match prints to resting orders | `apply_trades` (conservative/optimistic). A print fills a resting bid only if it is on the order's leg, a SELL aggressor (unknown aggressor is ignored in conservative), strictly **after** `placed_ts` (`print.ts <= placed_ts` → `REJECT_FILL_BEFORE_ORDER`: prints carry 1-second times and the placement is decided after the prints were read), and before `cancel_effective_ts`. Below the limit it fills `min(remaining, print left)` with `ConfirmedThrough`. At the limit it consumes `queue_ahead` — computed at placement as all displayed bid size at/above the order limit — and fills only the excess with `EstimatedQueue`. If no displayed queue exists at/above the limit (order improved the best bid or book had no depth), `queue_ahead` is `None` (unknown): conservative mode refuses the touch fill (`REJECT_FILL_QUEUE_UNKNOWN`, `EstimatedUnknownQueue`) and optimistic mode records it as `EstimatedUnknownQueue`, never as confirmed. Each fill records `ts` (venue print time), `observed_ts` (processing time), `cancel_requested_ts` and `cancel_effective_ts`; stats split confirmed/estimated/uncertain/unknown-queue/rejected-conservative, late-arriving events and fills before/after effective cancel. Every `(print, order)` key is decided once and persisted in `fill_keys`, across restarts. Scenario suite: `engine/fill_scenarios.rs`; store end to end: `tests/gdsm_fill_e2e_db.rs` |
| 10. Merge | Auto on each step after fills | `merge_ready` → `merge_market` |
| 11. Persist | Project capital and current state | Migration 0076 splits event-executed strategies under their row lock. Fills and merges live in `gdsm_journal`; completed orders, timing series and durable keys live in `gdsm_engine_history`. `gdsm_read_engine` restores the full compatibility view. Migration 0080 also moves diagnostic history out of the hot row on every save: `hold_first.log` (kind `hold_first_log`, newest 2,000 kept), `residual_log` (kind `residual_log`, newest 1,000 kept) and `cancel_meta` of orders that are no longer live (kind `cancel_meta`, one row per order); `gdsm_read_engine` puts back the newest 500 / 64 rows and all cancel details, and `load_engine_order_page` merges the cancel details of its page. Never write new unbounded history into `engine_state`. Worker admission (`add_market_worker`) on a split strategy loads and saves the hot row only (`lock_parts_for_step(.., true)` / `save_locked_state(.., true)`): it never hydrates or re-archives cold history, so the row lock it shares with the event writer does not grow with the archive. An unsplit strategy keeps the full path and stays unsplit. **Migration 0081 (2026-12-17):** the event writer keeps each strategy's state in memory (`step_cache::StepCache`, trusted only while `gdsm_strategies.state_rev` is unchanged) and opens a transaction only when a step makes a trading decision or changes durable state (`step_cache::durable_change`; a print on a leg with a live order, a failed pretrade reconciliation and a changed account control also force one). Reconstructible market observations (`marks`, `quote_blocks`, `stats`, `equity`, values of `last_book_ts` / `last_yes_mid` / `unpaired_report` / `hold_first.records`, an existing `last_residual`) are saved with the next transaction and at the latest after `GDSM_STATE_FLUSH_SECS` (5 s), on idle and on shutdown; note-only `step` journal rows wait for the next transaction. The hot state is stored as a core in `engine_state` (`parts_version`, `order_ids`, `universe_ids`) plus two rows per market in `gdsm_strategy_state_parts` (`state_parts.rs`): `m:<condition id>` (orders, inventory, listing, timers) and a small `o:<condition id>` for what changes with nearly every book (`marks`, `last_yes_mid`, `last_book_ts`, `quote_blocks`, `unpaired_report`); a save writes only the rows whose content changed, all in the same transaction (observations are never saved later than the rest: a stale `last_yes_mid` after a restart changes the regime). `last_yes_mid` is durable (jump/volatility → regime, volatility screen, first-leg score); book clocks are carried across reloads by `StepCache::book_clocks`; only a hard crash loses clocks seen after the last save (≤ `GDSM_STATE_FLUSH_SECS`). `peak_equity`/`max_drawdown` are reporting only. Every SQL reader goes through `gdsm_state_doc(id, engine_state)` (STABLE: core and market rows come from one snapshot; code that reads under a row lock takes the lock in its own statement first, then reads, never `SELECT gdsm_state_doc(...) FOR UPDATE` as the first locking statement), and a whole-document write onto a split row is refused by trigger `gdsm_strategy_state_guard`. A strategy is split lazily under its row lock on the first save by the new writer. Switches: `GDSM_STEP_CACHE=off`, `GDSM_STATE_PARTS=off`. Rollback needs `docs/deployment/0081_gdsm_state_parts_rollback.sql`. Full description: `docs/GDSM-STATE-PERSISTENCE.md`. |
| 12. Stop | Cancel resting orders | `POST .../stop` → `release_orders` |
| 12b. Delete | Soft-delete (archive) paper strategy | `DELETE /api/v1/gdsm/{id}` → `delete_strategy` (paper only; stops + `release_orders` for this strategy only + clears pending repricing + idles selection scan flags; sets `deleted_at`; **preserves** invested capital, inventory, fills, merges, journal). Active list hides row; `GET /api/v1/gdsm/archived` and `GET /api/v1/gdsm/archived/{id}` serve read-only archived detail. |
| 13. UI | Poll detail | Active user detail polling uses `GET /api/v1/gdsm/{id}?live=true`, which returns hot state, diagnostics, and at most 200 recent journal entries without hydrating cold history. The full endpoint remains compatible for explicit history views. Archived strategies use `?archived=1` on the GDSM detail page and the archived list API. |

**Partial fills:** `OrderStatus::Partial` / `Filled`; inventory updated only on accepted fills.

**Errors / retries:** A failed tick for one strategy logs and continues (`tick_running` loop). Book fetch failures skip that market for the tick (`SnapMiss`), no synthetic fills.

**DB status values:** `draft`, `running`, `stopped`, `halted` (CHECK in `0048_gdsm.sql`). **Note:** `halted` is in schema; current Rust paths primarily set `draft` / `running` / `stopped` — **no automatic write of `halted` found in `backend/src/gdsm/*`.**

**Paper start/stop guards (`store::set_status`):** manual mode rejects empty universe (`No markets selected. Add markets before starting.`). Automatic mode allows empty universe and resets `selection_lifecycle.last_scan_at` so the worker runs a scan on the next selection tick. Start/stop are idempotent. UI busy state uses `Starting…` / `Stopping…`.

**Selection mode** (`GdsmConfig.selection_mode`): `manual` (serde default: stored configs without the field), `assisted` (metadata only today), `automatic` (worker scans on interval + admission; the default for strategies created without `config`). **Scan interval** (`selection_scan_interval_secs`): the pause between the end of one discovery pass and the start of the next (`last_scan_at` is stamped when a pass finishes); serde default 900 s, new strategies 300 s, accepted range 60..=86400 s (`MIN/MAX_SELECTION_SCAN_INTERVAL_SECS`). The floor is the selection loop's own wake period (`GDSM_SELECTION_POLL_SECONDS`, 60 s), not a venue limit; `store::effective_scan_interval_secs` clamps older rows and the selection status reports the effective value (`scan_interval_secs`, plus `configured_scan_interval_secs`). It is not the trading cadence: the paper tick (`WORKER_POLL_SECONDS`, 8 s + collection) re-reads books and prints and re-evaluates every resting order of every universe market regardless. A full pass took a median 713 s (p90 827 s) on 2026-12-12, dominated by serial per-candidate book and tape reads. Status API: `GET /api/v1/gdsm/{id}/selection`. Surface labels include `Running — Discovering markets` when automatic, running, and universe empty.

**Pre-CLOB shortlist** (`selection/rank.rs`, called from `run_strategy_selection_scan`): listings are ranked with Gamma fields already on the scan payload (`liquidity` / `liquidityNum`, `volume24hr` with fallbacks, optional `spread`, `acceptingOrders` / `enableOrderBook`, horizon fit inside the configured window). `condition_id` is only a tie-break. Markets already in the universe do not take a new-admission slot while undiscovered listings still fill `selection_max_candidates` (default 25, hard cap 120). A stored config that omits the field stays at 25. Spare slots re-check admitted markets. `tick_running` still re-evaluates the full universe on every paper tick. About three fifths of the batch is a stable quality head; about two fifths rotates every `CANDIDATE_COVERAGE_WINDOW_SECS` (900s, the default scan interval). The same window repeats the same batch. CLOB volume stays at `max_candidates` markets (two books and one tape each). Default admission is unchanged: Good or Excellent, `dual_confirmed` tape, `pair_ok`, and the existing universe risk checks. `admit_first_leg_on_partial_tape` (default false) may admit a passive first leg when the tape is partial, the score meets Good, and that leg's own book is executable. Absent tape and failed executable liquidity stay out. A first-leg admission is not a completed pair.

**Gamma discovery** (`runtime::scan_gamma_detail`): tag scans page `GET /events?closed=false&limit=50&offset={n}&tag_slug={geopolitics|politics|elections}` until a short page (elections only when `include_elections`). Gamma returns HTTP 406 for `limit=100` on `/events`. Requests ask for gzip (crate-wide reqwest `gzip` feature; bodies are 3–6× smaller), with a 60 s request and 10 s connect timeout. `GammaPageWalker` advances by `page size − 5`, so consecutive windows overlap by 5 rows and a row that shifts left between pages is not skipped; rows already returned are dropped by id/slug. When the listing is ascending by numeric id and a page's ids jump past the previous last id without containing it, the walker re-reads one window earlier once per offset (`gap_refetches`); a jump that persists is a `pagination_gap`. A page is retried up to 4 attempts with exponential backoff (500 ms base, 8 s cap, ≤50 % jitter) on timeouts, connection/body errors, non-JSON bodies and HTTP 408/425/429/5xx; other 4xx and a non-list payload are permanent and not retried. A page that still fails is skipped (rows already collected stay) and the walk stops after 2 failed pages in a row; a full page with no new rows, an unclosed gap, or 100 pages also end the walk. Any of these makes the scan **incomplete**: `GammaScan.health` (`GammaScanHealth`: pages requested/completed/failed/retried, retries, markets distinct/duplicate, overlap rows skipped, gap refetches, pagination gaps, duration, `complete`, `incomplete_reasons`, up to 40 `page_errors`) has `complete=false` and `truncated = !complete`. The worker selection run then finishes `failed` with `gamma discovery incomplete (X of Y pages returned, Z failed): …` (`selection::tick::scan_outcome`; the status CHECK allows only running/completed/failed, so there is no migration) and `stats.gamma` carries the health; it does not count as a consecutive scan failure. A partial walk never removes anything: removals are planned from the universe, and metadata refresh touches only listed markets. Markets admitted from returned pages passed the same screens and stay. When `all_binary` is true, `/markets?closed=false&active=true&limit=100&offset={n}` pages the same way. `screen_meta` still drops closed, neg-risk, non-binary, out-of-horizon, and out-of-category rows. Sports and other unselected categories stay out. The read-only scan API still deep-evaluates only the ranked `selection_max_candidates` batch (default 25, hard cap 120). The worker admission walk does not wait for that batch or for three markets. As each newly listed market is screened, it is checked against the existing book, edge, depth, tape, and capacity rules. A pass adds it and the paper tick attempts the first leg before later pages are fetched. `selection_auto_max_adds_per_scan` and `max_concurrent_markets` still cap how many are added. Three admitted markets set `selection_lifecycle.initial_three_complete` and discovery continues.

---

## 3. Parameters and settings

Defaults are from `gdsm::paper_10k()` in `engine.rs` unless the user passes custom `config` at create time. If bankroll ≠ 10_000 and config is default-only, `store::config_for` rescales `max_deployed_usd` as `bankroll * reserve_ratio` … actually: `max_deployed_usd = bankroll - reserve` where reserve = `bankroll * reserve_ratio`.

### Strategy row (API / DB)

| UI / concept | API / DB field | Type | Default | Notes |
|--------------|----------------|------|---------|-------|
| Name | `name` | string | (required) | |
| Trading account | `trading_account_id` | uuid | — | Must be `paper` |
| Quote mode | `quote_mode` | enum | `hybrid` on create (`CreateGdsm`) | DB default in migration was `simultaneous`; create path uses `default_mode()` → **hybrid** |
| Sim mode | `sim_mode` | enum | `conservative` | Fill strictness |
| Bankroll | `bankroll_usd` | decimal | user input (UI default `"10000"`) | |
| Profile | `profile` | string | `geopolitical-gdsm-paper-10k` | Fixed on insert |
| Status | `status` | string | `draft` | |

### `GdsmConfig` (JSON column `config`)

| Field | Type / units | `paper_10k` default | Enforced where |
|-------|----------------|---------------------|----------------|
| `reserve_ratio` | ratio 0–1 | `0.30` | Capital projection (not re-validated on patch beyond serde) |
| `max_deployed_usd` | USD | `7000` (or derived from bankroll) | `place_leg` |
| `min_clip_usd` / `max_clip_usd` | USD | `15` / `40` | `place_leg`. With `pair_sizing` set: `max_clip_usd` is the dollar cap of one first-leg order and `min_clip_usd` the smallest pair notional worth opening |
| `first_leg_selection` | `cheapest` \| `economics` | `cheapest` (serde default, omitted when default) | `pair_entry::choose_first_leg`. `cheapest`: the leg with the lower best bid. `economics`: YES and NO are scored as independent candidates, `score = (edge − range penalty) × quality`; a first-leg bid already resting on one leg keeps that leg |
| `first_leg_preferred` | `{min, max, penalty_per_10c}` | absent | Soft price range for `economics`. Outside it the pair must be `penalty_per_10c` cheaper than the pair ceiling per 0.10 of distance, else `REJECT_QUOTE_FIRST_LEG_SCORE`. Never a hard ban |
| `first_leg_quote` | `legacy` \| `best_bid` \| `bid_minus_one` \| `bid_minus_two` \| `bid_plus_one` | `legacy` (the `first_leg_passive_ticks` walk) | `pair_entry::first_leg_target`, shared by quote, reprice and ranking. Fixed offsets do not walk: no entry when the completion path fails at that price. `bid_plus_one` only strictly below the ask and never on a shaded touch. Non-default values need `first_leg_passive_entry = true` |
| `pair_sizing` | `{budget_pct, min_budget_usd, max_budget_usd, liquidity_fraction}` | absent (dollar clip) | `pair budget = clamp(bankroll × budget_pct / 100, min, max)`; first-leg shares `= floor(budget / maximum pair cost)`, then the `max_clip_usd` cap, the displayed-liquidity cap (`liquidity_fraction` of the smaller displayed bid size within 2 ticks on the two legs; 0 = off), cash and `max_deployed_usd`. Trending halves the budget for first legs only |
| `second_leg_full_remainder` | bool | `false` | `true`: a completing second-leg order is the whole unpaired remainder (less live second-leg bids, never above what is unpaired at placement), bounded by cash and `max_deployed_usd`, not by `max_clip_usd`. `false` keeps the clip cap |
| `completion_reserve_pct` | percent 0..=100 | `0` | Before a first-leg order: `room − order cost ≥ pct × pair_entry::completion_need`. The order is shrunk to fit; below the smallest order → `REJECT_QUOTE_COMPLETION_RESERVE`. Existing collateral and `max_deployed_usd` checks are unchanged |
| `max_pair_cost` | USD (all-in pair) | `0.98` | `pair_ok`, merge |
| `min_net_edge` | USD | `0.01` | `pair_ok` |
| `fee_bps` | bps | `0` | Fees on fills |
| `capital_cost_bps` | bps | `0` | Friction in `pair_ok` |
| `merge_fee_per_share` | USD | `0` | Merge collateral |
| `max_unpaired_per_market_usd` | USD | `500` (5 % of a $10,000 bankroll, derived) | `place_leg`, skew |
| `max_unpaired_total_usd` | USD | `2100` (21 %, derived) | `place_leg`, `detect_regime` → ReduceOnly |
| `max_event_group_unpaired_usd` | USD | `500` (5 %, derived) | `place_leg` |
| `exposure_limits_pct` | object of four percentages, each in (0, 100] | `paper_10k`: market 5, event 5, owner-wide event 5, total 21; serde default absent (fixed dollars) | `gdsm/exposure_limits.rs`. When set, `step` and the universe-admission check derive `max_unpaired_per_market_usd`, `max_event_group_unpaired_usd`, `shared_event_exposure_usd` and `max_unpaired_total_usd` as `bankroll × pct / 100`, rounded down to the cent, from `EngineState.capital.bankroll` (= `gdsm_strategies.bankroll_usd`, the configured bankroll, never free cash). Stored dollar values are overwritten, never a fallback; create and patch write the derived dollars into the stored config. A bankroll ≤ 0 is refused on create and start; a step with one fails closed (all four caps 0, note `EXPOSURE_LIMITS_INVALID`). Shown in `diagnostics.exposure_limits` and `strategy_metrics.exposure_limits`; the UI makes the three derived fields read-only |
| `horizon_min_days` / `horizon_max_days` | days | `7` / `90` | `screen_meta` (end_ts) |
| `min_liquidity_usd` | USD | `500` | `screen_market` |
| `min_depth_usd` | USD | `50` | `screen_market` (book depth) |
| `max_spread` | price | `0.06` | `screen_market` |
| `max_volatility` | price | `0.08` | `screen_market`, regime |
| `include_elections` | bool | `false` | `screen_meta` tag filter |
| `allowlist` / `blocklist` | condition ids | `[]` | `screen_meta` |
| `second_leg_timeout_secs` | seconds | `172800` (48h) | Legacy close-gate for ask-completion entry, and the timeout for non-`wait_for_second_leg` policies. It does **not** cancel a second-leg bid and does **not** liquidate |
| `residual_policy` | enum | `wait_for_second_leg` (`paper_10k`); **serde default `manual_review`** | Existing stored configs without the field stay ManualReview. New paper strategies wait for an economic second leg after timeout. |
| `unwind_enabled` | bool | `false` | Paper unwind asks only when policy is ControlledUnwind **and** `unwind_max_loss_usd > 0` |
| `unwind_max_loss_usd` | USD | `0` | Max loss budget per unwind; owner must set explicitly — no default loss-taking |
| `unwind_max_fraction` | ratio | `1` | Cap on unpaired shares sold in one unwind clip |
| `min_meaningful_improve_ticks` | ticks | `2` (`paper_10k`); serde default `1` | Execution-efficiency reprice threshold |
| `reprice_hysteresis_ticks` | ticks | `1` (`paper_10k`); serde default `0` | Oscillation guard |
| `book_stale_secs` | seconds | `15` | `screen_market` |
| `cancel_delay_secs` | seconds | `2` | `cancel_all` / `apply_cancels` |
| `late_print_grace_secs` | seconds, 0..=900 | `420` | `apply_cancels` (paper only; replay forces 0) |
| `market_rotation` | object | `enabled=false` (recommended: on, 20 prints / 4 days / 7 d admit, 30 d exclude x2 over 24 h, 72 h tenure, 3x, 2/day, 7 d cooldown; a positionless, fill-less, merge-less market with only resting first-leg buys may be drained after the same 72 h tenure for a qualified replacement) | `selection/tick.rs`, `rotation_cycle.rs`, `rotation_buy_cap` |
| `event_jump` | price | `0.08` | `detect_regime` Event |
| `trend_volatility` | price | `0.04` | Trending regime |
| `categories` | tag strings | geopolitics-related list | `screen_meta` unless `all_binary` |
| `all_binary` | bool | `false` | Scanner / meta screen skips category requirement |
| `max_open_orders` | count; `0` = no cap | `40` | `place_leg` |
| `max_concurrent_markets` | count; `0` = no cap | `20` | `place_leg`, `selection::check_universe_add`, discovery admission — all through `gdsm::slots` (one slot definition, see §4 "Market slots") |
| `technical_max_markets` | optional count, 1–1000 | unset in `paper_10k`, 200 for new PAPER strategies | Per-strategy admission ceiling. Values above 200 in stored configurations are capped at 200; event admission also observes deployment certification. |
| `max_daily_loss_usd` | USD; `0` = off | `500` | `daily_loss_hit` cancels quoting |
| `min_reprice_ticks` | ticks | `1` | `manage_resting_leg` HOLD vs REPLACE |
| `reprice_cooldown_secs` | seconds | `30` | same |
| `max_reprices_per_market` | count / rolling 3600s window | `12` | `manage_resting_leg`; window expires even without a successful replace |
| `order_replacement_policy` | `legacy` / `shadow` / `smart` | `smart` on `paper_10k`; serde default `legacy` | Who decides keep/replace/cancel for a resting bid (`gdsm/replacement.rs`). `shadow` acts exactly like `legacy` and records the smart decision. Stored configs without the field stay `legacy`. Where each path gets its policy: UI create and API create **without** `config` → `paper_10k` → `smart`; API create **with** a `config` object that omits the key → `legacy` (serde default, the same rule as stored rows); historical replay without a supplied GDSM config, the strategy-lab baseline and `GET /api/v1/gdsm/profile` → `paper_10k` → `smart`. A replay run stores its full config (with the policy), so a run is reproducible from its own record, but a *default* replay made before Smart Replacement (implicit `legacy`) and one made after (implicit `smart`) are different configurations: pin the policy explicitly when comparing across that boundary |
| `order_replacement_min_ticks` | book ticks, 1..=50 | `2` | Smart: material move floor |
| `order_replacement_spread_fraction` | 0..=1 | `0.5` | Smart: material move = `max(min_ticks, ceil(spread_ticks * fraction))`, in the book's own ticks |
| `order_replacement_min_age_secs` | seconds, 0..=3600 | `120` | Smart: an ordinary replace waits until the order is this old. Never delays a safety cancel |
| `order_replacement_hysteresis_ticks` | ticks, 0..=50 | `2` | Smart: extra ticks needed to reverse the last reprice direction |
| `order_replacement_oscillation_window_secs` | seconds | `900` | Smart: how long a reprice direction is remembered |
| `order_replacement_confirm_secs` | seconds, 0..=600 | `45` | Smart: a material move must persist in one direction this long before an ordinary replace (`EngineState.replacement_candidates`). Filters one-tick shading flips; never delays a safety or corrective cancel |
| `max_order_age_secs` | seconds | `0` (no age cancel) | stale resting cancel only when set above 0. Do not restore a 1-hour default |
| `first_leg_passive_entry` | bool | `true` on `paper_10k`; serde default `false` | A new first leg does not require the opposite outcome to be cheap now. Stored configs that omit the field stay on the legacy ask gate |
| `first_leg_horizon_secs` | seconds | `604800` (7 days) | Life the market must have left before a new passive first leg. Not an order lifetime |
| `second_leg_review_secs` | seconds | `1209600` (14 days) | Sets `Inventory.capital_review`. Does not cancel or sell |
| `second_leg_window_secs` | seconds | `2592000` (30 days) | From the first fill. Then `ResidualReview`: cancel resting bids, optional post-only ask at or above cost, no market sell. An already matched pair still merges |
| `first_leg_completion_gap_ticks` | opposite-book ticks | `0` (also the serde default) | Passive first leg only: how many ticks the opposite best bid may sit above the completion cap at entry (`feasibility::assess_passive_completion_path`). A resting first leg is kept while the gap stays within this value plus `order_replacement_hysteresis_ticks` |
| `shared_event_exposure_usd` | USD, optional | `paper_10k`: 5 % of the bankroll (derived, `exposure_limits_pct`); unset on a fixed-dollar config → `max_event_group_unpaired_usd` | Owner-wide first-leg exposure per event group over every running GDSM strategy of the owner (§4, owner-wide exposure). `0` disables |
| `shared_outcome_exposure_usd` | USD, optional | unset → `max_unpaired_per_market_usd` | Same, per market outcome (condition + leg). `0` disables |
| `hold_first` | bool | `true` on `paper_10k`; **serde default `false`** | Hold-First Residual Management (§4 hold-first). Stored configs and an API create whose `config` omits the key stay on their previous policy. `hold_first::validate` (create, patch) refuses it together with `adaptive_unpaired` |
| `stale_bid_cancel_ticks` | book ticks, 1..=50 | `2` (serde default `2`) | Hold-first only: `hold_first::cancel_stale_bids` cancels a resting buy ≥ this many ticks above the best bid, and a second leg this far behind a touch that rose above the cap. A safety cancel: not delayed by Smart min-age, confirm, cooldown or hourly cap |

**Resting repricing (paper):** each quote step calls `reprice_resting_for_market` before new bids. REPLACE requires a **meaningful** tick improvement (`min_reprice_ticks` and `min_meaningful_improve_ticks`) plus hysteresis. REPLACE schedules `CancelPending`, queues `pending_replaces` (`target_shares`, `replaces_order_id`), and only places after `apply_cancels`. A missing post-only target on an **inventory-capped second leg** does **not** cancel a still-economic resting bid. Per tick: `apply_trades` → `apply_cancels` → `apply_pending_replaces`. Stats `cancelled` increment on `CANCEL_ORDER_EFFECTIVE` only; `cancel_reasons` classifies risk vs economics vs execution-efficiency. Event and Halted cancel resting bids only on the markets whose jump or book actually tripped the regime, and they record `cancel_meta` so the effective cancel has a non-empty `cancellation_reason`. Daily-loss still cancels the whole book. `cancel_all` clears `pending_replaces` for the markets it cancels and does **not** reset `reprice_trackers`. `release_orders` (strategy stop) sets `cancellation_reason` to `strategy_stop: resting paper orders released`.

**Quote modes** (`QuoteMode`): `simultaneous`, `asymmetric`, `sequential`, `hybrid` (migration `0049` added `sequential`). Asymmetric and sequential share one-leg-then-other logic; hybrid quotes both legs only when the simultaneous book pair is economic **and inventory is balanced** (no unpaired excess on either leg). With YES-only or NO-only inventory, or **partial imbalance** (e.g. YES 100 / NO 80), Hybrid switches to inventory-aware quoting on the deficit leg only: `max_second_leg_price` (the largest second leg `pair_ok` accepts: `0.98 - avg_filled_other` at zero fees, see the second-leg cap below), candidate `min(post_only_bid, cap)` (legacy) or the unshaded touch only when it is inside the cap (hold-first), never using a live other-leg bid as a stand-in for fill average. If the price is not a valid post-only bid, Hybrid waits. `place_leg_internal` and pending replaces re-check `pair_ok` against inventory average so fill, reprice, event restore, and worker restart cannot bypass the cap. Fill rejection via `pair_price_breaks` stays strict. Selection still uses book `resting_pair_economics` (unchanged thresholds).

**Hybrid first-leg fallback** (`quote` → `record_hybrid_first_leg_fallback`): when the pair is economic (`pair_ok` on the tick-rounded bids) but `assess_simultaneous_entry` refuses it (either completion arm above `max_second_leg_price`), Hybrid records the simultaneous rejection as its own structured decision (`HYBRID_FIRST_LEG_FALLBACK`, with `simultaneous_entry` code/detail, the cheapest leg by best bid, its quote price and the second-leg cap) and then **falls through to the existing first-leg-only path** instead of returning `REJECT_QUOTE_SECOND_LEG_INFEASIBLE`. It is not an unconditional order: `place_leg_internal` still applies phase, `pair_ok` vs inventory average, max open orders/concurrent markets, reduce-only, clip/capital, `max_unpaired_per_market_usd`, `max_unpaired_total_usd`, event-group cap and — for an opening first leg — `assess_second_leg_completion`. So the fallback places the cheap leg only when its own completion is feasible, and otherwise rejects with the gate's precise code (`opposite_ask_above_cap`, `no_second_leg_cap`, ...). `QuoteMode::Simultaneous` keeps the immediate rejection; Asymmetric/Sequential were already one-leg paths and are unchanged.

**Late-print grace (F1, 2026-12-11):** the per-market Data API tape (`/v2/trades?conditionId=`) is served through CloudFront with `max-age=300`, so prints reach the worker up to ~5 min after the book shows the sweep. A cancelled order with a remaining size therefore stays `CancelPending` for `late_print_grace_secs` after `cancel_effective_ts`: its reserve stays held, the leg stays busy (no new bid on top), and it fills only from prints stamped `placed_ts < ts < cancel_effective_ts`. A fully filled order finalizes at once. Lifetime stats use `min(effective, now)`. Historical replay forces grace 0 (`replay_engine_config`), because replay delivers prints by their own timestamps. Unit and DB tests that check cancel mechanics with an in-sync feed pin grace 0. Scenarios: `late_print_scenarios.rs`. Do not cap `queue_ahead` by displayed size: with a lagging tape it double-counts the same sweep.

**Cancel timestamps and finalisation deadline (2026-12-17):** every cancel goes through `RestingOrder::request_cancel`, which sets `cancel_requested_ts` once, `cancel_effective_ts` and `cancel_scheduled_effective_ts` (kept after finalisation, when `cancel_effective_ts` is cleared); finalisation sets `cancel_finalized_ts`. In event execution a cancel is finalised only with a complete tape watermark inside `[effective + grace, effective + 900 s)`. If that window is missed (REST failure, market removed from the Universe, worker stopped), no later read can prove anything, so `apply_cancels_scoped` finalises at `effective + grace + TRADE_LOOKBACK_SECS` on any step, counts `stats.cancels_finalized_without_tape_proof` and notes `CANCEL_FINALIZED_WITHOUT_TAPE_PROOF`. Do not shorten the 420 s grace and do not release a reserve earlier. Scenarios: `cancel_lifecycle_scenarios.rs`.

**Book recovery window (event execution, 2026-12-17):** a market with obligations and no confirmed book is not stepped for `BOOK_RECOVERY_WINDOW` (30 s, `event_runtime::recovery_action`): resting orders stay, nothing is quoted or repriced, prints wait, a REST book is requested every 3 s. Only when the window runs out does the runtime send a safety observation and the engine cancel (`REGIME_DATA_HALT`, reason `stale or invalid book (<state>)` with the exact `BookState` code or `book_ts_regression`). `store::apply_live_market_events` holds back an unusable non-safety observation without writing, rejects an older REST book that has no newer venue evidence, and keeps the acted-on clock when the evidence is newer (stream order, or `venue_confirmed_ts >= last_book_ts + 2`). An empty book with no timestamp is `BookState::NoData`, not `invalid_tick`. Hold-first skips markets outside the event batch, and `residual_log` records a change of decision only. Do not turn the window into an unbounded hold and do not remove the engine's own cancel on an unusable book.

**Post-only submission guard:** every new bid is revalidated against the current snapshot immediately before placement (`place_leg_internal`): invalid tick → `REJECT_QUOTE_BOOK_INVALID`, missing ask → `REJECT_QUOTE_BOOK_MISSING`, limit at/above best ask → `REJECT_QUOTE_POST_ONLY_CROSS`, off-tick → `REJECT_QUOTE_NOT_ON_TICK`. Hold-first’s intentional “touch above second-leg cap” HOLD is reported separately (`REJECT_QUOTE_SECOND_LEG_ABOVE_CAP` / `REJECT_QUOTE_SECOND_LEG_NO_CAP`), not mislabeled as an invalid post-only price; the pair cap is never exceeded to force a fill.

**Cost/merge reporting:** `fee_bps` (fill fees), `merge_fee_per_share` (merge collateral deduction) and `capital_cost_bps` (pair-economics friction) remain explicit; `StrategyMetrics.financial` reports `trading_fees_paid`, `merge_fees_paid`, `realized` (net) and `gross_realized` separately. Do not invent fee values for a market type without evidence.

**Market rotation (F3, 2026-12-11):** `GdsmConfig.market_rotation` (`gdsm/rotation.rs`, off unless set; `MarketRotationConfig::recommended()` turns it on). Metric: estimated days for a 100-share bid at the current best bid to fill = (best-bid size + 100) / (7-day SELL volume on that leg at or below the bid / 7); past prints only, mint not counted. Tape: `selection/flow.rs`, `/v2/trades?conditionId=` paged by cursor, shared Data API rate slot, 6 h cache. **Admission gate** (after every existing filter and revalidation; fails closed when the tape is unavailable): >= 20 prints in 7 days, prints on >= 4 of 7 days, best leg <= 7 days. **Rotation** (`selection/rotation_cycle.rs`, end of each scan): universe markets are evaluated at most daily; a market is drained only when both legs > 30 days on >= 2 evaluations >= 24 h apart, it has been in the universe >= 72 h, it has no shares / hold-first record / unpaired entry / live sell, the rolling-24 h drain budget (2) is not used up, and a capacity-blocked candidate that passes the gate is >= 3x faster. **Safe unfilled slot release:** a market with no shares/hold-first/unpaired record, no fills, no merges and only live first-leg buy orders (`rotation::is_unfilled_positionless_with_orders`) drains after the same 72 h minimum tenure for any capacity-blocked candidate that passes the existing admission gate; partial fills and positions always block this path. Slot logs/status report `cap`, `occupied`, `reserved`, `free_slots`, `kept_without_slot`. Draining = `engine.rotation_draining`: `rotation_buy_cap` blocks new first legs (a bid completing an existing unpaired position may still rest) and `enforce_rotation_drain` cancels the resting first leg with `CANCEL_ROTATION` (normal delay + late-print grace). `remove_rotated_market_worker` removes the market only with no position, no live order (cancel-pending counts), no queued replace; a position that appears during the drain aborts it. Removed markets have a 7-day re-admit cooldown. State and history: `selection_lifecycle.rotation`; decisions: `gdsm_selection_decisions` actions `rotation_candidate`, `rotation_evaluated`, `rotation_drain_started`, `rotation_executed`, `rotation_drain_aborted`, `rotation_refused`; API: `market_rotation` in the selection status. Tests: `rotation_tests.rs`, `rotation_drain_scenarios.rs`, `tests/gdsm_market_rotation_db.rs`.

**Clock guard (F2, 2026-12-11):** `clock_guard::assess` compares the local clock with the venue on every paper tick (median `local - Date` over uncached book reads; venue book clocks in our future). If |skew| > 10 s with >= 3 samples, `tick_strategy` applies nothing (no fill, cancel, placement or merge; prints are matched on the next agreeing tick), logs ERROR, and still enforces operator controls. The selection loop skips scans for 120 s after a suspect tick. Every tick line carries `clock_skew_s`. `gdsm_selection_runs.finished_at` is `GREATEST(now(), started_at)`.

**Sim modes** (`SimMode`): `conservative` (ignores ambiguous/limit prints unless rules allow), `optimistic` (queue estimate at limit). These names are fill strictness, not a position-management style. `adaptive_unpaired` (default false) is the opt-in that reuses the same mode as a threshold profile for an unpaired first leg: every paper tick chooses sell, buy the second leg, or hold. Optimistic takes a smaller profit sooner. Conservative waits for a larger edge. Pair ceiling and minimum edge stay the configured `max_pair_cost` / `min_net_edge`. Time held is never by itself a reason to trade. It never runs together with `hold_first`: validation refuses the pair, and every engine gate reads `hold_first::adaptive_selling_enabled` (`adaptive_unpaired && !hold_first`), so a stored row that bypassed validation still cannot sell. When neither lifting the ask nor selling clears the rules, the decision is `rest_second_leg` (action `QuoteSecondLeg`) if a passive completion bid can rest at the opposite touch inside the cap (`assess_passive_completion_path`, gap ≤ `first_leg_completion_gap_ticks`); `quote()` then rests the usual capped second-leg bid. Otherwise it is `hold`. The mode thresholds (`residual::adaptive_limits`) are: Optimistic min ROI 4%, min P&L $0.50, review every 300 s; Conservative 12%, $2, 900 s. There is no loss-percentage exit (removed 2026-12-10): a price decline, however deep or close to resolution, is recorded in the rejection reason but never by itself a SELL; a sale must clear the profit rule and beat the second-leg alternative. When the decision is anything but SELL, `inventory_lifecycle::cancel_adaptive_exit_asks` moves a live adaptive exit ask (`OrderLegRole::Unwind`) on that market to `CancelPending` once (an ask already pending is not cancelled again); a print before the cancel delay can still fill it, and `apply_cancels` closes the rest. Sells reserve no USD; `shares_committed_to_sells` counts the shares a live ask claims and drops them once it is cancelled. Residual-review asks (`ResidualExit`) are not touched by this. Decisions, including holds, are stored on `Inventory.last_residual` and in `engine_state.residual_log`, which already persist in Postgres. A changed decision is also written to the step journal. Missing the field keeps the previous residual policy.

UI editable limits: see form in `apps/user/src/app/gdsm/[id]/page.tsx` (subset of fields). **Known discrepancy:** the Limits form calls shared `act()` with **HTTP POST**, while API registers **`PATCH`** on `/api/v1/gdsm/{id}`. Save limits may fail until method is PATCH (other pages use `method: "PATCH"` correctly).

---

New PAPER strategies created without an explicit config use `max_concurrent_markets=0`, `technical_max_markets=200` and `max_open_orders=400`. Existing configs and the historical `paper_10k` preset retain their explicit limits. The deployment-certified limit defaults to 20 in code (`GDSM_CERTIFIED_MARKETS` unset); since 2026-12-16 the worker service in every compose template sets `GDSM_EVENT_EXECUTION=true`, `GDSM_CERTIFIED_MARKETS=200` and `GDSM_TECHNICAL_MAX_MARKETS=200` (each overridable from the environment). Stored strategies keep their own `max_concurrent_markets` / `max_open_orders`.

## 4. Business rules and invariants

| Rule | Code evidence | Gap / risk |
|------|---------------|------------|
| Paired size = `min(YES, NO)` | `Inventory::paired()` | — |
| Merge at most current paired shares | `merge_market` uses `inv.paired()` | — |
| Merge idempotency | Key `merge:{condition}:{next_merged}` in `merge_keys`; test `merge_is_idempotent` | Event writes check the indexed durable merge key before commit. |
| No merge if pair economics fail | `pair_ok(cfg, yes_avg, no_avg)` | Uses **average** costs, not marginal |
| One-sided Hybrid second-leg cap | `max_second_leg_price` + `adjust_bid_for_inventory` | Live other-leg resting bid is not used as inventory cost |
| Placement/reprice pair check | `placement_pair_economics_ok` in `place_leg_internal` and `apply_pending_replaces` | — |
| First-leg second-leg feasibility | `feasibility::assess_second_leg_completion` / `assess_simultaneous_entry` / `assess_first_leg_only_entry` in `place_leg_internal` and the Hybrid quote path | Post-only + `max_second_leg_price` + opposite depth **and** executable ask depth for the actual clip; no fill-probability model |
| Hybrid decision tree | `engine::hybrid_first_leg_fallback` → `feasibility::assess_first_leg_only_entry` | Codes `hybrid_simultaneous_feasible`, `hybrid_fallback_first_leg_allowed`, `hybrid_fallback_second_leg_economics_failed`, `hybrid_fallback_liquidity_failed`, `hybrid_fallback_exposure_limit`, `hybrid_fallback_residual_risk_failed`. The fallback is **gated, never automatic** |
| Market quality vs execution suitability | `selection::execution::assess_execution_suitability`; `selection::lifecycle::auto_add_eligible` requires `execution_qualified` | Tier/score/tape answer "is the market good"; execution qualification answers "can a pair be completed". Auto-add skip reason `execution_not_qualified`. The first-leg-only arm judges the cheaper leg; with `first_leg_selection = economics` it also accepts the market when the other leg passes the same check, because the engine opens whichever leg can be opened (a leg that fails `assess_passive_first_leg_entry` is not a candidate in `first_leg_target`). `cheapest` keeps the single-leg check (2026-12-17) |
| Per-market inventory phase | `InventoryPhase` on `Inventory`; `inventory_lifecycle::sync_inventory_phases` | Survives in `engine_state` JSON (no new migration). New variants: `FirstLegPending`, `SecondLegPending`, `ResidualWaiting`, `ResidualClosed`, `MergePending`, `Merged`. Existing JSON names (`manual_residual`, `unwind_required`, …) still deserialize. |
| Residual policy | `residual::evaluate` + `residual_policy` | Timeout changes policy, never auto-liquidates. Controlled unwind uses executable bid VWAP, fees, max loss, and partial clips. Admission-screen failures do **not** skip residual/unwind quoting when inventory already exists. Under `hold_first`, `effective_policy` is always `WaitForSecondLeg` |
| Hold-first (`hold_first`) | `gdsm/hold_first.rs` | Unpaired leg held: no loss / trailing / time exit, no unwind, no `ResidualReview` (14 days still sets `capital_review`), no `ManualResidual` or `Unwind*` phase (a parked position returns to `SecondLegCompletion`). Second leg = unshaded touch, only when the touch is ≤ `max_second_leg_price`; Asymmetric/Sequential skip the legacy ask and ask-VWAP gates (a maker bid fills at its limit). Stale bids cancelled (`CANCEL_STALE_SECOND_LEG` / `CANCEL_STALE_FIRST_LEG`, class `stale`). No buy on the held leg (`REJECT_QUOTE_AVERAGE_DOWN`, `REJECT_QUOTE_HELD_LEG_ADD`), checked on place and on pending replace. Leftover `Unwind` / `ResidualExit` asks cancelled once; `ManualSell` and `Liquidation` untouched. Unpaired caps use worst-case commitment (`hold_first::market_commitment`): a completing second leg is exempt and its reserve not counted, a paired entry counts once. One `HoldFirstRecord` per market in `EngineState.hold_first` (labels `HOLD`, `SEEK_SECOND_LEG`, `PLACE_SECOND_LEG`, `REPRICE_SECOND_LEG`, `CANCEL_STALE_SECOND_LEG`, `PAIR_COMPLETED`, `MERGE_ELIGIBLE`, `RISK_LIMIT_BLOCKED`), logged only on change; metrics in `strategy_metrics.hold_first`. Tail release: disabled extension point `hold_first::tail_release_decision` |
| Resting-bid reprice picks bids only | `reprice_resting_for_market` | 2026-12-10: the order it manages is filtered to `side == Buy`; before, a resting sell on the leg (including an operator `ManualSell`) could be cancelled as "existing bid is at or through the ask" |
| Paper sell / unwind | `apply_sell_print`; `quote_unwind` | Buy-aggressor through resting ask; **no** LIVE sells |
| Second-leg timing | `Inventory.first_fill_ts` / `opposite_leg_first_fill_ts`; `stats.second_leg_secs` | Records first opposite-leg fill even when first-leg inventory already existed |
| Marks | `analytics::mark_inventory` | Mid, executable bid-side, unwind-after-fees; unavailable when books missing — never fabricate PnL |
| Stale second-leg churn | `hold_stale_unfillable_second_leg` in `manage_resting_leg` | Skips `REPRICE_STALE` when ask is above cap and bid is already capped |
| Limits before each new order | `place_leg` checks unpaired, group, deploy, cash | — |
| Partial fills update orders + capital | `apply_trades` | — |
| Fill idempotency (per tick) | `fill_keys` + per-print `seen` set `{print.id}:{order.id}` | Event writes look up the candidate keys by strategy before matching and archive newly decided keys in the fill transaction. |
| Paper: no exchange orders | `mod.rs` crate docs; runtime only reads books/tape | **Guaranteed** for current code path |
| Capital identity | `debug_assert!(state.capital.identity_ok())` after `step`; `save_locked` returns an error when the identity does not hold | A release build no longer persists a broken cash identity |
| One strategy tick failure isolated | `tick_running` per-id try | — |
| Strategy stop cancels every resting order for that strategy | `release_orders` | Does not affect other strategies |
| Removing one market cancels only that market | `release_orders_for_market` from the user `remove_market` path | Other markets' orders, pending replaces, and reserved cash stay. A short reserved balance or a broken cash identity changes nothing and the transaction rolls back. Automatic removal (`remove_market_worker`) still refuses a market that has live orders or unpaired inventory |
| Neg-risk / non-binary excluded | `screen_meta` | — |

**Regime `Halted` / `Event`:** `Halted` means every book on the tick is stale or invalid (`book_stale_secs`, still 15). One stale book cancels and skips quotes on that market only. The other markets are judged and quoted on their own books. A fresh book on a later tick restores that market without a worker restart. `Event` (a usable book jumped by at least `event_jump`) pauses entry and cancels resting bids in the affected event group. Unrelated markets remain eligible for trading. Event execution carries the group hold across scoped batches for one `book_stale_secs` window. Daily loss still cancels the whole book and pauses new quotes. A saved `Halted` regime does not skip fetching a new candidate's book. **DB status `halted`** is not wired from engine regime in the current store layer.

**Quiet but current books (venue-confirmed):** The CLOB `/book` `timestamp` moves only when the book changes. A book that hasn't changed for more than `book_stale_secs` is therefore not proof that the feed is stale. The paper runtime records `MarketSnap::venue_confirmed_ts` from the venue's HTTP `Date` header on each `/book` response. `engine::book_state` now exposes the classification (`active`, `quiet_confirmed`, `missing_timestamp`, `incomplete_book`, `invalid_tick`, `invalid_book`, `stale_unconfirmed`, `venue_evidence_expired`) and step/selection metrics split counts; selection rejects incomplete/invalid books with `book_incomplete` / `book_invalid`, while only active or venue-confirmed quiet books are admitted/quoted. Each market has three engine book states (`engine.rs` `book_active` / `book_quiet_confirmed` / `book_unusable`):

| State | Condition | Behaviour |
|-------|-----------|-----------|
| Active | `data_ok` and `now - book_ts <= 15` | Normal quote, reprice, fill |
| Quiet, confirmed | `data_ok`, book older than 15 s, `venue_confirmed_ts >= book_ts`, and `now - venue_confirmed_ts <= 15` | Resting bids stay and can fill from later SELL prints. No new bids, no reprices, pending replaces wait (`QUIET_BOOK_HOLD` audit). Does not count toward `Halted` |
| Unusable | Anything else (stale with no evidence, evidence older than the book change or older than 15 s, `data_ok` false) | Unchanged: cancel the market's bids, no quotes, no fills |

The venue clock counts as evidence only when all of these hold:

- both YES and NO responses carry a parseable `Date`;
- `cf-cache-status` is not `HIT`, `STALE`, `UPDATING` or `REVALIDATED`;
- `Age` is absent or `0`.

Otherwise `venue_confirmed_ts = 0` (`polymarket/parse.rs` `book_served_at_secs`, `runtime.rs` `venue_confirmation`). The local clock is never used as evidence. `screen_market` freshness, selection admission, the residual stale hold and the 15-second boundary are unchanged. **Residual risk:** the `Date` header is set by the CDN edge for an origin-served response. It shows the venue answered at that time, but it can't rule out a cache inside the origin.

**Operator marks:** `operator_view` reports unrealized PnL from persisted `state.marks` written by `refresh_marks`. `marks_unavailable` is true when a share-bearing position has no complete stored mid or executable bid. An empty book list on the API read does not by itself force the flag. Invested, reserved, and exposure gates do not use that flag.

**Paper fill price (2026-12-10):** a resting order is a maker order and trades at its own limit. A SELL-aggressor print below a resting buy's limit fills it at `order.limit`; a BUY-aggressor print above a resting ask fills it at the ask's limit. The print's own price is kept as `FillRecord.print_price` (absent on older records and on reconciliation / liquidation fills). Fill size rules are unchanged: below the limit `min(remaining, print size left)`, at the limit only what exceeds `queue_ahead`, never across a cancel effective time, never in the placement second, one print never fills more than its size across orders. The pair check on a fill uses the limit. Before this, fills were booked at the print price: 33 recorded buy fills were understated by $25.03 (14.2% of booked cost).

**Tick metadata:** prices are integer multiples of the book's own tick. `engine::valid_tick` accepts a tick in (0, 0.1] whose reciprocal is an integer; anything else (missing = 0, negative, 0.003, 0.5) is invalid. An invalid tick on either leg makes the snapshot unusable (`snap_data_ok`), `Book::valid()` false, `post_only_bid` / `buy_on_tick` None, a Smart replacement decision `CancelForSafety` ("no valid tick metadata"), the adaptive exit ask and the HARD CLOSE sell limit unpriceable. The live runtime treats a `/book` response without `tick_size` as tick 0 (`BookFetch::tick_reported`, `runtime::fetch_to_book`); `parse_order_book` still defaults 0.01 for its other callers. Shading is counted in ticks of the book (`shade_ticks`): Trending one tick, flow and skew `ceil((skew*0.02 + flow)/0.01)` ticks. The old flat $0.01 flow shade was ten ticks on a 0.001 book. Exception: historical replay (§10).

**Unsupported resting orders:** with Smart replacement, a resting buy that has had no proposed quote since `EngineState.no_target_since[order_id]` and whose limit is more than `first_leg_passive_ticks + order_replacement_hysteresis_ticks` ticks below the best bid is confirmed for `order_replacement_confirm_secs` (45 s) and then cancelled (`CancelForSafety`). Inside that band the bid is kept (rule 4). A target that reappears clears the clock; the clock survives restarts and is purged when the order stops resting. A resting passive first leg whose completion path is gone by more than that exit band fails `existing_bid_economics`: it is replaced by a valid proposal or cancelled, never held.

**Unpaired position report:** `positions::refresh` rebuilds `EngineState.unpaired_report` after every step's marks: held / missing leg, shares, average, age since first fill, missing-leg target (`max_second_leg_price` on the tick), best bid / ask, completion cost now (ask) and passive (bid), gap in ticks and the gap at first report (`adverse_move`), mid / executable-bid marks and unrealized P&L (only when the market is purely one-sided), realized, status (`completable_now`, `passive_completion_available`, `waiting_for_missing_side`, `book_unavailable`), seconds to resolution and `approaching_resolution` (≤ `first_leg_horizon_secs`). It never trades.

**Owner-wide exposure:** `store::apply_snaps` takes `pg_advisory_xact_lock(hashtextextended('gdsm_shared_exposure:'||owner, 0))` after the existing lease → account → strategy locks, then reads the owner's other running, non-deleted strategies (inventory, live orders, universe groups extracted in SQL) into `EngineState.shared_exposure` (never persisted). Exposure is unpaired cost plus the reserve of live first-leg buys. In `place_leg_internal`, a new first-leg order is refused with `REJECT_QUOTE_SHARED_EXPOSURE` when sibling + own + this reserve exceeds the outcome cap (checked first) or the event cap; a sibling whose state cannot be parsed also refuses new first legs. "First-leg order" means `is_first_leg` (the predicate that tags `OrderLegRole::FirstLeg`), so both bids of a paired Hybrid/Simultaneous entry are checked; `adds_first_leg_exposure` exempts paired entries from the passive-entry feasibility gate only. Second legs, fills, cancels and merges are never blocked by it. Each strategy keeps its own capital and ledger. `load_shared_exposure` is public for the DB tests in `tests/gdsm_shared_exposure_db.rs` (aggregation, exclusions, fail-closed parse, advisory lock serialisation and rollback, concurrent steps under a cap); run them only where 127.0.0.1:5440 is a disposable server.

**Market slots (2026-12-12, `gdsm/slots.rs`):** one definition of a slot for the engine (`place_leg`), the universe check (`check_universe_add`) and discovery admission (`selection::incremental`). A market occupies a slot when it is not confirmed closed or resolved and it has a live order (cancel in delay or late-print grace included), a queued replace, or shares the engine can still act on (a pair waiting for its merge, or a one-sided excess that is not dust, `dust::residual_dust`). A resolved/closed market and a dust residual keep their universe entry, shares, cost, valuation, fills, merges and journal, but take no slot. Discovery adds a bounded reservation: an empty universe entry (no shares incl. dust, no hold-first/unpaired record, no order, no replace, not closed, not draining) admitted or last active less than `IDLE_SLOT_RELEASE_SECS` (2 h) ago keeps its slot; admission compares `SlotUsage::used()` (occupied + reserved) with the cap, not the universe length. In automatic selection, `selection::idle_release` (end of each scan) removes an empty entry idle past the grace through `store::remove_idle_market_worker` (all conditions rechecked under the row lock; a second release finds it gone) and sets a 24 h re-admit cooldown (`IDLE_READMIT_COOLDOWN_SECS`, stored in `selection_lifecycle.rotation.cooldown_until`, honoured by admission whether or not rotation is enabled); decision action `idle_slot_released`, history action `idle_released`. Scan stats carry `slots_at_start` and `idle_release`. The cap (20), filters, economics, hold-first, the second-leg cap and the rotation rules are unchanged. Tests: `gdsm/slots_tests.rs`, `tests/gdsm_slot_release_db.rs`.

**Marked drawdown:** `metrics::EquityCurve` (`EngineState.equity`) samples cash + reserved + marks (mid and executable bid) after every step's `refresh_marks`, only when every share-bearing market has a mark. Once it has a sample, `peak_equity` / `max_drawdown` follow the mid-marked curve; cost-basis equity is used only before the first sample. `operator_view` adds `strategy_metrics` (execution, pairs with cost buckets, unpaired aging, financials; unavailable values are null), `unpaired_positions` and `equity_curve`.

**Settle:** `engine::settle` exists for resolution payout simulation; not part of routine worker tick (backtest/historical paths may use related flows — verify call sites before changing).

---

### Economic decision model (Hybrid entry + selection)

**Simultaneous entry (branch A)** — both legs may be quoted only when
`pair_ok(cfg, yes_bid, no_bid)` (all-in ≤ `max_pair_cost` and `1 - all_in ≥ min_net_edge`,
including `friction` = fee on gross + capital cost + merge fee) **and**
`assess_simultaneous_entry` passes, i.e. each direction can complete the opposite leg
post-only at or below `max_second_leg_price(cfg, filled_limit)` with executable ask depth for
the clip.

**First-leg-only entry (branch B)** — `paper_10k` uses passive entry. Permitted when all of:
1. `assess_passive_first_leg_entry` passes: the limit leaves a positive later
   `max_second_leg_price`, sits at or below the leg's own best bid, that bid has
   `min_depth_usd`, **and (2026-12-10) the missing side has a realistic passive completion
   path**: the opposite best bid, on the opposite book's tick, is at most
   `first_leg_completion_gap_ticks` (default 0) above `max_second_leg_price(first_avg)`, a
   post-only completion bid can rest there, and that pair passes `pair_ok`. `first_avg` is the
   larger of the order limit and any unpaired average already held on that leg, so adding to a
   held leg is judged too. `passive_first_leg_limit` walks the first-leg price down (at most
   `first_leg_passive_ticks`, hard max 20, on the leg's own tick grid) to find such a price; if
   none exists the entry is skipped. The opposite **ask** does not have to be inside the cap.
   Set `first_leg_passive_entry` false to restore the legacy `assess_second_leg_completion` gate
   (opposite ask already inside the cap, with executable ask depth for the clip);
2. projected unpaired (`market + pending + clip`) ≤ `max_unpaired_per_market_usd` **and**
   book-wide projected unpaired ≤ `max_unpaired_total_usd`;
3. the market phase does not block a new first leg and `end_ts - now > opening_horizon_secs()`
   (7 days when passive entry is on, otherwise `second_leg_timeout_secs`).
Otherwise the quote is refused with an explicit `hybrid_fallback_*` code (branch C).

**Second-leg clock** — measured from `first_fill_ts` (else `unpaired_since`). 48 hours does not
cancel the second-leg bid and does not sell the first leg. At 14 days `capital_review` is set and
quoting continues. At 30 days the phase is `ResidualReview`: resting buys are cancelled, a
post-only sell is placed only when it is strictly inside the spread and at or above average cost,
and matched shares still merge. Under `hold_first` neither 48 hours nor 30 days changes anything:
the second leg keeps being sought at the touch and nothing is sold. `max_pair_cost` stays 0.98. Risk ceilings (`paper_10k`) are 5 % per market, 5 % per event, 5 % owner-wide per event and 21 % total of the configured bankroll ($500 / $500 / $500 / $2,100 at $10,000), and 20 markets.

**Second-leg cap** — `max_second_leg_price(cfg, avg_filled) =
(min(max_pair_cost, 1 - min_net_edge) - const_friction) / (1 + fee_bps/1e4) - avg_filled`, the
largest second leg `pair_ok` accepts. Ceiling and edge are independent tests: 0.98 / 0.01 at zero
fees gives `0.98 - avg_filled` (edge 0.02 at the cap); a larger edge binds on its own (0.03 →
0.97). Until 2026-12-10 it also took `min` with `max_pair_cost - avg_filled - min_net_edge`, which
subtracted the edge twice and made the effective ceiling 0.97; that term is gone for every config.
It uses the filled-leg **average cost**, never a live resting bid, and it is recomputed on every
reprice.

**Residual exposure bound** — unpaired cost per market / book / event group is capped by
`max_unpaired_*_usd` (defaults unchanged: $2,000 / $3,000 / $3,000; proposed owner values $500
market, $500 event, `shared_event_exposure_usd` $500, $2,100 total are **not** active and need
owner approval); under `hold_first` the check uses worst-case commitment and exempts a completing
second leg; timeout switches `residual_policy` (never auto-liquidation) and
`residual::evaluate` owns unwind sizing (executable bid VWAP, fee, max loss, partial clips).

## 5. Data architecture



### Tables (GDSM live paper)

- **`gdsm_strategies`** — one row per strategy; `config` + `engine_state` (JSON `Persisted`: `{ engine: EngineState, universe: ListedMarket[] }`); denormalized USD columns from `engine.capital`.
- **`gdsm_selection_runs`** / **`gdsm_selection_decisions`** — selection scan audit (`0065`). One decision row per analysed candidate (~1,950 a scan). **Retention (2026-12-12, `gdsm/selection/retention.rs`, migration `0073`):** a worker task, separate from the paper and selection loops, deletes the per-candidate detail (`candidate_evaluated`, `candidate_not_evaluated`, `auto_add_skipped`, `auto_add_revalidate_skipped`, `auto_remove_skipped`, `rotation_candidate`) older than `GDSM_SELECTION_DECISIONS_RETENTION_DAYS` (default 7; `0` off; 1..=3650), every `GDSM_SELECTION_DECISIONS_RETENTION_INTERVAL_SECONDS` (default 600, min 60), in batches of `GDSM_SELECTION_DECISIONS_RETENTION_BATCH` rows (default 2,000, max 10,000; at most 250 batches a pass, 100 ms apart). Each batch is one short transaction (`statement_timeout` 15 s, `lock_timeout` 2 s) behind `pg_try_advisory_xact_lock('gdsm_selection_decisions_retention')`: a second pruner yields instead of waiting. Stateless: an interrupted batch rolls back and the next pass resumes. Lifecycle rows (`auto_add`, `auto_remove`, `rotation_*` other than `rotation_candidate`, `market_closed_detected`, `market_resolution_valued`, any unlisted action) and `gdsm_selection_runs` are kept. `0073` adds `(created_at)`, `(strategy_id, created_at DESC) INCLUDE (action)` and a partial `auto_add` index, and `GRANT DELETE` to `pommarket_worker`; rollback `docs/deployment/0073_gdsm_selection_decisions_retention_rollback.sql` (run before the 0072 rollback). The selection status API reports `counts.admitted` all time and `counts.rejected_or_skipped` / `counts.decision_rows` for the last `counts.window_hours` (24). Tests: `tests/gdsm_selection_retention_db.rs`.
- **`gdsm_journal`** — append-only audit: `kind` (`fill`, `merge`, `step`), unique `idempotency_key`, `payload` jsonb.

### Related (not GDSM ledger)

- **`users`**, **`trading_accounts`** — ownership and paper account gate.
- **`historical_backtest_runs`** (`0050_historical_backtest.sql`) — archive backtests calling `run_gdsm`; independent of `gdsm_strategies`. Those runs read the V1 `l2_capture` layout. V2 does not replay them. The V2 prototype (`prototype/capture-v2`) records coverage and refuses a strict GDSM decision when the book was not observed. It does not change `gdsm::step`, and a trade print is still not proof that a resting bid would have filled. `queue_ahead` remains an estimate from displayed size.

### Engine state (inside `engine_state`)

- `markets: BTreeMap<condition_id, Inventory>` — yes/no shares, costs, `merged_shares`, `unpaired_since`.
- The full engine projection has `orders`, `fills`, `merges`, `capital`, `regime`, `stats`, and dedup sets. An event strategy with `history_version=1` keeps current state in its row and reconstructs historical fields from the normalized relations when requested.

### Persistent limit-order lifecycle (`RestingOrder`)

GDSM is a **passive quoting** strategy: every entry is a resting post-only limit bid that the
engine owns, monitors and reprices. There is no other order store — `EngineState::orders` is the
single source of truth, and `gdsm::order_rows` only *projects* it for the API/UI.

| Field group | Fields |
|---|---|
| Identity | `id` (`ord-<market>-<leg>-<seq>`), `condition_id`, `leg`, `side` |
| Pricing | `limit`, `filled_notional`, `filled_cost`, `average_fill_price()`, `average_fill_cost()` |
| Quantity | `original_shares`, `filled_shares`, `remaining()`, `reserved_usd` |
| Type/TIF | `order_type` (Limit), `time_in_force` (Gtc/Gtd/Ioc), `post_only`, `expiration_at` |
| Lifecycle | `status`, `placed_ts`, `updated_at`, `last_repriced_at`, `reprice_count`, `replaces_order_id`, `cancellation_reason`, `leg_role` (FirstLeg/SecondLeg/Unwind) |
| Queue | `queue_ahead`, `queue_estimated` |

Statuses: `pending_submission`, `open`, `partially_filled`, `filled`, `cancel_pending`,
`cancelled`, `expired`, `rejected`. Terminal states never change again (`RestingOrder::terminal`).

**No artificial time cap.** `order_expiry_secs = 0` (default) means **GTC**: a first leg may rest
for days until it fills, the economics stop working, or risk cancels it. `order_expiry_secs > 0`
places **GTD** orders with `expiration_at`; `expire_due_orders` releases their collateral and
marks them `expired` (reason `gtd_expired: …`). `max_order_age_secs` defaults to **0 = no age
rail**; setting it re-enables a strategy-side age cancel. Long waits are the strategy's patience,
never a defect.

**Lifecycle audit.** Every step emits `StepReport.order_events` (`submitted`, `partially_filled`,
`filled`, `cancel_scheduled`, `cancelled`, `expired`, `repriced`) with `limit`, `shares`, `price`
and `reason`. They are persisted with the decision envelope, so replay and the UI can explain
every transition. `cancel_meta` keeps the classification; the order itself keeps the reason.

**Repricing** never chases the market: a replace happens only when the recomputed target is at
least `min_reprice_ticks` away, the cooldown elapsed, the rolling `max_reprices_per_market` cap is
not exhausted, `reprice_hysteresis_ticks` is satisfied for direction reversals, and the target pair
still clears `max_pair_cost`. If the target pair fails `pair_ok`, the order is **cancelled**
(`REPRICE_PAIR_FAIL`) instead of being repriced upward into a bad pair.

**Smart replacement** (`order_replacement_policy = smart`, `gdsm/replacement.rs::decide`). One
structured `ReplacementDecision` per resting order per step (`StepReport.replacement_decisions`,
`gdsm replacement decision` info log, `stats.replacement_outcomes`). Outcomes: `KEEP_EXISTING`,
`REPLACE_ORDER`, `CANCEL_FOR_SAFETY`, `WAIT_FOR_BETTER_EVIDENCE`, `NO_EXISTING_ORDER`. Order of rules:
1. Mandatory cancels, unchanged and never delayed: reduce-only heavy leg, target pair fails `pair_ok`,
   `max_order_age_secs`. Stale/disconnected book, event and daily-loss cancels run earlier in `step`
   and never consult the replacement layer.
2. Book without a valid bid/ask, or existing bid at/through the ask → `CANCEL_FOR_SAFETY`.
3. Existing bid fails its **own** economics (second leg vs inventory cap; passive first leg with no
   second-leg cap at its limit; else pair check) → replace if a valid proposal exists and the leg's
   cooldown/cap allow it, else `CANCEL_FOR_SAFETY`.
4. No proposed price (shading/tick rounding or the passive walk found none) → `KEEP_EXISTING`. This
   replaced the legacy `REPRICE_NO_TARGET` cancel, the dominant churn source on thin low-priced books.
5. Proposal not post-only or failing placement economics → `KEEP_EXISTING` (never cancel-and-fail).
   The strategy's own hold rule (`hold_competitive_bid` / `min_order_life_secs` via
   `execution::keep_resting_bid`) is honoured → `KEEP_EXISTING`; smart never replaces more eagerly.
6. Move below the material threshold → `KEEP_EXISTING`; order younger than
   `order_replacement_min_age_secs` → `WAIT`; reversing the last direction inside the oscillation
   window needs `material + hysteresis` ticks → `WAIT`; leg reprice cooldown or hourly cap → `WAIT`.
   A material move not yet observed for `order_replacement_confirm_secs` in the same direction → `WAIT`.
7. Otherwise `REPLACE_ORDER`: cancel first (`CancelPending`), the new bid is placed only after the
   cancel is effective and re-passes placement economics. A dropped replace increments
   `stats.replacements_failed`. The cancel/replace is never treated as atomic.
Shadow and smart decisions carry `counterfactual` (what the other policy did/would do). The quote
calculation, queue model, freshness rule and entry filters are not changed by any policy.

```mermaid
erDiagram
    users ||--o{ gdsm_strategies : owns
    trading_accounts ||--o{ gdsm_strategies : paper_account
    gdsm_strategies ||--o{ gdsm_journal : audit
    gdsm_strategies {
        uuid id
        jsonb config
        jsonb engine_state
        text status
        numeric bankroll_usd
    }
    gdsm_journal {
        uuid id
        text kind
        text idempotency_key
        jsonb payload
    }
```

---

## 6. HTTP API (verified routes)

Registered in `gdsm_http::routes()`:

| Method | Path | Role |
|--------|------|------|
| GET | `/api/v1/admin/gdsm` | admin — all strategies |
| GET/POST | `/api/v1/gdsm` | user list / create |
| GET | `/api/v1/gdsm/profile` | `paper_strategy_defaults()`: what a create without `config` stores. With `?profile=conservative\|balanced_adaptive\|higher_activity&bankroll=N[&first_leg=control\|balanced\|mid_range]`: that bankroll-scaled profile (`gdsm/profiles.rs`), read-only |
| POST | `/api/v1/gdsm/scan` | Gamma metadata scan (`scan_gamma`) |
| POST | `/api/v1/gdsm/compare` | Replay mode comparison (`compare_modes`) |
| GET/PATCH/DELETE | `/api/v1/gdsm/{id}` | detail / patch / soft-delete (archive) |
| GET | `/api/v1/gdsm/archived` | user — archived strategy summaries |
| GET | `/api/v1/gdsm/archived/{id}` | user — archived read-only detail + journal + diagnostics |
| POST | `/api/v1/gdsm/{id}/start` | run paper |
| POST | `/api/v1/gdsm/{id}/stop` | stop + release orders |
| POST | `/api/v1/gdsm/{id}/markets` | add market |
| DELETE | `/api/v1/gdsm/{id}/markets/{condition}` | remove market |
| GET | `/api/v1/gdsm/{id}/orders` | persistent order book: `{ orders, capital, generated_at }` (read-only projection of `engine_state.orders`) |

Create/stop/start responses include `"execution": "paper"`.

Historical GDSM backtest API lives under `historical_backtest_http.rs` (separate from live `gdsm_strategies` rows). UI: `GdsmHistoricalBacktestPanel` on `/backtesting`, `/backtests/historical`, historical-data market page.

---

## 7. User interface

| Route | File | Behavior |
|-------|------|----------|
| `/gdsm` | `apps/user/src/app/gdsm/page.tsx` | List; create with paper account |
| `/gdsm/[id]` | `apps/user/src/app/gdsm/[id]/page.tsx` | Detail, start/stop, inventory (paired/unpaired), orders, fills, merges, scanner, limits, compare |
| Nav | `apps/user/src/components/desk.tsx` | Link “GDSM” |
| Admin | `apps/admin/src/app/gdsm/page.tsx` | Read-only list via admin API |

**Paired display (UI):** `paired = min(yes, no)` — mirrors backend `Inventory::paired()`.

**Refresh:** Detail polls every 8s (`refreshMs: 8000`).

---

## 8. Evolving GDSM (agent rules)

1. Read this skill **completely** before changing GDSM behavior.
2. State explicitly **which rule or behavior** changes.
3. Trace impact: **UI → API → store → engine → worker → DB → journal → tests/backtest**.
4. Do not change one layer without checking callers/consumers.
5. Update **this file** when business logic, parameters, or invariants change.
6. New parameters: document name, units, default, bounds, enforcement site.
7. Changed invariants: update **tests** (`engine.rs` `mod tests`, `historical_backtest::audit`).
8. Remove obsolete rules from this doc — do not leave contradictions.

---

## 9. Verification after changes

From repo root:

```bash
# GDSM engine unit tests (lib)
cargo test --manifest-path backend/Cargo.toml --lib gdsm::

# Historical GDSM audit tests (lib, backtest invariants)
cargo test --manifest-path backend/Cargo.toml --lib historical_backtest::audit

# Hold-First Residual Management (strategy, orders, risk, lifecycle, research replays)
cargo test --manifest-path backend/Cargo.toml --lib gdsm::engine::hold_first_scenarios

# 2026-12-10 correction scenarios (fill price, ticks, stale orders, scenarios A-H)
cargo test --manifest-path backend/Cargo.toml --lib gdsm::engine::corrections_scenarios

# Deterministic multi-strategy paper validation (seeded, in memory, prints a JSON summary)
cargo test --manifest-path backend/Cargo.toml --lib gdsm::engine::corrections_validation -- --ignored --nocapture

# Broader integration (does not include all GDSM unit tests — add gdsm above)
bash scripts/test-integration.sh
```

**Manual / integration checks**

- Create strategy only on **paper** account; live account → 400/error from store.
- Start strategy → worker logs `gdsm paper tick` with fills/merges counts.
- Confirm no CLOB **order placement** calls from `gdsm::runtime` (read-only client).
- Merge: after both legs fill, `engine.merges` grows; paired shares decrease; `realized_pnl_usd` column updates.
- Stop strategy → resting orders cancelled in `engine_state`.
- Regression: run copy-trading integration tests in `test-integration.sh` when touching shared worker or DB roles.

**Paper isolation:** GDSM paths must not set `CONFIRM_LIVE_TRADING` or invoke live execution modules used by copy trading.

---

## 10. Known limitations and doc vs code

| Topic | Fact |
|-------|------|
| Live trading | **Not implemented** for GDSM |
| `status = halted` | In DB CHECK; rarely/never set by current Rust |
| Limits form HTTP method | Detail page saves with `PATCH /api/v1/gdsm/{id}` |
| Scanner | Metadata filter; books rechecked each tick |
| Pre-CLOB shortlist | Quality head plus a 900s rotating slice. Batch size is `selection_max_candidates` (default 25, cap 120). Markets outside that batch are not CLOB-analyzed on that scan. Gamma liquidity is a proxy, not book depth. The legacy paper tick refreshes the full universe. Event execution services the monitored registry. |
| Historical backtest | Separate table/runner; shares `gdsm::step` only |
| Selection scan clock (deliberately unchanged) | Applies to the read-only scan API (`POST /gdsm/scan`) only: the worker walk (`selection/tick.rs` `consider_market`) reads `now` per candidate immediately before that candidate's reads, so its `stale_book` is the venue book clock being more than 15 s old (measured 2026-12-12: quiet books, uncached `/books`, clock skew 0–2 s; `reports/validation/GDSM-SELECTION-OPTIMIZATION-FINAL.md`). `run_strategy_selection_scan` takes `now` before Gamma discovery and before the per-market book and print reads. `evaluate_candidate` / `snap_pre_entry` therefore judge book age, cooldowns and scores against a clock one Gamma pass plus one collection pass (tens of seconds) old. A book can be scored fresh when it is already past 15 s. Admission is still safe because apply-time revalidation and the paper tick use the current wall clock. Correcting it would reject more candidates as stale, quiet markets most of all, since the scan has no venue-confirmation path. Fewer markets would reach Good or Excellent and admission volume would fall. That is an entry-criteria change and needs its own approval and a before/after comparison |
| Historical replay tick | Captured `book` rows carry no tick size (only `tick_size_change` rows do, and replay does not read them), so `historical_backtest::replay` still prices every replayed book on a 0.01 tick. 0.001-tick markets replay on the wrong grid. Fixing it needs a replay event for tick changes plus market tick metadata in the catalog |
| Shared tape across strategies | Each strategy's paper fills are matched against the same public prints independently: four strategies can each fill from one print that was only big enough for one of them. Cross-strategy print allocation is not modelled |
| Owner-wide caps default | `paper_10k` derives the owner-wide event cap as 5 % of the strategy's own bankroll (`exposure_limits_pct`). The outcome cap `shared_outcome_exposure_usd` is not derived: unset, it falls back to `max_unpaired_per_market_usd` (also 5 %). A fixed-dollar config with both unset falls back to its per-strategy caps |
| Quiet-market stale cancels | Before 2026-12-09 a quiet market went stale after 15 s and its resting bids were cancelled and reposted: 1,068 of 1,556 effective cancels (69%) in a four-hour window on 2026-12-08. A venue-confirmed quiet book now keeps its bids (§4, quiet books). A quiet book with no venue confirmation still cancels |

---

## 11. GDSM selection DB tests and PostgreSQL readiness (CI + local)

**Mandatory when changing:** `backend/src/gdsm/**`, GDSM persistence/selection code, **any** `backend/migrations/**`, `scripts/ensure-test-databases.sh`, `scripts/lib/postgres-test-readiness.sh`, or `backend/tests/gdsm_selection*.rs`.

### Commands

```bash
# Full suite (starts compose postgres, applies migrations via test harness, runs ignored DB test)
bash scripts/test-gdsm-selection-db.sh

# Clean volume integration (Docker required; removes postgres volume first)
bash scripts/test-gdsm-selection-db-integration.sh

# Readiness + path-detector unit tests (mock docker, no daemon required)
bash scripts/test-postgres-test-readiness.sh
```

Environment defaults match CI when unset: `POSTGRES_PORT=5440`, `POSTGRES_PASSWORD=pommarket_dev_password` (override for CI via workflow `env`).

### Readiness contract

- **Never** run `psql`, migrations, or Cargo DB tests immediately after `docker compose up -d` alone — initialization can accept connections and then **shut down** to finish init.
- `scripts/ensure-test-databases.sh` calls `postgres_readiness_service_start` in `scripts/lib/postgres-test-readiness.sh`:
  - Starts compose service **`postgres` once** (`docker compose up -d --wait postgres` when supported, then stable probes).
  - Requires **consecutive** successful readiness (`POSTGRES_READINESS_STABLE_PROBES`, default `2`) plus container **health** not `starting`/`unhealthy`/`restarting`.
  - Bounded timeout: `POSTGRES_READINESS_TIMEOUT_SEC` (default `120`).
  - On failure: nonzero exit and prints `docker compose ps` / recent logs.
- `postgres_readiness_exec_psql` retries only **transient** connection errors (e.g. `shutting down`, `connection refused`); permission/syntax errors fail immediately.

### CI / release gating

- **Immutable source SHA:** `resolve-release-source` → detector, GDSM tests, and image `POM_GIT_SHA_FULL` must match (`workflow_dispatch` `git_ref` included).
- **Pull requests / feature pushes:** `.github/workflows/gdsm-selection-db.yml` only (backend-image PR does **not** run a second GDSM job).
- **`main` / dispatch publish:** `.github/workflows/backend-image.yml` → `gdsm-db-validation` when detector `required=true`. **GHCR publish blocked** if required GDSM fails or detector/resolve fails.
- Postgres readiness requires Docker **health=healthy** when using project `docker-compose.yml` (see `POSTGRES_COMPOSE_HEALTHCHECK_EXPECTED`).

See `docs/qa/CI_GDSM_DB_RELEASE_GATING.md` for path lists and troubleshooting.

### Distinguish failure types

| Symptom | Likely class |
|---------|----------------|
| `shutting down` / socket errors before `cargo test` | Infrastructure / readiness |
| `cargo test` assertion or migration error | Application or schema regression |
| Green GDSM on branch but red on `main` with same SHA | Treat as readiness flake until logs show assertion failures |

---

## 12. Historical Replay lifecycle (cross-reference)

Historical Replay runs the **same `gdsm::step`** on recorded CLOB tape in
`pom-historical-replay-worker`; it is paper-only and never sends orders. Full
operational detail lives in **`docs/deployment/HISTORICAL_REPLAY_WORKER.md`**.
Cross-reference: Capture V2/Historical Replay are independent, strategy-agnostic infrastructure; GDSM does not manage Capture V2's recorded market list or recording lifecycle (see the mandatory block at the top of this skill and the canonical block in `AGENTS.md`).
What GDSM owners must keep in mind:

| Aspect | Rule |
|--------|------|
| Ledger | Replay uses `gdsm_replay_runs` / `gdsm_replay_journal` / `gdsm_replay_decisions`. It does **not** touch `gdsm_strategies` or `strategy_capital_accounts` (see migration `0048_gdsm.sql`). |
| Shared capital | One run = one engine = one wallet funded with the configured capital, across every selected market. Capital must not be replicated per market. |
| Decisions | Decision semantics come from `gdsm::step`; a replay fix must never change trading rules to make a run "look" better. |
| Submission | `POST /api/v1/historical-replay/launch` is idempotent on `config_fingerprint` + partial unique index (migration `0068`). Duplicate active submissions return the existing run. |
| Status/progress | Stages: `queued` → `claiming` → `catalog_validation` → (`tape_metrics_scan`) → `dataset_preparation` → `engine_initialization` → `gdsm_execution` → `finalization`. Catalog totals are estimates (`events_total_is_estimate`) until measured counters replace them. |
| Heartbeat | `locked_at` is renewed by an independent worker thread; a run is **stalled** only when that lease expires, never because a progress counter paused. |
| Checkpoint/resume | A checkpoint is `EngineState` + report series + `next_step` + `gaps`/integrity + snapshot + `tape_cursor` anchored on the **last applied** event (grouping look-ahead is rewound). A cursor-positioned stream starts the step counter at `next_step`; a cursor whose fingerprint no longer matches forces a full-tape replay. Resumed runs must reproduce the continuous report exactly — `cargo test --test gdsm_historical_replay_recovery`. |
| Cancellation | Stop/pause is polled during tape scan, fan-in preparation and between batches; a stopped run never enters engine initialization or GDSM execution. Partial journals are preserved. |
| Tests | `cargo test --test gdsm_replay_config_idempotency -- --ignored`, `--test gdsm_replay_catalog_first -- --ignored`, `--test gdsm_replay_cancellation`, `--test gdsm_shared_capital_replay`, plus `apps/user` Vitest (`historical-replay-*.test.ts`, `historical-replay.page.test.tsx`). |
| Docs sync | Changing replay stages, phases or idempotency rules means updating `docs/deployment/HISTORICAL_REPLAY_WORKER.md` and this table. |

---

## 13. Account trading lifecycle (SOFT CLOSE, HARD CLOSE, EMERGENCY STOP, residuals)

The account state (`trading_accounts.trading_control_state`, plus the global kill switch) maps to an
`AccountControl` that every GDSM step obeys (`engine::step_controlled`):

| Account state | `AccountControl` | GDSM behavior |
|---|---|---|
| `normal` | `Run` | unchanged strategy behavior |
| `soft_close` | `ReduceOnly { complete_second_leg }` | no new entry; every BUY cancelled (honouring `cancel_delay_secs`, fills inside the delay are kept; late prints stamped before the cancel still fill during `late_print_grace_secs`); fills, merges, sells continue; a risk-reducing second leg only when `complete_second_leg` is set, capped at the unpaired size |
| `kill_switch` / global kill | `Emergency` | no order of any kind, no merge, no sell; resting orders cancelled; never resumes by itself |
| `hard_close_in_progress` | `Liquidating` | no quoting; `gdsm::liquidation_ops::process_operations` merges or sells |

- Lock order everywhere: lease row `FOR SHARE`, then account `FOR SHARE`, then strategy `FOR UPDATE`.
- Worker lease (`worker_leases`, TTL 30 s, heartbeat 10 s): `worker_lease::ensure_held` fences every
  GDSM trading transaction; a worker without the lease places nothing. It takes the lease row
  `FOR SHARE` and checks `clock_timestamp()`, so a takeover waits for the old holder's open trading
  transaction and the old holder's next one fails with "does not hold the trading lease"
  (`tests/worker_lease_race.rs`). Copy-trading transactions are guarded by the loop-level `held()`
  flag and the pipeline's DB idempotency (`dedup_key`, `exchange_trade_id`), not by `ensure_held`.
- Worker start: lease → startup reconciliation of every account → only then the trading loops. If the
  reconciliation itself fails, the worker retries every 5 s and does not trade; an account whose
  reconciliation errors is marked `failed` (buys blocked), never left at an earlier `ok`.
- Reconciliation: pre-trade checks every tick, full `control::reconcile_account` on demand and on
  worker start (`startup_reconcile_all`). A failed reconciliation forces `ReduceOnly { false }` and
  blocks kill-switch release, SOFT CLOSE release and resume (HTTP 409).
- Migration 0072 is not re-runnable on its own (plain `CREATE TABLE` / `CREATE POLICY`). Rollback to a
  pre-0072 image: `docs/deployment/0072_trading_lifecycle_rollback.sql` (exercised by
  `tests/capture_v2_release_db.rs`); never delete its ledger row without that script.
- Migration 0071 (`capture_v2_*` tables) is unused: Capture V2 keeps its catalog on disk. It lives
  outside the release chain in `backend/migrations-capture-v2/` and no startup path applies it
  (`db::release_migrator`); a database that already recorded it is checksum-checked only. Capture V2
  is the only recorder and the only replay source (V1 is retired, no fallback). Every deploy
  recreates `clob-capture` on the release image (no capture pin or switch). See `docs/deployment/CAPTURE_V2_RELEASE.md`.
- HARD CLOSE (`hard_close::start_hard_close` → `liquidation_ops::create_items`): requires a fresh
  stored Liquidation Preview (`liquidation_previews`, 120 s, `preview_id`; stale → 409) and the phrase
  `CLOSE ALL`. Per item: cancel and verify, merge when `merge_then_sell` is recommended, then aggressive
  limit SELLs walking the bid depth (`liquidation.rs`, the same valuation as the preview). Idempotency
  key `hc:{op}:{cid}:{leg}:{attempt}`; 15 s between attempts, 8 attempts per round (`attempt_base`
  resets the round on operator retry); 5-share minimum (dust). Ends `completed`, `partial` or `failed`
  (never a false success); unsold remainder becomes a manual residual.
- Manual residuals (`gdsm::residuals`, `/residuals`, `/residuals/{id}`): every action previewed,
  confirmed, idempotent (key), audited and attributed; `resolved` only when verified flat; history is
  never deleted.
- Position risk alerts (`gdsm::risk`, `ALERT_POLICY = "notify_only"`) never trade.
- Safe deployment: `POST /api/v1/deployment/prepare` (RUN → SOFT CLOSE, never liquidates), then
  `GET /api/v1/deployment/readiness`, restart, reconcile. RUN always needs an explicit request.
- Routes: `trading_lifecycle_http.rs` (control center, reconcile, positions-risk, hard-close
  operations, deployment, residuals) and `account_control.rs` (state changes, hard-close preview/start).
- Tests: `gdsm/account_control_tests.rs` (engine), `tests/trading_lifecycle_db.rs`,
  `tests/worker_lease_fencing.rs`, `tests/trading_lifecycle_api.rs` (ignored), Playwright
  `e2e/tests/trading-lifecycle.spec.ts` via `scripts/e2e-lifecycle-host.sh` (PAPER, mock exchange).

---

## Change Log

| Date | Change | Reason |
|------|--------|--------|
| 2026-12-17 | Persistence: in-memory step cache with revision check (`state_rev`), no transaction for steps without a durable change, per-market state rows (`gdsm_strategy_state_parts`, migration 0081), `gdsm_state_doc` for all readers, deferred note-only step journal rows, process-memory persistence counters in the event-runtime log. New fields of `EngineState` must be classified in `step_cache::durable_change`; new per-market maps go into `state_parts::MARKET_MAPS` / `LEG_MAPS` / `ORDER_MAPS`. DB tests `gdsm::store::persistence_db_tests` (equivalence with one transaction per event, fault injection, concurrent writers, split / fence / rollback). No change to strategy, sizing, guards or fill rules. | The whole 144 KB state was rewritten about 6.7 times a second, 87 % of the server's WAL, mostly for book timestamps (`reports/validation/GDSM-PERFORMANCE-ROOT-CAUSE-AUDIT.md`). |
| 2026-12-17 | Capacity controller: book pressure is measured as websocket feed lag (venue timestamp to local receipt of each `price_change`, `book_feed_lag_ms`, sampled in `event_books`), not as the age of the book at decision time. Admission with `first_leg_selection = economics` accepts a market when either leg passes the first-leg-only check. New DB test `gdsm_balanced_adaptive_db` (profile persistence, restart, reservations) and an API test for creating a strategy from a served profile. `scripts/deploy/release-compose-patch.py` adds the three `GDSM_*` event-execution defaults to the worker of the compose the production cutover runs when that stored compose does not name them | First real-data PAPER hour of Balanced Adaptive (2026-12-16): with four quiet markets and ~30 ms commits the controller held `reject_new_risk` for most of the hour and lowered soft capacity from 150 to 20, because quiet books are 2–15 s old; 1,896 first-leg placements and 75 admissions were refused as `technical_capacity`. Admission also refused markets on the cheaper leg's thin touch although the engine would open the other leg. Production runs the compose stored in Coolify (created 2026-12-12), which has no `GDSM_*` event-execution entries, so the template defaults never reached the worker |
| 2026-12-16 | Balanced Adaptive preparation: `gdsm/pair_entry.rs` (first-leg choice `cheapest`/`economics` with a soft preferred range, first-leg quote modes, pair-relative sizing, full-remainder second leg, completion reserve), `gdsm/profiles.rs` (Conservative / Balanced Adaptive / Higher Activity as functions of the bankroll, served by `GET /api/v1/gdsm/profile?profile=…`), refusal buckets split (`insufficient_cash`, `deployed_limit`, `completion_reserve`, `below_venue_minimum`, `liquidity_size`, `second_leg_covered`, `first_leg_score`, `pair_economics`, `completion_path`, `stale_book`, Hybrid fallback refusals), compose templates enable event execution at capacity 200. All new config fields are opt-in; stored strategies are unchanged | Local audit 2026-12-16: mandatory cheap first leg, dollar clip on one leg, second leg capped at `max_clip_usd`, no completion reserve, `insufficient_capital` mislabel |
| 2026-12-14 | GDSM PAPER audit fixes: (1) `BookState` classification/counters (`active`, `quiet_confirmed`, `missing_timestamp`, `incomplete_book`, `invalid_tick`, `invalid_book`, `stale_unconfirmed`, `venue_evidence_expired`) + selection reasons `book_incomplete` / `book_invalid`; no freshness threshold weakened. (2) Post-only submission revalidation and explicit `REJECT_QUOTE_SECOND_LEG_ABOVE_CAP` / `..._NO_CAP` / `REJECT_QUOTE_POST_ONLY_CROSS` / `..._BOOK_MISSING` / `..._NOT_ON_TICK`. (3) `queue_ahead` is all displayed bid size at/above the limit; unknown queue is `None`; conservative mode refuses touch fills with `REJECT_FILL_QUEUE_UNKNOWN` and quality `EstimatedUnknownQueue`; fills carry `observed_ts`, `cancel_requested_ts`, `cancel_effective_ts`; stats split confirmed/estimated/uncertain/late-arriving/before-after-cancel. (4) Data API `/v2/trades` pagination `limit=500`, cursor, dedupe, 5-page/900 s cap with `trade_saturated`. (5) Safe 72 h unfilled positionless slot rotation for qualified replacement; slot `free_slots` observability. (6) Fee/merge reporting: `trading_fees_paid`, `merge_fees_paid`, `gross_realized`; no default parameter changes. | Production PAPER audit 2026-12-14: 78,086 coarse `stale_book` rejections, 50,555 mislabeled second-leg post-only refusals, 7/16 first-leg fills with `estimated_queue` and `queue_ahead=0`, Data API capped at 40, 12/20 slots held by unfilled markets; fixes make PAPER accounting conservative and observable without changing economic filters |
| 2026-12-14 | Added mandatory Capture V2 independence note (canonical block in `AGENTS.md`; implementation in historical-data-recording skill) | Capture V2 is an independent universal historical archive, never controlled by GDSM Universe/positions/orders; GDSM is one Replay consumer |
| 2026-12-12 | Unified market slot accounting (`gdsm/slots.rs`): engine, universe check and discovery admission share `occupies_slot`; resolved/closed markets and dust residuals take no slot (accounting unchanged); discovery admission counts occupied + reserved fresh entries instead of the universe length; empty entries idle 2 h are released in automatic mode with a 24 h re-admit cooldown (`selection/idle_release.rs`, `store::remove_idle_market_worker`). Cap 20, filters, economics, hold-first, second-leg cap and rotation unchanged. No migration | Deep PAPER audit 2026-12-12: discovery counted 20 universe entries while the engine counted 16 active markets; a resolved market, two dust residuals and four never-quoting markets held slots; 550 qualifying candidates were refused as `max_concurrent_markets` and rotation could not free any |
| 2026-12-12 | Selection journal retention (7 days of per-candidate detail, worker task, small advisory-locked batches, migration `0073` indexes + worker `DELETE`), selection status counts windowed to 24 h (admitted stays all time), and a per-scan strategy context cache keyed by the row version (`xmin`; `SelectionContextCache`, run stats `context_loads` / `context_reuses`). No change to trading, admission criteria, filters or the 20-market cap | `gdsm_selection_decisions` grew ~105k rows / ~230 MB a day with no retention; the status API scanned the whole table twice per poll; each scan read and parsed the 1.5 MB strategy state once per candidate (~1,650 times) |
| 2026-12-12 | Creation defaults and settings validation: `paper_strategy_defaults()` (paper_10k + automatic selection + 300 s scan pause + recommended market rotation) for creates without `config` and for `/profile`; replay, backtest and strategy lab keep `paper_10k`. `engine::validate_settings` on create and patch; the worker's effective scan interval is reported in the selection status. No trading economics, filter or limit changed; stored configs keep their values (serde defaults unchanged). UI: create page shows the defaults, settings forms enforce the same bounds, fields inactive under hold-first / smart replacement are labelled, effective smart replacement settings shown. Report `reports/validation/BOT-CREATION-SETTINGS-OPTIMIZATION.md` | A new strategy did nothing until switched to automatic; the UI accepted scan intervals the worker silently raised to 60 s, and unvalidated numeric settings |
| 2026-12-10 | Dynamic exposure limits (`exposure_limits_pct`, `gdsm/exposure_limits.rs`): `paper_10k` derives the per-market, per-event, owner-wide per-event and total unpaired caps as 5 % / 5 % / 5 % / 21 % of the configured bankroll (`capital.bankroll`), on every step and universe admission, rounded down to the cent; create/patch store the derived dollars; bankroll ≤ 0 refused on create/start and fails closed in a step; limits shown in `diagnostics.exposure_limits`, `strategy_metrics.exposure_limits`, hold-first `risk_limits` and the UI (derived fields read-only). Stored configs without the field keep fixed dollars. No migration | Owner approved 5 % / 5 % / 5 % / 21 % (= $500 / $500 / $500 / $2,100 at $10,000) and asked that they scale with the bankroll instead of being fixed dollars |
| 2026-12-10 | Hold-First Residual Management (`hold_first`, `stale_bid_cancel_ticks`; `gdsm/hold_first.rs`; doc `docs/GDSM-HOLD-FIRST-RESIDUAL-MANAGEMENT.md`): hold by default, second leg only at the touch inside the cap, immediate stale-bid cancel, no buy on the held leg, no residual review / unwind / adaptive sell, worst-case commitment exposure with completing second legs exempt, structured decision records and metrics. `paper_10k` turns it on; stored configs stay off (serde default). `max_second_leg_price` no longer subtracts `min_net_edge` twice (all configs; effective ceiling back to 0.98). `reprice_resting_for_market` manages bids only. Unpaired limits unchanged in that change (see the dynamic-limits row above). `EngineState.hold_first` is `serde(default)`; no migration | Owner research: stale completion bids are adversely selected, completing equals selling the held leg, averaging down lost, and stops/time exits underperformed holding. The cap made 0.98 an effective 0.97. A completing second leg could be refused by the unpaired caps it reduces. A resting sell could be cancelled by the bid reprice path |
| 2026-12-10 | Paper strategy corrections. (1) Maker fills book at the resting order's limit; `FillRecord.print_price` keeps the print. (2) Tick-aware pricing: `valid_tick` / `floor_to_tick`, shading in book ticks, no 0.01 fallback in GDSM pricing, runtime, adaptive exit or HARD CLOSE limit; invalid tick metadata makes a book unusable. (3) A passive first leg (including an add to a held leg) needs a passive completion path inside the cap (`first_leg_completion_gap_ticks`, default 0); filters, ceilings and clip sizes unchanged. (4) Smart replacement cancels a bid with no proposed quote outside the passive band after `order_replacement_confirm_secs` (`no_target_since`). (5) Adaptive `rest_second_leg` decision. (6) `unpaired_report`. (7) Owner-wide event / outcome exposure caps (`shared_*_exposure_usd`). (8) Marked-equity drawdown and `strategy_metrics` in `operator_view`. New `EngineState` fields are `serde(default)`; no migration | 2026-12-10 retrospective: fills booked at print understated cost by $25.03 (14%); a flat $0.01 shade was ten ticks on 0.001 books; first legs were admitted with the missing side far above the cap and never completed; bids with no target rested indefinitely; four strategies stacked the same event; drawdown read 0 because it ignored marks |
| 2026-12-10 | Adaptive loss-percentage exits (35% optimistic / 55% conservative) removed: a decline alone never sells. A non-SELL adaptive decision withdraws the live adaptive exit ask once (`cancel_adaptive_exit_asks`); residual-review asks keep their own lifecycle | A fixed loss percentage liquidated positions without a position or market risk reason, and HOLD left an earlier exit ask resting |
| 2026-12-10 | Owner-wide caps also check paired Hybrid/Simultaneous entries (`is_first_leg`, not `adds_first_leg_exposure`) | The DB test showed both bids of a paired entry were counted in the aggregate but never checked, so the live Hybrid strategies' main entry path was uncapped owner-wide |
| 2026-12-09 | Account trading lifecycle (§13): `AccountControl` per step (Run / ReduceOnly / Emergency / Liquidating), worker lease fencing, two-tier reconciliation, preview-gated GDSM HARD CLOSE with bounded idempotent SELL retries, manual residual workflow, notify-only risk alerts, safe deployment endpoints. Strategy filters, defaults and `unwind_enabled=false` unchanged | SOFT CLOSE / HARD CLOSE / EMERGENCY STOP did not reach GDSM strategies; positions left after a close had no operator workflow |
| 2026-12-09 | Smart order replacement (`order_replacement_policy`, `gdsm/replacement.rs`): a resting bid is kept unless a move is material in the book's own ticks (spread-scaled), the order is old enough, and a reversal clears hysteresis; a missing proposal keeps a still-valid bid; the proposal is validated before any cancel; safety cancels are unchanged and never delayed. `shadow` records the smart view without acting. Structured decisions in `StepReport.replacement_decisions`, `stats.replacement_outcomes`, `stats.replacements_failed`, `gdsm replacement decision` / `gdsm replacement settings applied` logs | 111 effective cancels for 114 orders (96 s median life). 75 were `REPRICE_NO_TARGET` on low-priced books: the fixed 0.01 shading (10 ticks on a 0.001 book) and the passive walk made the target vanish and reappear, cancelling valid bids that were re-placed a median 159 s later |
| 2026-12-09 | Market loop reliability. Prints are read concurrently (rate limited, bounded retry) and books last in `POST /books` batches with a `GET /book` fallback, one shared 16-permit venue limit and 8 s timeouts; each market keeps its own observation record and venue clocks (freshness is still judged per market at decision time with the unchanged 15 s rule). `EngineState.last_book_ts` rejects an observation whose venue book clock is older than one already acted on (`BOOK_TS_REGRESSION` note; the market takes the stale-book path). A print in the placement second no longer fills. Gamma pages overlap, retry transient errors with backoff and jitter, detect id gaps, and report completeness; a partial walk is recorded as a `failed` run, never as completed. `gdsm paper tick` / `gdsm order decision` info logs and a `gdsm market decision` debug log trace every decision to its observation | The paper loop took ~209 s for 191 markets with one request at a time, so books were minutes old by the end of the pass and 24 of 32 stale cancels hit books the venue showed current. Gamma bodies of 1–4.5 MB timed out at 20 s, reported as "error decoding response body", and one failed page ended the walk while the scan still read `completed`. A print stamped in the placement second could fill an order placed after it |
| 2026-12-09 | A quiet book the venue confirmed current within 15 s (uncached `/book` `Date` on both legs, not older than the last book change) keeps its resting bids and still matches later SELL prints. It places no new bids, does no reprices and doesn't count toward `Halted`. A book with no such evidence is stale exactly as before | 69% of effective cancels were quiet-market stale cancels. Each one cancelled and reposted a bid on a book that hadn't changed, losing queue position and creating churn without reducing risk |
| 2026-12-09 | The paper tick's step clock is read after the per-market book and print reads finish (`CollectedSnaps::collected_at`), not before them. Placement `placed_ts`, cancel effective times and the 15-second book age all use it. The 15-second boundary is unchanged. The selection scan still reads its clock before collection (see §10) | Journal commits trailed placements by a median 20 s (p90 29 s). A cancel became effective before the engine had decided it, so a live 0.33 bid rejected a 0.30 print that arrived inside that gap (one missed 55-share fill in four hours). Prints from before a real placement could count as fills |
| 2026-12-08 | A stale book cancels and skips quotes on that market only. `Halted` is reserved for a tick where every book is unusable, and for the daily-loss stop. A saved halt does not skip a new candidate's own book. Each candidate decision stores book age, freshness, pair cost, edge, depth, and the reason | One venue book older than 15 seconds set `Halted` and `step` returned before `quote` for every market. `consider_market` also skipped new listings while that flag was saved |
| 2026-12-08 | Removing one market cancels only that market's resting orders, pending replaces, and reprice keys. `save_locked` rejects a state whose cash identity does not hold. Strategy stop still releases the whole book | Continuous discovery calls market removal while other markets still have open paper orders, and the cash identity was checked only by `debug_assert` |
| 2026-12-08 | The user removal path uses the per-market release. Repeating it after the market is gone is a no-op. A reserved-cash repair that would break identity is discarded instead of asserted | The user path still cancelled every resting order on the strategy, and a corrupt reserved balance panicked the debug load path |
| 2026-12-08 | Worker discovery admits a market as soon as that market passes the existing entry checks, then the paper tick attempts the first leg. Three admitted markets are a persisted milestone, not a wait | Admission ran only after the catalog scan and the ranked batch, so the first qualifying market waited on the rest of the catalog and on a three-market launch gate |
| 2026-12-08 | Gamma tag discovery pages `/events` at 50 rows until a short page. Apply-time revalidation uses the wall clock for the existing 15-second book-stale check | The scan stopped after the first 40 events per tag, and `revalidate_snap` passed `book_ts` as `now`, so a stale book did not fail freshness at admission |
| 2026-12-08 | The paper tick stores the older CLOB `/book` `timestamp` as `book_ts`. A missing, unusable, or far-future clock sets `data_ok` false. The tick time is not used as the book clock | `build_snap` stamped `book_ts = now`, so a stale venue book looked fresh and could pass the 15-second stale hold |
| 2026-12-08 | Adaptive HOLD does not call `quote()`. A stale or invalid book still halts before any fill, and the hold reason is stored on `last_residual` without pricing the book. `expected_pair_profit` is recomputed from the same ask all-in as `estimated_pair_cost`, including a loss. Decision VWAP and the post-only limit stay different prices | Integration through `gdsm::step`: HOLD posted a capped second-leg bid, a stale book left no decision, and pair profit stayed at the pre-adaptive capped-bid figure |
| 2026-12-07 | `adaptive_unpaired` defaults to false. When a strategy sets it, `sim_mode` selects thresholds for an unpaired first leg: sell, buy the second leg, or hold. Optimistic takes a 4% / $0.50 profit and can exit a 35% loss inside 14 days. Conservative waits for 12% / $2 and a 55% loss inside 3 days. Pair ceiling and minimum edge are unchanged. Age alone never trades. A stale book holds. Decisions, including holds, stay on `last_residual` | An unpaired first leg had no economic choice between selling, completing, and holding once the second-leg window was only a review timer |
| 2026-12-07 | `selection_max_candidates` defaults to 25 (cap 120). `admit_first_leg_on_partial_tape` defaults to false. When a strategy sets it, a partial-tape first leg with a Good score and an executable own book can be admitted. Absent tape, failed liquidity, and the pair ceiling stay in force | A 10-hour paper run analyzed 25 of ~766 listings and skipped first-leg scores of 67–73 because partial tape capped them to Moderate |
| 2026-12-07 | Passive first-leg entry is the `paper_10k` default. The opposite leg does not have to be cheap. Opening horizon is 7 days. Second-leg bids run for 30 days from the first fill; 14 days is a review flag only. 48 hours no longer ends acquisition. After 30 days, `ResidualReview` cancels bids and may rest a post-only ask at or above cost. At-touch paper fills wait until traded size exceeds `queue_ahead`. `max_order_age_secs` stays 0 | te0n2 forensic audit: the profitable mechanic is a cheap maker leg, then a passive second leg over days, not a pair that is already offered |
| 2026-12-07 | Event/Halted cancel only the markets that jumped or lost their book, and those cancels plus strategy stop persist a non-empty `cancellation_reason`. Operator performance reads persisted marks, so an empty API book list no longer forces `marks_unavailable` | Production paper hour: portfolio `marks_unavailable` while quotes were live, regime flips cancelled every resting bid, and `cancellation_reason` stayed null |
| 2026-12-06 | Hybrid decision tree with explicit reason codes (`hybrid_simultaneous_feasible` / `hybrid_fallback_first_leg_allowed` / `..._second_leg_economics_failed` / `..._liquidity_failed` / `..._exposure_limit` / `..._residual_risk_failed`); clip-aware executable-liquidity gate in `assess_second_leg_completion`; `selection::execution::assess_execution_suitability` + `execution_not_qualified` auto-add gate; `StepReport::funnel` counters and execution/quality funnel in `gdsm_selection_runs.stats` | Production audit 2026-12-06: six admitted heavily skewed markets, zero fills. Quality tiers (Excellent/Good) were being treated as execution suitability; a first leg could be opened without a completable second leg |
| 2026-12-06 | Resume fidelity: absolute step indexing for cursor-positioned streams, look-ahead rewind in history/cursor checkpoints, fan-in cursor advancement by segment sha, gap/integrity counters carried in `Resume`, cursor-positioned-when-fingerprint-matches worker rule; frontend `next build` CI workflow | Interrupted-and-resumed replay diverged from continuous replay (lost fills) and reused audit step indices |
| 2026-12-06 | Historical Replay reliability audit: fingerprint-based launch idempotency with DB unique index (`0068`), independent lease heartbeat thread, cancellation across scan/preparation, catalog-first metrics proof (`tape_scan_probe`), health model (`active`/`slow_but_healthy`/`stalled`/`worker_lost`), accurate progress counters, frontend double-submit + timeout reconciliation | `0 / ?` progress, full pre-scan, duplicate active runs, false stalled detection, stop ignored during preparation |
| 2026-12-05 | Residual policy engine (`WAIT_FOR_SECOND_LEG` / `CONTROLLED_UNWIND` / `MANUAL_REVIEW`); timeout is not liquidation; meaningful reprice + hysteresis; keep economic second-leg bids when post-only target is missing; second-leg size cap vs unpaired inventory; execution-readiness diagnostics; bid-side marks; second-leg timing fix | Production audit 2026-12-05: unpaired Netanyahu residual, 147 cancels, `no_post_only_price` churn, `unwind_enabled=false` capital trap |
| 2026-12-04 | Per-market inventory lifecycle, paper sell simulation, first-leg feasibility gate, timeout → `ManualResidual`/`UnwindRequired` (not portfolio `ReduceOnly`), stale unfillable second-leg hold; `unwind_*` gated off by default | One-sided traps and hourly cap churn on strategy `68a1681a` pattern |
| 2026-12-04 | Pre-CLOB shortlist ranks Gamma metadata and rotates coverage; admitted markets no longer fill the new-admission batch | Lexicographic `condition_id` + `take(25)` analyzed only the lowest ids (~25 of ~766) |
| 2026-12-06 | Hybrid first-leg fallback: when the simultaneous pair is economic but `assess_simultaneous_entry` fails, Hybrid records `HYBRID_FIRST_LEG_FALLBACK` and reuses the safeguarded first-leg-only path instead of returning `REJECT_QUOTE_SECOND_LEG_INFEASIBLE`; Simultaneous/Asymmetric/Sequential unchanged, defaults untouched | Production audit: four admitted markets never reached the first-leg path |
| 2026-12-03 | Hybrid one-sided quoting uses inventory average + `max_second_leg_price`; reprice window expires without a successful replace; event mass-cancel drops pending replaces; unified `pair_ok` on place/reprice/replace | Production Hybrid simultaneous bids ignored filled-leg average (`geopolitical-gdsm-paper-10k`) |
| 2026-12-05 | Resolve release source SHA, strict Postgres health, PR dedupe, publish gate semantic tests | git_ref/detector alignment; empty Docker health readiness edge |
| 2026-12-05 | GDSM selection DB CI readiness contract, local commands, backend release gating via `backend-image.yml` | Postgres init race on GHA; publish was not gated on GDSM DB tests |
| 2025-11-30 | Initial skill from codebase survey (`0048`/`0049`, engine, store, runtime, worker, user/admin UI) | Establish agent source of truth for GDSM |

### Event capacity, required routes, and safe universe removal (2026-12-15)

- The technical hard maximum is 200 and applies to admission in event and legacy execution, including manual and worker admission. A strategy-specific `technical_max_markets` may lower the cap. `max_concurrent_markets=0` disables only that separate configured slot limit; it never disables the technical cap. Existing markets with positions or orders remain serviced even when they exceed soft/certified capacity.
- Technical overload is distinct from financial reduce-only. It pauses admission and new first-leg bids, freezes ordinary first-leg reprice/cancel cycles, and leaves pending first-leg replacements queued. Existing reservations and late-fill grace remain intact. Fills, safety cancels, second-leg completion and merge continue. The flag clears after the event step; the controller owns overload recovery.
- API and worker market removal use the same check under the strategy row lock. Removal is refused while any inventory/merge obligation, live/cancel-pending order, pending replacement or unreleased reservation exists. Removal never liquidates inventory.
- Event execution rebuilds event-group membership on each scoped step from the locked universe and persisted metadata for outstanding routes. Each strategy save retains the last listed tokens and event group for markets with inventory, live orders, pending replacements or reserves. Restarted workers route these obligations even if their Universe entries are missing. A strategy with an orphan obligation blocks automatic admission and new first legs until the Universe is repaired. If durable metadata is missing, the worker logs an error and preserves the obligation for operator recovery. Scoped execution preserves unexplained reserves for reconciliation.

### Pair-relative entry and Balanced Adaptive profiles (2026-12-16)

Code: `backend/src/gdsm/pair_entry.rs`, `backend/src/gdsm/profiles.rs`; scenarios `backend/src/gdsm/balanced_adaptive_scenarios.rs`. Everything is opt-in: a stored config without the new keys serialises and behaves as before (the new keys are omitted from JSON when default, so replay fingerprints of `paper_10k` do not change).

- **First-leg choice.** `economics` evaluates each leg with its own passive price (`first_leg_target`), second-leg cap, expected completion price `min(cap, opposite best bid)`, pair edge, and a `quality` factor: `readiness × completion_fill × (1 + entry_fill) / 2 × spread × horizon × calm`. `fill` is `(order shares + sell prints seen) / (that + displayed bid size at or above the price)` from one snapshot; `readiness` is 1 when the cap is at or above the opposite bid; `horizon` is time to resolution over `second_leg_window_secs`; `calm` falls with `volatility / max_volatility`. `quality` is an uncalibrated ordinal proxy, **not a probability of completion**; never report it as one. A tie goes to the lower first-leg price. Neither leg is preferred as such; the expensive leg is not forced.
- **Where the choice applies.** In Hybrid a pair whose two asks already fit the ceiling is still quoted on both legs (simultaneous entry); the choice and the preferred range apply to the first-leg-only path, which is the usual one.
- **Quote modes.** `best_bid` enters only where the two best bids already sum within the pair ceiling (with `first_leg_completion_gap_ticks = 0`); it does not walk below the touch. The legacy walk and `bid_minus_*` rest below the touch and fill only when the price comes down. `bid_plus_one` has no displayed queue, so the conservative fill model accepts only prints strictly below its limit (`REJECT_FILL_QUEUE_UNKNOWN` at the limit); a resting improved bid is kept, not chased (`keep_own_improvement`).
- **Sizing.** Pair sizing buys the same number of shares at any first-leg price, so the worst-case completion (`shares × max_second_leg_price`) always fits the pair budget. The dollar clip bought `clip / price` shares (800 at 0.05) and then needed a completion far above one clip.
- **Second leg.** One live buy per leg per market still holds (`live_leg_count`), including `CancelPending`; a replacement never exceeds what is unpaired when it is placed. Post-only and `max_second_leg_price` are unchanged. Hold-first still bids the touch only when it is at or below the cap.
- **Completion reserve.** `completion_need` sums, per market, the larger of its two legs: unpaired shares at `max_second_leg_price(average)` plus live first-leg buys at `max_second_leg_price(limit)`, less the reserve of live buys on the opposite leg (their cash is already out of `available`). Two bids of one paired entry are one obligation.
- **Profiles.** `profile_config(profile, bankroll)` builds on `paper_strategy_defaults`: `economics` + `best_bid`, pair sizing, full-remainder second leg, completion reserve 100 / 50 / 25 %, exposure percentages raised for small bankrolls so one pair budget fits every unpaired cap, `max_concurrent_markets` derived from the unpaired cap and `max_deployed_usd` (never a fixed 20, at most 200). `with_first_leg_variant` switches Control / Balanced / Mid-range. The numbers are starting values for a paper experiment, not calibrated optima, and are never applied to a stored strategy automatically.
- **Diagnostics.** `stats.refusals` no longer has `insufficient_capital`: free cash (`insufficient_cash`) and the configured deployment limit (`deployed_limit`) are separate; exposure caps are `exposure_limit`. A generic `REJECT` is bucketed by the check that failed (a passed check could name the bucket before).
- Report: `reports/validation/GDSM-BALANCED-ADAPTIVE-IMPLEMENTATION.md` (git-ignored).
