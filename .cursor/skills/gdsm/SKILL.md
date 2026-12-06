---
name: gdsm
description: >-
  Technical specification for GDSM (Geopolitical Dual-Sided + Merge) in POM Market.
  Use before changing backend/gdsm, GDSM API routes, worker paper loop, GDSM UI,
  historical GDSM backtests, or GDSM tests.
---

# GDSM — Geopolitical Dual-Sided + Merge

**Status:** Paper execution only. No live CLOB orders are placed from `backend/src/gdsm/`.

**Code map**

| Area | Path |
|------|------|
| Engine (pure logic) | `backend/src/gdsm/engine.rs` |
| Residual policy / decision engine | `backend/src/gdsm/residual.rs` |
| Execution reprice / cancel class | `backend/src/gdsm/execution.rs` |
| Execution readiness | `backend/src/gdsm/readiness.rs` |
| Analytics / marks | `backend/src/gdsm/analytics.rs` |
| Paper runtime | `backend/src/gdsm/runtime.rs` |
| Persistence | `backend/src/gdsm/store.rs` |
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
| 1. Create | Draft strategy, default config (`paper_10k()` unless overridden), empty universe | `POST /api/v1/gdsm` → `store::create_strategy` → `gdsm_strategies` |
| 2. Configure | Name, `quote_mode`, `sim_mode`, `GdsmConfig` JSON | `PATCH /api/v1/gdsm/{id}` → `patch_strategy` |
| 3. Add markets | User or scan picks markets; metadata screened | `POST /api/v1/gdsm/{id}/markets` → `add_market` + `screen_meta`; stored in `engine_state.universe` |
| 3b. Auto admission | Automatic mode only while `running` | Worker `tick_selection` → scan → `plan_lifecycle` → `add_market_worker` |
| 4. Start | Status `running` | `POST /api/v1/gdsm/{id}/start` → `set_status` (manual requires universe; automatic allows empty + immediate scan) |
| 5. Worker tick | For each running id | `tick_running` → `collect_snaps` → `store::apply_snaps` |
| 6. Regime | Quiet / Trending / Event / ReduceOnly / Halted | `detect_regime` in `engine.rs` |
| 7. Screen | Per-snapshot liquidity, spread, depth, staleness | `screen_market` |
| 8. Quote | Reprice or place resting bids per `QuoteMode` | `quote` → `manage_resting_leg` → `place_leg` |
| 9. Fills | Match prints to resting orders | `apply_trades` (conservative/optimistic) |
| 10. Merge | Auto on each step after fills | `merge_ready` → `merge_market` |
| 11. Persist | Project capital columns + full `engine_state` | `save_locked`; journal rows for fills/merges/steps |
| 12. Stop | Cancel resting orders | `POST .../stop` → `release_orders` |
| 12b. Delete | Soft-delete (archive) paper strategy | `DELETE /api/v1/gdsm/{id}` → `delete_strategy` (paper only; stops + `release_orders` for this strategy only + clears pending repricing + idles selection scan flags; sets `deleted_at`; **preserves** invested capital, inventory, fills, merges, journal). Active list hides row; `GET /api/v1/gdsm/archived` and `GET /api/v1/gdsm/archived/{id}` serve read-only archived detail. |
| 13. UI | Poll detail | `GET /api/v1/gdsm/{id}` includes `strategy` + `journal` (last 200) + `diagnostics` (lifecycle, residual evaluation, mid vs executable marks). Archived strategies use `?archived=1` on the GDSM detail page and the archived list API. |

**Partial fills:** `OrderStatus::Partial` / `Filled`; inventory updated only on accepted fills.

**Errors / retries:** A failed tick for one strategy logs and continues (`tick_running` loop). Book fetch failures skip that market for the tick (`SnapMiss`), no synthetic fills.

**DB status values:** `draft`, `running`, `stopped`, `halted` (CHECK in `0048_gdsm.sql`). **Note:** `halted` is in schema; current Rust paths primarily set `draft` / `running` / `stopped` — **no automatic write of `halted` found in `backend/src/gdsm/*`.**

**Paper start/stop guards (`store::set_status`):** manual mode rejects empty universe (`No markets selected. Add markets before starting.`). Automatic mode allows empty universe and resets `selection_lifecycle.last_scan_at` so the worker runs a scan on the next selection tick. Start/stop are idempotent. UI busy state uses `Starting…` / `Stopping…`.

