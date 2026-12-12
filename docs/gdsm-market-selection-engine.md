# GDSM Market Selection Engine (MSE) — Audit & Architecture

**Stage:** 2 implemented (evaluate + score + scan API). Stage 3 UI not started.  
**Default mode after rollout:** `manual` (current behavior). `automatic` disabled by config flag until explicit product sign-off.

---

## 1. Executive summary

Today GDSM discovers markets through **Gamma metadata scan** (`POST /api/v1/gdsm/scan`) and adds them manually. **Paper ticks** re-validate each universe market with **CLOB books + tape** via `screen_market` and apply **resting-bid economics** inside `quote` / `pair_ok`. There is **no ranking**, **no periodic discovery in the worker**, and **no assisted/automatic universe management**.

The Market Selection Engine (MSE) should be a **thin orchestration layer** on top of existing `gdsm` primitives:

| Layer | Reuse |
|-------|--------|
| Discovery | `scan_gamma_detail`, `listed_from_gamma`, `screen_meta` |
| Live assessment | `collect_snaps`, `screen_market_checks` |
| Economics | `post_only_bid`, `buy_on_tick`, `pair_ok`, `friction`, `place_leg` guards (read-only simulation) |
| Execution truth | Conservative `apply_trades` rules (reference only for historical scoring) |
| Universe storage | `Persisted.universe`, `add_market` / `remove_market` |
| Worker | Separate **selection tick** (not inside `step`) + existing `tick_running` unchanged |

Success criterion: select **few high-quality** dual-sided opportunities, not maximize market count.

---

## 2. Audit — existing architecture

### 2.1 Scanner (Gamma)

| Item | Implementation | Limitations |
|------|----------------|-------------|
| Entry | `runtime::scan_gamma`, `scan_gamma_detail` | HTTP only; not called from worker |
| API | `gdsm_http::scan` → `scan_gamma` | **Drops** `GammaScan.rejected` stats; detail exists but unused |
| Sources | Tags `geopolitics`, `politics` (+ `elections` if config); optional `all_binary` → `/markets` | Pagination: max 40 events/tag, 100 markets binary; **no cursor** |
| Tokens | `listed_from_gamma` parses `clobTokenIds` + YES/NO outcomes | |
| Metadata | `screen_meta` | Horizon 7–90d, neg-risk, categories, allow/blocklist |
| Output | `ListedMarket` | **No** pair cost, spread, depth, score |

UI (`apps/user/src/app/gdsm/[id]/page.tsx`): “Scan binary markets” sets `all_binary: true`; “Scan saved categories” uses strategy `config`. User clicks **Use** → `POST .../markets`.

### 2.2 CLOB + tape (runtime)

| Item | Implementation |
|------|----------------|
| Books | `PublicClient::order_book` per YES/NO token |
| Tape | Data API `GET /v2/trades?conditionId=&limit=40` |
| Snap | `build_snap` → `MarketSnap` (liquidity = sum visible book notional, volatility = mid jump) |
| Batch | `collect_snaps` — same path as worker paper tick |

### 2.3 Screening & risk (engine)

| Function | Role |
|----------|------|
| `screen_meta` | Static eligibility (binary, neg-risk, horizon, tags) |
| `screen_market_checks` | Liquidity, spread, depth, volatility, book freshness; returns `AuditCheck[]` |
| `screen_market` | Fail-fast on first failed check |
| `pair_ok` | `yes_px + no_px + friction <= max_pair_cost` **and** `1 - all_in >= min_net_edge` |
| `quote` | Uses **post-only bids** (`post_only_bid` + tick rounding), not ask+ask |
| `place_leg` | `max_concurrent_markets`, unpaired caps, deployable cash, open order cap |
| `detect_regime` | Event/trend/reduce-only — affects quoting, not scanner today |

### 2.4 Universe & lifecycle

| Item | Behavior |
|------|----------|
| Storage | `engine_state.universe: Vec<ListedMarket>` JSON on `gdsm_strategies` |
| Add | `add_market` → `screen_meta` + dedup by `condition_id` |
| Remove | `remove_market` → `release_orders` if in universe |
| Start | Requires non-empty universe (`set_status`) |
| Worker | `tick_running` → only **running** strategies; **no scan** |

