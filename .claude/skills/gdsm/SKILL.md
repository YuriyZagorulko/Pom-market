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

**Pre-CLOB shortlist** (`selection/rank.rs`, called from `run_strategy_selection_scan`): listings are ranked with Gamma fields already on the scan payload (`liquidity` / `liquidityNum`, `volume24hr` with fallbacks, optional `spread`, `acceptingOrders` / `enableOrderBook`, horizon fit inside the configured window). `condition_id` is only a tie-break. Markets already in the universe do not take a new-admission slot while undiscovered listings still fill `selection_max_candidates` (default 25, hard cap 120). A stored config that omits the field stays at 25. Spare slots re-check admitted markets. `tick_running` still re-evaluates the full universe on every paper tick. About three fifths of the batch is a stable quality head; about two fifths rotates every `CANDIDATE_COVERAGE_WINDOW_SECS` (900s, the default scan interval). The same window repeats the same batch. CLOB volume stays at `max_candidates` markets (two books and one tape each). Default admission is unchanged: Good or Excellent, `dual_confirmed` tape, `pair_ok`, and the existing universe risk checks. `admit_first_leg_on_partial_tape` (default false) may admit a passive first leg when the tape is partial, the score meets Good, and that leg's own book is executable. Absent tape and failed executable liquidity stay out. A first-leg admission is not a completed pair.

**Gamma discovery** (`runtime::scan_gamma_detail`): tag scans page `GET /events?closed=false&limit=50&offset={n}&tag_slug={geopolitics|politics|elections}` until a short page (elections only when `include_elections`). Gamma returns HTTP 406 for `limit=100` on `/events`. Nested `markets` arrays are flattened; duplicates dedupe by `condition_id`. A repeated page id, a failed page, or 100 full pages sets `GammaScan.truncated` and stops that walk. When `all_binary` is true, `/markets?closed=false&active=true&limit=100&offset={n}` pages the same way. `screen_meta` still drops closed, neg-risk, non-binary, out-of-horizon, and out-of-category rows. Sports and other unselected categories stay out. The read-only scan API still deep-evaluates only the ranked `selection_max_candidates` batch (default 25, hard cap 120). The worker admission walk does not wait for that batch or for three markets. As each newly listed market is screened, it is checked against the existing book, edge, depth, tape, and capacity rules. A pass adds it and the paper tick attempts the first leg before later pages are fetched. `selection_auto_max_adds_per_scan` and `max_concurrent_markets` still cap how many are added. Three admitted markets set `selection_lifecycle.initial_three_complete` and discovery continues.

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
| `second_leg_timeout_secs` | seconds | `172800` (48h) | Legacy close-gate for ask-completion entry, and the timeout for non-`wait_for_second_leg` policies. It does **not** cancel a second-leg bid and does **not** liquidate |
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
| `max_order_age_secs` | seconds | `0` (no age cancel) | stale resting cancel only when set above 0. Do not restore a 1-hour default |
| `first_leg_passive_entry` | bool | `true` on `paper_10k`; serde default `false` | A new first leg does not require the opposite outcome to be cheap now. Stored configs that omit the field stay on the legacy ask gate |
| `first_leg_horizon_secs` | seconds | `604800` (7 days) | Life the market must have left before a new passive first leg. Not an order lifetime |
| `second_leg_review_secs` | seconds | `1209600` (14 days) | Sets `Inventory.capital_review`. Does not cancel or sell |
| `second_leg_window_secs` | seconds | `2592000` (30 days) | From the first fill. Then `ResidualReview`: cancel resting bids, optional post-only ask at or above cost, no market sell. An already matched pair still merges |

**Resting repricing (paper):** each quote step calls `reprice_resting_for_market` before new bids. REPLACE requires a **meaningful** tick improvement (`min_reprice_ticks` and `min_meaningful_improve_ticks`) plus hysteresis. REPLACE schedules `CancelPending`, queues `pending_replaces` (`target_shares`, `replaces_order_id`), and only places after `apply_cancels`. A missing post-only target on an **inventory-capped second leg** does **not** cancel a still-economic resting bid. Per tick: `apply_trades` → `apply_cancels` → `apply_pending_replaces`. Stats `cancelled` increment on `CANCEL_ORDER_EFFECTIVE` only; `cancel_reasons` classifies risk vs economics vs execution-efficiency. Event and Halted cancel resting bids only on the markets whose jump or book actually tripped the regime, and they record `cancel_meta` so the effective cancel has a non-empty `cancellation_reason`. Daily-loss still cancels the whole book. `cancel_all` clears `pending_replaces` for the markets it cancels and does **not** reset `reprice_trackers`. `release_orders` (strategy stop) sets `cancellation_reason` to `strategy_stop: resting paper orders released`.