**Selection mode** (`GdsmConfig.selection_mode`): `manual` (default), `assisted` (metadata only today), `automatic` (worker scans on interval + admission). Status API: `GET /api/v1/gdsm/{id}/selection`. Surface labels include `Running — Discovering markets` when automatic, running, and universe empty.

**Pre-CLOB shortlist** (`selection/rank.rs`, called from `run_strategy_selection_scan`): listings are ranked with Gamma fields already on the scan payload (`liquidity` / `liquidityNum`, `volume24hr` with fallbacks, optional `spread`, `acceptingOrders` / `enableOrderBook`, horizon fit inside the configured window). `condition_id` is only a tie-break. Markets already in the universe do not take a new-admission slot while undiscovered listings still fill `max_candidates` (default 25, hard cap 50). Spare slots re-check admitted markets. `tick_running` still re-evaluates the full universe on every paper tick. About three fifths of the batch is a stable quality head; about two fifths rotates every `CANDIDATE_COVERAGE_WINDOW_SECS` (900s, the default scan interval). The same window repeats the same batch. CLOB volume stays at `max_candidates` markets (two books and one tape each). Admission is unchanged: Good or Excellent, `dual_confirmed` tape, `pair_ok`, and the existing universe risk checks.

**Gamma discovery limits** (`runtime::scan_gamma_detail`): no pagination. Tag scans call `GET /events?closed=false&limit=40&tag_slug={geopolitics|politics|elections}` (elections only when `include_elections`). Nested `markets` arrays are flattened; duplicates dedupe by `condition_id`. When `all_binary` is true, an extra `GET /markets?closed=false&active=true&limit=100` runs. Markets outside those pages, other tags, closed-only listings, failed HTTP pages, and rows failing `listed_from_gamma` / `screen_meta` never enter `GammaScan.listed`. This is **not** the full Polymarket catalog; it is a bounded geopolitics-oriented feed. **Selection verdict:** pre-CLOB ranking fix **PASS**; catalog coverage **PARTIAL** until pagination or broader discovery is product-approved.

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
| `min_clip_usd` / `max_clip_usd` | USD | `15` / `40` | `place_leg` |
| `max_pair_cost` | USD (all-in pair) | `0.98` | `pair_ok`, merge |
| `min_net_edge` | USD | `0.01` | `pair_ok` |
| `fee_bps` | bps | `0` | Fees on fills |
| `capital_cost_bps` | bps | `0` | Friction in `pair_ok` |
| `merge_fee_per_share` | USD | `0` | Merge collateral |
| `max_unpaired_per_market_usd` | USD | `2000` | `place_leg`, skew |
| `max_unpaired_total_usd` | USD | `3000` | `place_leg`, `detect_regime` → ReduceOnly |
| `max_event_group_unpaired_usd` | USD | `3000` | `place_leg` |
| `horizon_min_days` / `horizon_max_days` | days | `7` / `90` | `screen_meta` (end_ts) |
| `min_liquidity_usd` | USD | `500` | `screen_market` |
| `min_depth_usd` | USD | `50` | `screen_market` (book depth) |
| `max_spread` | price | `0.06` | `screen_market` |
| `max_volatility` | price | `0.08` | `screen_market`, regime |
| `include_elections` | bool | `false` | `screen_meta` tag filter |
| `allowlist` / `blocklist` | condition ids | `[]` | `screen_meta` |
| `second_leg_timeout_secs` | seconds | `172800` (48h) | Per-market residual policy transition; **not** portfolio `ReduceOnly` and **not** automatic liquidation |
| `residual_policy` | enum | `wait_for_second_leg` (`paper_10k`); **serde default `manual_review`** | Existing stored configs without the field stay ManualReview. New paper strategies wait for an economic second leg after timeout. |
| `unwind_enabled` | bool | `false` | Paper unwind asks only when policy is ControlledUnwind **and** `unwind_max_loss_usd > 0` |
| `unwind_max_loss_usd` | USD | `0` | Max loss budget per unwind; owner must set explicitly — no default loss-taking |
| `unwind_max_fraction` | ratio | `1` | Cap on unpaired shares sold in one unwind clip |
| `min_meaningful_improve_ticks` | ticks | `2` (`paper_10k`); serde default `1` | Execution-efficiency reprice threshold |
| `reprice_hysteresis_ticks` | ticks | `1` (`paper_10k`); serde default `0` | Oscillation guard |
| `book_stale_secs` | seconds | `15` | `screen_market` |
| `cancel_delay_secs` | seconds | `2` | `cancel_all` / `apply_cancels` |
| `event_jump` | price | `0.08` | `detect_regime` Event |
| `trend_volatility` | price | `0.04` | Trending regime |
| `categories` | tag strings | geopolitics-related list | `screen_meta` unless `all_binary` |
| `all_binary` | bool | `false` | Scanner / meta screen skips category requirement |
| `max_open_orders` | count; `0` = no cap | `40` | `place_leg` |
| `max_concurrent_markets` | count; `0` = no cap | `20` | `place_leg` |
| `max_daily_loss_usd` | USD; `0` = off | `500` | `daily_loss_hit` cancels quoting |
| `min_reprice_ticks` | ticks | `1` | `manage_resting_leg` HOLD vs REPLACE |
| `reprice_cooldown_secs` | seconds | `30` | same |
| `max_reprices_per_market` | count / rolling 3600s window | `12` | `manage_resting_leg`; window expires even without a successful replace |
| `max_order_age_secs` | seconds | `3600` | stale resting cancel |