### 2.5 Reference prototype — `examples/gdsm_soak.rs`

- Periodic `scan_gamma_detail` + merge universe with **keep markets that have open orders/inventory** even if scan drops them.
- Per tick: `collect_snaps` → `screen_market` → `step` (full trading).

**Important:** Soak logic is the closest existing pattern for **automatic universe refresh** but lives outside worker/DB; promote into MSE with product guards, not copy-paste into `tick_running`.

### 2.6 Historical recording

- Parquet CLOB segments + `historical_backtest::replay` → `MarketSnap` streams → `run_gdsm` / `step`.
- Gap-aware / strict integrity modes exist (`replay_integrity`).
- **No** historical “what would MSE have picked” path today.

### 2.7 Observability gaps

- `GammaScan.seen/rejected` not exposed via API.
- Worker logs book misses; no selection metrics.
- Empty universe after API failure: worker silently skips tick (logged); **no user-visible scan health**.

---

## 3. Gaps vs requirements

| Requirement | Current state |
|-------------|---------------|
| Periodic discovery | Manual scan only |
| Quality assessment (books + economics) | Only on universe members each paper tick |
| Explainable 0–100 score | None |
| Tier: Excellent / Good / Moderate / Rejected | Binary pass/fail via screen |
| Assisted / Automatic modes | Manual only |
| Market Selection UI | Scanner list on detail page |
| Universe auto add/remove | None (soak example only) |
| Historical MSE validation | Not implemented |
| Selection observability | Partial in soak counters |

---

## 4. Proposed architecture

```mermaid
flowchart TB
  subgraph discovery [Discovery]
    G[Gamma scan_gamma_detail]
    M[screen_meta]
  end
  subgraph assess [Assessment]
    C[collect_snaps subset]
    S[screen_market_checks]
    E[evaluate_economics - engine helpers]
    X[score_and_tier - NEW pure]
  end
  subgraph policy [Universe policy]
    P[portfolio_fit - caps / event_group]
    U[universe_mutations - add/remove rules]
  end
  subgraph runtime [Existing runtime - unchanged]
    W[tick_running + step]
  end
  G --> M --> C --> S --> E --> X --> P --> U
  U -->|universe JSON| W
```

### 4.1 New module layout (backend)

```
backend/src/gdsm/
  selection/
    mod.rs           # orchestration
    discover.rs      # wrap scan_gamma_detail + pagination hooks later
    evaluate.rs      # snap → EconomicsSnapshot + hard rejects
    score.rs           # 0–100 + factor breakdown + tier
    universe.rs        # assisted/auto mutations (calls store::add/remove)
    observability.rs   # run stats aggregate
```

**Rule:** `selection` must not duplicate `pair_ok`, `friction`, or fill logic — call shared helpers (refactor `post_only_bid` / `buy_on_tick` to `pub(crate)` if needed).

### 4.2 Control plane vs data plane

| Loop | Owner | Interval | Touches `step`? |
|------|-------|----------|-----------------|
| Paper execution | Worker `tick_running` | `worker_poll_seconds` | Yes |
| Market selection | Worker `tick_selection` (new) | e.g. 15 min (configurable) | **No** |

Single-writer rule: selection holds row lock on strategy (same as `store` tx) when mutating universe; never run selection + `apply_snaps` in one transaction without `FOR UPDATE` on strategy row.

### 4.3 Modes (`GdsmConfig` extension)

```rust
#[serde(default)]
pub selection_mode: SelectionMode, // manual | assisted | automatic

#[serde(default)]
pub selection_auto_add_min_tier: CandidateTier, // e.g. Good

#[serde(default)]
pub selection_scan_interval_secs: i64, // default 900
```

- **manual:** MSE APIs run on demand; universe mutations only via existing `POST/DELETE markets` + optional “Add from selection” in UI.
- **assisted:** Worker/UI scan fills `gdsm_selection_candidates`; user confirms add.
- **automatic:** `universe.rs` applies adds/removes per policy; **feature flag** `GDSM_SELECTION_AUTO=0` in prod until approved.

---

## 5. Selection Score (0–100)

### 5.1 Pipeline order (mandatory)