**Quote modes** (`QuoteMode`): `simultaneous`, `asymmetric`, `sequential`, `hybrid` (migration `0049` added `sequential`). Asymmetric and sequential share one-leg-then-other logic; hybrid quotes both legs only when the simultaneous book pair is economic **and inventory is balanced** (no unpaired excess on either leg). With YES-only or NO-only inventory, or **partial imbalance** (e.g. YES 100 / NO 80), Hybrid switches to inventory-aware quoting on the deficit leg only: `max_second_leg_price = max_pair_cost - avg_filled_other - min_net_edge` (tightened for friction), candidate `min(post_only_bid, cap)`, never using a live other-leg bid as a stand-in for fill average. If the capped price is not a valid post-only bid, Hybrid waits. `place_leg_internal` and pending replaces re-check `pair_ok` against inventory average so fill, reprice, event restore, and worker restart cannot bypass the cap. Fill rejection via `pair_price_breaks` stays strict. Selection still uses book `resting_pair_economics` (unchanged thresholds).

**Hybrid first-leg fallback** (`quote` → `record_hybrid_first_leg_fallback`): when the pair is economic (`pair_ok` on the tick-rounded bids) but `assess_simultaneous_entry` refuses it (either completion arm above `max_second_leg_price`), Hybrid records the simultaneous rejection as its own structured decision (`HYBRID_FIRST_LEG_FALLBACK`, with `simultaneous_entry` code/detail, the cheapest leg by best bid, its quote price and the second-leg cap) and then **falls through to the existing first-leg-only path** instead of returning `REJECT_QUOTE_SECOND_LEG_INFEASIBLE`. It is not an unconditional order: `place_leg_internal` still applies phase, `pair_ok` vs inventory average, max open orders/concurrent markets, reduce-only, clip/capital, `max_unpaired_per_market_usd`, `max_unpaired_total_usd`, event-group cap and — for an opening first leg — `assess_second_leg_completion`. So the fallback places the cheap leg only when its own completion is feasible, and otherwise rejects with the gate's precise code (`opposite_ask_above_cap`, `no_second_leg_cap`, ...). `QuoteMode::Simultaneous` keeps the immediate rejection; Asymmetric/Sequential were already one-leg paths and are unchanged.

**Sim modes** (`SimMode`): `conservative` (ignores ambiguous/limit prints unless rules allow), `optimistic` (queue estimate at limit). These names are fill strictness, not a position-management style. `adaptive_unpaired` (default false) is the opt-in that reuses the same mode as a threshold profile for an unpaired first leg: every paper tick chooses sell, buy the second leg, or hold. Optimistic takes a smaller profit and can exit a broken book sooner. Conservative waits for a larger edge. Pair ceiling and minimum edge stay the configured `max_pair_cost` / `min_net_edge`. Time held is never by itself a reason to trade. Decisions, including holds, are stored on `Inventory.last_residual` and in `engine_state.residual_log`, which already persist in Postgres. A changed decision is also written to the step journal. Missing the field keeps the previous residual policy.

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
| Capital identity | `debug_assert!(state.capital.identity_ok())` after `step`; `save_locked` returns an error when the identity does not hold | A release build no longer persists a broken cash identity |
| One strategy tick failure isolated | `tick_running` per-id try | — |
| Strategy stop cancels every resting order for that strategy | `release_orders` | Does not affect other strategies |
| Removing one market cancels only that market | `release_orders_for_market` from the user `remove_market` path | Other markets' orders, pending replaces, and reserved cash stay. A short reserved balance or a broken cash identity changes nothing and the transaction rolls back. Automatic removal (`remove_market_worker`) still refuses a market that has live orders or unpaired inventory |
| Neg-risk / non-binary excluded | `screen_meta` | — |

**Regime `Halted` / `Event`:** `Halted` means every book on the tick is stale or invalid (`book_stale_secs`, still 15). One stale book cancels and skips quotes on that market only. The other markets are judged and quoted on their own books. A fresh book on a later tick restores that market without a worker restart. `Event` (a usable book jumped by at least `event_jump`) still pauses new quotes for that tick and cancels only the markets that jumped. Daily loss still cancels the whole book and pauses new quotes. A saved `Halted` regime does not skip fetching a new candidate's book. **DB status `halted`** is not wired from engine regime in the current store layer.

**Operator marks:** `operator_view` reports unrealized PnL from persisted `state.marks` written by `refresh_marks`. `marks_unavailable` is true when a share-bearing position has no complete stored mid or executable bid. An empty book list on the API read does not by itself force the flag. Invested, reserved, and exposure gates do not use that flag.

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
   `max_second_leg_price`, sits at or below the leg's own best bid, and that bid has
   `min_depth_usd`. The opposite ask and the opposite bid do **not** have to be inside the cap.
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
and matched shares still merge. `max_pair_cost` stays 0.98. Risk ceilings stay $2,000 / $3,000 / 20 markets.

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
- **`historical_backtest_runs`** (`0050_historical_backtest.sql`) — archive backtests calling `run_gdsm`; independent of `gdsm_strategies`. Those runs read the V1 `l2_capture` layout. V2 does not replay them. The V2 prototype (`prototype/capture-v2`) records coverage and refuses a strict GDSM decision when the book was not observed. It does not change `gdsm::step`, and a trade print is still not proof that a resting bid would have filled. `queue_ahead` remains an estimate from displayed size.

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
| Pre-CLOB shortlist | Quality head plus a 900s rotating slice. Batch size is `selection_max_candidates` (default 25, cap 120). Markets outside that batch are not CLOB-analyzed on that scan. Gamma liquidity is a proxy, not book depth. Full-universe book refresh stays on the paper tick. |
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