**Resting repricing (paper):** each quote step calls `reprice_resting_for_market` before new bids. REPLACE requires a **meaningful** tick improvement (`min_reprice_ticks` and `min_meaningful_improve_ticks`) plus hysteresis. REPLACE schedules `CancelPending`, queues `pending_replaces` (`target_shares`, `replaces_order_id`), and only places after `apply_cancels`. A missing post-only target on an **inventory-capped second leg** does **not** cancel a still-economic resting bid. Per tick: `apply_trades` → `apply_cancels` → `apply_pending_replaces`. Stats `cancelled` increment on `CANCEL_ORDER_EFFECTIVE` only; `cancel_reasons` classifies risk vs economics vs execution-efficiency. Event/halt/daily-loss `cancel_all` clears `pending_replaces` but does **not** reset `reprice_trackers`.

**Quote modes** (`QuoteMode`): `simultaneous`, `asymmetric`, `sequential`, `hybrid` (migration `0049` added `sequential`). Asymmetric and sequential share one-leg-then-other logic; hybrid quotes both legs only when the simultaneous book pair is economic **and inventory is balanced** (no unpaired excess on either leg). With YES-only or NO-only inventory, or **partial imbalance** (e.g. YES 100 / NO 80), Hybrid switches to inventory-aware quoting on the deficit leg only: `max_second_leg_price = max_pair_cost - avg_filled_other - min_net_edge` (tightened for friction), candidate `min(post_only_bid, cap)`, never using a live other-leg bid as a stand-in for fill average. If the capped price is not a valid post-only bid, Hybrid waits. `place_leg_internal` and pending replaces re-check `pair_ok` against inventory average so fill, reprice, event restore, and worker restart cannot bypass the cap. Fill rejection via `pair_price_breaks` stays strict. Selection still uses book `resting_pair_economics` (unchanged thresholds).

**Hybrid first-leg fallback** (`quote` → `record_hybrid_first_leg_fallback`): when the pair is economic (`pair_ok` on the tick-rounded bids) but `assess_simultaneous_entry` refuses it (either completion arm above `max_second_leg_price`), Hybrid records the simultaneous rejection as its own structured decision (`HYBRID_FIRST_LEG_FALLBACK`, with `simultaneous_entry` code/detail, the cheapest leg by best bid, its quote price and the second-leg cap) and then **falls through to the existing first-leg-only path** instead of returning `REJECT_QUOTE_SECOND_LEG_INFEASIBLE`. It is not an unconditional order: `place_leg_internal` still applies phase, `pair_ok` vs inventory average, max open orders/concurrent markets, reduce-only, clip/capital, `max_unpaired_per_market_usd`, `max_unpaired_total_usd`, event-group cap and — for an opening first leg — `assess_second_leg_completion`. So the fallback places the cheap leg only when its own completion is feasible, and otherwise rejects with the gate's precise code (`opposite_ask_above_cap`, `no_second_leg_cap`, ...). `QuoteMode::Simultaneous` keeps the immediate rejection; Asymmetric/Sequential were already one-leg paths and are unchanged.