1. **Hard reject** (`screen_meta` fail, non-binary, neg-risk, closed, missing books) → tier `Rejected`, **no numeric score** (or score `null`).
2. **Hard reject** (`screen_market` fail) → `Rejected` with checks copied from `screen_market_checks`.
3. **Risk preclear** (optional read-only): would `place_leg` refuse a *hypothetical* new market given current `EngineState`? If hard block → `Rejected` (reason: `max_concurrent_markets`, etc.).
4. **Soft score** on passing markets only.

### 5.2 Economics (align with GDSM quoting)

For assessment use **Regime::Quiet** and zero inventory skew unless evaluating an existing position (then pass real `EngineState` slice).

```text
yes_raw = post_only_bid(snap.yes, Quiet, skew_yes, flow_shade)
no_raw  = post_only_bid(snap.no,  Quiet, skew_no,  flow_shade)
yes_bid = buy_on_tick(snap.yes, yes_raw)
no_bid  = buy_on_tick(snap.no,  no_raw)

all_in_resting = yes_bid + no_bid + friction(cfg, yes_bid, no_bid)
gross_edge     = 1 - (yes_bid + no_bid)
net_edge       = 1 - all_in_resting
```

**Do not** score using `best_ask(YES) + best_ask(NO)` except as **rejection context** (“instant pair buy uneconomic”) for execution-quality narrative.

**Anti double-counting:**  
- Factor **Net edge (30%)** uses `net_edge` vs `min_net_edge` only.  
- Factor **Pair cost (15%)** uses `all_in_resting` vs `max_pair_cost` only (headroom), not `net_edge` again.

Subscore formula (0–100 each):

```text
edge_pts = clamp(100 * (net_edge / min_net_edge), 0, 100)   // cap 100 when >= 2x min
pair_pts = clamp(100 * (max_pair_cost - all_in) / (max_pair_cost - target), 0, 100)
// target = e.g. 0.95 or min(net economics)
```

### 5.3 Other factors (initial weights)

| Factor | Weight | Inputs |
|--------|-------:|--------|
| Net edge | 30 | `net_edge`, `min_net_edge`, `pair_ok` pass |
| Liquidity & depth | 20 | `liquidity_usd`, bid depths, vs `min_*` with margin |
| Execution quality | 20 | Tape: sell-aggressor prints at/through hypothetical bid; age of book; second-leg ask VWAP for `max_clip` |
| Pair cost headroom | 15 | `all_in_resting` vs `max_pair_cost` |
| Horizon | 10 | Days to `end_ts` centered in [horizon_min, horizon_max] |
| Market quality | 5 | Tag/category match, title heuristics; **low weight until resolution NLP exists** |

**Missing data:** If book fetch failed → **Rejected** (`book_unavailable`), not score 0. If tape missing → execution factor capped at 50% of weight with reason `tape_unavailable`.

### 5.4 Tiers

| Tier | Rule (initial) |
|------|----------------|
| Excellent | score ≥ 80 AND `pair_ok` AND all screen checks passed with ≥25% headroom on liquidity/depth |
| Good | score ≥ 65 AND `pair_ok` |
| Moderate | score ≥ 45 AND `pair_ok` on bids but weak execution or liquidity margin |
| Rejected | hard fail OR score < 45 OR NOT `pair_ok` |

Trading permission: only **Excellent/Good** eligible for **automatic** add; **Moderate** assisted-only.

### 5.5 Explainability payload

Per market JSON (API):

```json
{
  "score": 72,
  "tier": "good",
  "factors": [
    { "name": "net_edge", "weight": 30, "points": 21, "observed": "0.014", "limit": "0.01", "note": "..." }
  ],
  "checks": [ /* AuditCheck-compatible */ ],
  "reject_reasons": [],
  "economics": {
    "yes_bid": "0.42",
    "no_bid": "0.55",
    "all_in_resting": "0.975",
    "net_edge": "0.025"
  },
  "in_universe": false
}
```

---

## 6. Universe management rules

### 6.1 Add

Preconditions (all):

- `selection_mode` allows add (assisted: user token; auto: tier + caps).
- `screen_meta` + live snap pass.
- `pair_ok` at assessment prices.
- `condition_id` not already in universe.
- `max_concurrent_markets`: count active markets + candidate ≤ limit (existing `place_leg` definition).
- Projected unpaired / event_group exposure within config (simulate worst-case one-sided `max_clip` per new market).
- Available deployable cash after reserve (`capital.identity` projection).