**Sim modes** (`SimMode`): `conservative` (ignores ambiguous/limit prints unless rules allow), `optimistic` (queue estimate at limit).

UI editable limits: see form in `apps/user/src/app/gdsm/[id]/page.tsx` (subset of fields). **Known discrepancy:** the Limits form calls shared `act()` with **HTTP POST**, while API registers **`PATCH`** on `/api/v1/gdsm/{id}`. Save limits may fail until method is PATCH (other pages use `method: "PATCH"` correctly).

---

## 4. Business rules and invariants

| Rule | Code evidence | Gap / risk |
|------|---------------|------------|
| Paired size = `min(YES, NO)` | `Inventory::paired()` | — |
| Merge at most current paired shares | `merge_market` uses `inv.paired()` | — |
| Merge idempotency | Key `merge:{condition}:{next_merged}` in `merge_keys`; test `merge_is_idempotent` | Re-processing same engine state without keys could duplicate (persistence relies on serialized `merge_keys`) |
| No merge if pair economics fail | `pair_ok(cfg, yes_avg, no_avg)` | Uses **average** costs, not marginal |
| One-sided Hybrid second-leg cap | `max_second_leg_price` + `adjust_bid_for_inventory` | Live other-leg resting bid is not used as inventory cost |
| Placement/reprice pair check | `placement_pair_economics_ok` in `place_leg_internal` and `apply_pending_replaces` | — |
| First-leg second-leg feasibility | `feasibility::assess_second_leg_completion` / `assess_simultaneous_entry` / `assess_first_leg_only_entry` in `place_leg_internal` and the Hybrid quote path | Post-only + `max_second_leg_price` + opposite depth **and** executable ask depth for the actual clip; no fill-probability model |
| Hybrid decision tree | `engine::hybrid_first_leg_fallback` → `feasibility::assess_first_leg_only_entry` | Codes `hybrid_simultaneous_feasible`, `hybrid_fallback_first_leg_allowed`, `hybrid_fallback_second_leg_economics_failed`, `hybrid_fallback_liquidity_failed`, `hybrid_fallback_exposure_limit`, `hybrid_fallback_residual_risk_failed`. The fallback is **gated, never automatic** |
| Market quality vs execution suitability | `selection::execution::assess_execution_suitability`; `selection::lifecycle::auto_add_eligible` requires `execution_qualified` | Tier/score/tape answer "is the market good"; execution qualification answers "can a pair be completed". Auto-add skip reason `execution_not_qualified` |
| Per-market inventory phase | `InventoryPhase` on `Inventory`; `inventory_lifecycle::sync_inventory_phases` | Survives in `engine_state` JSON (no new migration). New variants: `FirstLegPending`, `SecondLegPending`, `ResidualWaiting`, `ResidualClosed`, `MergePending`, `Merged`. Existing JSON names (`manual_residual`, `unwind_required`, …) still deserialize. |
| Residual policy | `residual::evaluate` + `residual_policy` | Timeout changes policy, never auto-liquidates. Controlled unwind uses executable bid VWAP, fees, max loss, and partial clips. Admission-screen failures do **not** skip residual/unwind quoting when inventory already exists. |
| Paper sell / unwind | `apply_sell_print`; `quote_unwind` | Buy-aggressor through resting ask; **no** LIVE sells |
| Second-leg timing | `Inventory.first_fill_ts` / `opposite_leg_first_fill_ts`; `stats.second_leg_secs` | Records first opposite-leg fill even when first-leg inventory already existed |
| Marks | `analytics::mark_inventory` | Mid, executable bid-side, unwind-after-fees; unavailable when books missing — never fabricate PnL |
| Stale second-leg churn | `hold_stale_unfillable_second_leg` in `manage_resting_leg` | Skips `REPRICE_STALE` when ask is above cap and bid is already capped |
| Limits before each new order | `place_leg` checks unpaired, group, deploy, cash | — |
| Partial fills update orders + capital | `apply_trades` | — |
| Fill idempotency (per tick) | `fill_keys` + per-print `seen` set `{print.id}:{order.id}` | Journal uses `ON CONFLICT DO NOTHING` on `idempotency_key` |
| Paper: no exchange orders | `mod.rs` crate docs; runtime only reads books/tape | **Guaranteed** for current code path |
| Capital identity | `debug_assert!(state.capital.identity_ok())` after `step` | Debug builds only |
| One strategy tick failure isolated | `tick_running` per-id try | — |
| Stop/remove cancels **all** resting GDSM orders for that strategy | `release_orders` on stop / remove market | Does not affect other strategies |
| Neg-risk / non-binary excluded | `screen_meta` | — |

**Regime `Halted`:** Detected in engine; cancels orders. **DB status `halted`** is not wired from engine regime in current store layer.

**Settle:** `engine::settle` exists for resolution payout simulation; not part of routine worker tick (backtest/historical paths may use related flows — verify call sites before changing).

---

### Economic decision model (Hybrid entry + selection)

**Simultaneous entry (branch A)** — both legs may be quoted only when
`pair_ok(cfg, yes_bid, no_bid)` (all-in ≤ `max_pair_cost` and `1 - all_in ≥ min_net_edge`,
including `friction` = fee on gross + capital cost + merge fee) **and**
`assess_simultaneous_entry` passes, i.e. each direction can complete the opposite leg
post-only at or below `max_second_leg_price(cfg, filled_limit)` with executable ask depth for
the clip.

**First-leg-only entry (branch B)** — permitted only when all of:
1. `assess_second_leg_completion` passes for the *cheapest* leg (post-only, ask ≤ cap,
   `pair_ok` at the capped economic bid, opposite bid depth ≥ `min_depth_usd`, and ask depth
   inside the cap ≥ clip shares);
2. projected unpaired (`market + pending + clip`) ≤ `max_unpaired_per_market_usd` **and**
   book-wide projected unpaired ≤ `max_unpaired_total_usd`;
3. the market phase does not block a new first leg and `end_ts - now > second_leg_timeout_secs`.
Otherwise the quote is refused with an explicit `hybrid_fallback_*` code (branch C).

**Second-leg cap** — `max_second_leg_price(cfg, avg_filled) = min(user_cap, pair_cap)` where
`user_cap = max_pair_cost - avg_filled - min_net_edge` and
`pair_cap = (min(max_pair_cost, 1 - min_net_edge) - const_friction) / (1 + fee_bps/1e4) - avg_filled`.
It uses the filled-leg **average cost**, never a live resting bid, and it is recomputed on every
reprice.

**Residual exposure bound** — unpaired cost per market / book / event group is capped by
`max_unpaired_*_usd`; timeout switches `residual_policy` (never auto-liquidation) and
`residual::evaluate` owns unwind sizing (executable bid VWAP, fee, max loss, partial clips).

## 5. Data architecture



### Tables (GDSM live paper)

- **`gdsm_strategies`** — one row per strategy; `config` + `engine_state` (JSON `Persisted`: `{ engine: EngineState, universe: ListedMarket[] }`); denormalized USD columns from `engine.capital`.
- **`gdsm_journal`** — append-only audit: `kind` (`fill`, `merge`, `step`), unique `idempotency_key`, `payload` jsonb.

### Related (not GDSM ledger)

- **`users`**, **`trading_accounts`** — ownership and paper account gate.
- **`historical_backtest_runs`** (`0050_historical_backtest.sql`) — archive backtests calling `run_gdsm`; independent of `gdsm_strategies`.

### Engine state (inside `engine_state`)

- `markets: BTreeMap<condition_id, Inventory>` — yes/no shares, costs, `merged_shares`, `unpaired_since`.
- `orders`, `fills`, `merges`, `capital`, `regime`, `stats`, dedup sets `fill_keys`, `merge_keys`, `settle_keys`.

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
| GET | `/api/v1/gdsm/profile` | default `paper_10k()` config |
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
| Pre-CLOB shortlist | Quality head plus a 900s rotating slice, still capped at `max_candidates` (default 25). Markets outside that batch are not CLOB-analyzed on that scan. Gamma liquidity is a proxy, not book depth. Full-universe book refresh stays on the paper tick. |
| Historical backtest | Separate table/runner; shares `gdsm::step` only |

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

## Change Log

| Date | Change | Reason |
|------|--------|--------|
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