### 6.2 Remove (safe only)

Remove candidate if **all**:

- Not in universe OR explicitly user-initiated.
- No `live()` orders on condition.
- No unpaired inventory (`yes_shares != no_shares` with any size > 0).
- Meta: closed/resolved/outside horizon **and** no open state.

Scan dropping a market does **not** remove it if orders/inventory exist (soak pattern).

### 6.3 Refresh metadata

Periodic scan updates `title`, `tags`, `end_ts` for universe rows; never swaps token IDs without explicit validation.

### 6.4 Event concentration

Track `event_group` unpaired sum (engine already does in `place_leg`). MSE add policy: reject new market if `group_unpaired + max_clip > max_event_group_unpaired_usd`.

---

## 7. API & database plan

### 7.1 Phase A (no migration — Assisted MVP)

| Method | Path | Purpose |
|--------|------|---------|
| POST | `/api/v1/gdsm/{id}/selection/scan` | Discover + assess; return candidates + `run_id` (in-memory or json blob on strategy) |
| GET | `/api/v1/gdsm/{id}/selection` | Last run summary + candidates |
| POST | `/api/v1/gdsm/{id}/selection/{condition_id}/add` | Assisted add (wraps `add_market` after re-validate) |

Extend `POST /api/v1/gdsm/scan` response optionally with `rejected` from `scan_gamma_detail` for observability (backward compatible).

Store last run in new JSON column **`selection_snapshot`** on `gdsm_strategies` (migration `00NN_gdsm_selection.sql`) or temp table if preferred.

### 7.2 Phase B (observability persistence)

```sql
CREATE TABLE gdsm_selection_runs (
  id uuid PRIMARY KEY,
  strategy_id uuid NOT NULL REFERENCES gdsm_strategies(id) ON DELETE CASCADE,
  started_at timestamptz NOT NULL,
  finished_at timestamptz,
  stats jsonb NOT NULL,          -- discovered, analyzed, accepted, rejected, errors
  error text
);

CREATE TABLE gdsm_selection_candidates (
  run_id uuid REFERENCES gdsm_selection_runs(id) ON DELETE CASCADE,
  condition_id text NOT NULL,
  payload jsonb NOT NULL,        -- full explainable card
  tier text NOT NULL,
  score numeric(6,2),
  in_universe boolean NOT NULL,
  PRIMARY KEY (run_id, condition_id)
);
```

### 7.3 UI

New route: **`/gdsm/[id]/selection`** (or tab on detail).

Columns per spec; filters by tier, score, edge; actions Add / Remove / View details.  
Show `last_scan_at`, `last_book_refresh_at`, scan errors banner (Gamma/CLOB).

Default strategy remains **manual**; mode switch in Limits or dedicated panel.

---

## 8. Historical validation (no look-ahead)

### 8.1 Approach

1. Build replay timeline from Parquet (existing `historical_backtest::replay`).
2. At each decision time `t` (e.g. every 15 min wall clock in replay):
   - Gamma metadata **as-of**: use catalog snapshot stamped ≤ `t` (may require **stored historical market catalog**; today Gamma is live-only — **gap**: need periodic Gamma snapshots in capture pipeline OR proxy from recorded condition set).
   - Books/trades from replay events only (`visible_book`, prints ≤ `t`).
3. Run MSE `evaluate` + `score` at `t` — **do not** use future prints for fill probability.
4. Optionally simulate “if added at t, would conservative step place/fill?” using `run_gdsm` sub-slice — report hypothetical, not PnL as realized edge.

### 8.2 Metrics

- % ticks with any Good+ candidate.
- Distribution of estimated `net_edge`.
- Simulated first-leg fill rate (conservative).
- Second-leg completion within `second_leg_timeout_secs`.
- Time-weighted unpaired USD.
- Event-group concentration over time.

### 8.3 Deliverable artifact

New report type `gdsm_selection_backtest` reusing `historical_backtest_runs` pattern or sidecar JSON on existing GDSM backtest runs.

---

## 9. Observability

Emit per run:

- `markets_discovered`, `markets_analyzed`, `markets_rejected`, `rejection_reasons` histogram
- `markets_accepted` (tier counts)
- `universe_adds`, `universe_removes`
- `avg_score`, `avg_net_edge` (candidates only)
- `gamma_error`, `clob_error` flags
- `last_successful_scan_at`

**Alerting rule:** if `running` strategy has `selection_mode != manual` and last scan failed 3× → surface UI error; do **not** auto-clear universe.

---

## 10. Phased implementation

| Phase | Scope | Exit criteria |
|-------|--------|---------------|
| **1** | This audit + design | Review approved |
| **2** | `selection/evaluate` + `score` unit tests; extend scan API with rejects | Scores match engine on fixture snaps |
| **3** | `POST .../selection/scan` + UI Market Selection (read-only) | User sees ranked list with reasons |
| **4** | Assisted add + mode flag default manual | Paper strategy add from UI only |
| **5** | Paper soak / staging with assisted | No regression on `tick_running` |
| **6** | Historical MSE report (limited catalog) | No look-ahead tests green |
| **7** | Automatic mode behind env flag | Soak + capital caps verified |
| **8** | Production deployment plan | Ops runbook |

**Explicitly not in phase 1–3:** worker auto loop, DB migrations (optional snapshot column only), live trading.

---

## 11. Testing plan

| Layer | Tests |
|-------|--------|
| Pure score | Fixture `MarketSnap` + config → tier + factor points |
| Economics parity | Same snap → MSE `all_in_resting` == quote path `pair_ok` inputs |
| Reject vs score | Failed liquidity → Rejected not score 40 |
| Universe policy | Engine with open order → remove forbidden |
| API | Integration: scan returns candidates; add idempotent |
| Historical | Rewind tape: decision at t uses no events > t |
| Regression | `cargo test gdsm::` + worker smoke |

---

## 12. Risks & constraints

| Risk | Mitigation |
|------|------------|
| Gamma rate limits / incomplete pagination | Backoff, cursor support, cache last good universe |
| Scoring drift vs engine | Shared helpers; quote mode + sim mode from strategy row |
| Auto mode over-trading | Tier threshold + stricter caps than manual scan |
| Double-count edge | Split net_edge vs pair headroom factors |
| Historical Gamma gap | Document limitation; start with “recorded conditions only” backtest |
| Competing loops | Separate selection interval; row locks |
| Empty universe silent failure | Expose scan health in UI |

**Invariants preserved:** `step`, `apply_trades`, conservative fills, `pair_ok`, worker paper path unchanged.

---

## 13. Component reuse summary

| Reuse as-is | Extend | New |
|-------------|--------|-----|
| `scan_gamma_detail`, `listed_from_gamma` | Expose rejects in HTTP | `selection/score.rs` |
| `collect_snaps`, `MarketSnap` | Batch limiter | Selection worker hook |
| `screen_meta`, `screen_market_checks` | | Universe policy module |
| `AuditCheck` schema | UI rendering | Market Selection page |
| `add_market` / `remove_market` | Pre-check helpers | Assisted/auto orchestration |
| `gdsm_soak` refresh pattern | Productize rules | Observability tables |

---

## 14. Stage 2 implementation (done)

### Code

| Path | Role |
|------|------|
| `backend/src/gdsm/selection/` | Pure evaluate, score, universe read-only, orchestration |
| `backend/src/gdsm/engine.rs` | `resting_pair_economics`, public `friction` / `pair_ok` / `post_only_bid` |
| `backend/src/gdsm/store.rs` | `load_selection_context` (config + persisted, no journal) |
| `POST /api/v1/gdsm/{id}/selection/scan` | Gamma + CLOB batch + candidates (read-only) |

### API contract

`POST /api/v1/gdsm/{id}/selection/scan`

Body: `{ "max_candidates": 25 }` optional, clamped `1..=50` (default 25).

Response: `SelectionScanReport` — `gamma` (seen, rejected map, `error`), `clob` (misses), `stats`, `candidates[]`.

**Disclaimer** (in `strategy_note`): score / net_edge estimate opportunity at scan time — not executed PnL or fill guarantee.

### Score weights (constants in `score.rs`)

Net edge 30, pair headroom 15, liquidity/depth 20, execution 20, horizon 10, market quality 5.

Tiers: Excellent ≥80 (+ liquidity headroom 1.25× mins + `pair_ok`), Good ≥65 + `pair_ok`, Moderate ≥45, else Rejected. Hard reject → Rejected always.

**Tape tier caps (Stage 2.1):** `Good` / `Excellent` require `TapeQuality::DualConfirmed` (sell-through prints on both legs). Empty tape → max `Moderate` + `data_tape_missing` + `tier_capped_data_quality`. Partial tape → max `Moderate` + `data_tape_partial`.

### Reason codes (`selection/codes.rs`)

`meta_*`, `snap_unavailable`, `screen_failed`, `econ_no_post_only_bid`, `econ_pair_not_ok`, `data_tape_missing`, `score_below_tier`, `universe_*`, `remove_*`.

### Tests

```bash
cargo check -p pommarket
cargo test --test gdsm_selection
cargo test --test gdsm_selection_audit
cargo test --test gdsm_selection_lifecycle
cargo run --release --example gdsm_selection_bench -- 25
```

Lib `#[cfg(test)]` in `selection/*` also present; full `cargo test --lib` may fail on unrelated WIP in `historical_backtest`.

### Stage 2.2 — automated lifecycle (worker)

| Item | Implementation |
|------|----------------|
| Worker loop | Second `tokio::spawn` in `worker.rs` calls `gdsm::tick_selection` every `GDSM_SELECTION_POLL_SECONDS` (default 60s) |
| Per-strategy cadence | `GdsmConfig.selection_scan_interval_secs`: pause after a pass finishes before the next starts (serde default **900**; strategies created without `config` get **300**; accepted 60..=86400 s, the floor being this loop's 60 s wake period), only when `selection_mode = automatic` and `status = running` |
| Parallel scan guard | `gdsm_strategies.selection_lifecycle.scan_in_progress` + `FOR UPDATE` in `try_begin_selection_scan`; stale lock recovery after **30m** (`SELECTION_SCAN_STALE_SECS`) |
| Auto add | Excellent/Good + `pair_ok` + `tape_quality = dual_confirmed` + `universe_add.can_add` + cap `selection_auto_max_adds_per_scan` (default 3) |
| Auto remove | **Only** `ListedMarket.closed` **and** `check_universe_remove_safe` — never on low rescore |
| Persistence | Migration `0065_*`: `selection_lifecycle` jsonb, `gdsm_selection_runs`, `gdsm_selection_decisions` (idempotency_key) |
| Decision retention | Per-candidate detail rows of `gdsm_selection_decisions` older than 7 days (`GDSM_SELECTION_DECISIONS_RETENTION_DAYS`, `0` = off) are deleted by a worker task in 2,000-row advisory-locked batches every 10 min (`gdsm/selection/retention.rs`, migration `0073`). Lifecycle rows and `gdsm_selection_runs` are kept |
| Worker mutations | `add_market_worker` / `remove_market_worker` via `pommarket_worker` RLS |

Default `selection_mode = manual` preserves pre-2.2 behavior.

**Stage 2.2.2:** apply-time `revalidate_auto_add` (CLOB + dual tape + `pair_ok`); `refresh_universe_metadata_worker`; DB tests `scripts/test-gdsm-selection-db.sh`. See [`docs/gdsm-selection-stage-2.2.2-validation.md`](docs/gdsm-selection-stage-2.2.2-validation.md).

### Not yet

- UI `/selection`, assisted mode UX, historical MSE backtest, DB integration tests with `wiremock` for full scan path.

### Limits / performance

Per request: up to **50** Gamma-listed markets evaluated; each needs **2** CLOB books + tape fetch (`collect_snaps` sequential). Strategy row read is short DB transaction before network; **no** row lock held during HTTP.

---

## Change log

| Date | Change |
|------|--------|
| 2025-12-02 | Stage 2.2: worker `tick_selection`, lifecycle persistence, auto universe planning |
| 2025-12-02 | Stage 2.1: tape tier caps, audit test suite, bench example |
| 2025-12-02 | Stage 2: selection module + scan API + tests |
| 2025-12-02 | Initial audit & architecture (stage 1) |