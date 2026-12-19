# GDSM Hold-First Residual Management (HFRM)

Status: historical. This describes the merge-first strategy of 2026-12-10. Since
2026-12-18 the strategy is Adaptive Maker Inventory Trading
(`docs/GDSM-ADAPTIVE-MAKER-INVENTORY.md`): the `hold_first` switch is gone, a held leg can
be sold at a profit by the exit engine (`docs/GDSM-HYBRID-EXIT.md`), and a first purchase
no longer needs a pair that can be completed. What still holds from this document: no
sale below cost, no exit on age, no averaging down, the second-leg bid at the touch inside
its cap, and the withdrawal of a bid the touch left behind.

Code: `backend/src/gdsm/hold_first.rs` (policy, exposure, records, metrics), wired into
`engine.rs`, `residual.rs`, `inventory_lifecycle.rs`, `execution.rs`, `metrics.rs`,
`store.rs`. Tests: `backend/src/gdsm/hold_first_scenarios.rs`.

Research basis: the owner's position-management study (`te0n2-research/position-management/`,
outside the repo). It made three findings:

- A stale resting completion bid is adversely selected. It fills when the missing leg falls
  through it.
- Completing a pair is economically the same as selling the held leg.
- Averaging down with resting bids lost money.

Across the measured positions, holding beat stops, time exits, taker completion and adds.

## 1. What the strategy does

An unpaired leg (one side bought, the other not yet) is **held**. The engine keeps looking for
the missing leg. It buys it only with a post-only bid at the current best bid, only while that
bid is inside the pair cap. A bid the market has moved away from is cancelled at once.

| Rule | Behaviour | Enforced in |
|---|---|---|
| A. Hold by default | No sale on a price decline, no percentage stop, no trailing stop, no time exit, no automatic unwind. The position is monitored every tick | `residual::effective_policy` returns `WaitForSecondLeg`; `inventory_lifecycle::derive_phase` never yields `ResidualReview`, `ManualResidual` or `Unwind*`; sell paths return early (§6) |
| B. Second leg at the touch | Price = the missing leg's best bid on its own tick, unshaded, strictly below the ask. If that touch is above `max_second_leg_price`, no bid (HOLD) | `hold_first::second_leg_touch_bid`, called from `engine::adjust_bid_for_inventory` and `apply_pending_replaces` |
| B. No stale bids | A resting buy whose limit is ≥ `stale_bid_cancel_ticks` above the best bid is cancelled. So is a second-leg bid left that far behind a touch that has risen above the cap | `hold_first::cancel_stale_bids`, run on every active book before quoting |
| C. Pair ceiling and edge | All-in pair ≤ `max_pair_cost` **and** `1 − all_in ≥ min_net_edge`, as two separate tests | `engine::pair_ok`, `engine::max_second_leg_price` (corrected, §2) |
| D. No averaging down | No buy on a leg already held unpaired, below its average (`REJECT_QUOTE_AVERAGE_DOWN`) or at or above it (`REJECT_QUOTE_HELD_LEG_ADD`). A buy on the **missing** leg is the second leg and is allowed | `hold_first::held_leg_buy_refusal` in `place_leg_internal` and `apply_pending_replaces` |
| E. No exits | No loss, trailing or time exit is implemented under hold-first | as A |
| F. Tail release | Disabled. Extension point `hold_first::tail_release_decision` (§7) | — |
| G. `adaptive_unpaired` | Cannot run with hold-first. Config validation refuses the combination. Every engine gate goes through `hold_first::adaptive_selling_enabled` | `hold_first::validate` (create and patch), `engine::step`, `residual::evaluate_for` |

## 2. Pair economics and the cap correction

`pair_ok(yes, no)`: `all_in = yes + no + friction ≤ max_pair_cost` and `1 − all_in ≥ min_net_edge`.

`max_second_leg_price(avg)` is the largest second leg that `pair_ok` accepts:

```
all_in_cap = min(max_pair_cost, 1 − min_net_edge)
cap        = (all_in_cap − capital_cost − merge_fee) / (1 + fee_bps/1e4) − avg
```

With the defaults (0.98, 0.01, zero fees) the cap is `0.98 − avg`. Before this change the
function also took the minimum with `max_pair_cost − avg − min_net_edge`. That subtracted the
edge a second time and made the effective ceiling 0.97. That term is removed. The fix applies
to **every** config, with or without hold-first, because the old value contradicted the
configured ceiling. Effects:

- the second-leg cap is one cent higher (avg 0.47: 0.50 → 0.51);
- a passive first leg can walk one tick less (0.46 → 0.47 in the standard fixture);
- the first-leg feasibility gates admit books whose completion is now exactly 0.98.

A larger `min_net_edge` still binds on its own (edge 0.03 → all-in 0.97). Fees only tighten
the cap. The tests check every all-in from 0.976 to 0.980 (pass), 0.981 (fail), and that the
pair at the cap passes `pair_ok` on a 0.001 grid of averages.

## 3. Order management

**Placement.** A second leg is placed only when all of these hold:

- the book is active (fresh, not quiet);
- the touch is inside the cap;
- the post-only price is valid on the book's tick;
- the size is at most the unpaired shares (and the clip);
- every existing placement check passes: capital, `max_open_orders`, account control,
  `pair_ok` against the held average.

An unfilled order is never inventory: inventory changes only on accepted fills.

**Asymmetric / Sequential.** The legacy path required `pair_ok` at the missing leg's **ask**
(and at the clip's ask VWAP) before resting a bid. A resting maker bid fills at its own limit,
so under hold-first those two ask gates are skipped. The limit-price `pair_ok` and the
ask-depth check remain.

**Stale cancel thresholds.**

- `stale_bid_cancel_ticks`: default 2 book ticks, bounds 1..=50. It matches
  `order_replacement_min_ticks`, so a stale cancel is never smaller than a material move.
- A one-tick move is left alone, because that is where the touch flickers.
- The cancel is a safety cancel. It is not delayed by Smart `order_replacement_min_age_secs`
  (120 s) or `order_replacement_confirm_secs` (45 s), nor by the reprice cooldown or hourly
  cap.
- It is classed `stale` in `cancel_meta`, with reason `CANCEL_STALE_SECOND_LEG: …` (or
  `CANCEL_STALE_FIRST_LEG` for a first-leg bid).

**Idempotent, no churn.**

- An order already `CancelPending` is skipped. A queued replacement of that order is dropped,
  so a price from the old book cannot follow it.
- The new bid is placed only after the cancel is effective (cancel first, then place; never
  atomic). A print inside `cancel_delay_secs` still fills the old order, and that fill is
  honoured.
- A queued replace is re-priced off the book in hand, not the book that queued it.
- Ordinary improvements (touch moving up inside the cap) stay with Smart replacement and its
  material-move, age, confirm and hysteresis rules.

## 4. Exposure (unpaired limits)

**Dynamic limits (owner-approved 2026-12-10, `gdsm/exposure_limits.rs`).** `paper_10k` sets
`exposure_limits_pct`, and the caps are a share of the strategy's configured bankroll:

`limit = bankroll × percentage / 100`, rounded down to the cent.

| Cap | Field derived | Share | $100 | $1,000 | $2,500 | $10,000 | $20,000 |
|---|---|---:|---:|---:|---:|---:|---:|
| Max unpaired per market | `max_unpaired_per_market_usd` | 5 % | $5 | $50 | $125 | $500 | $1,000 |
| Max unpaired per event (strategy) | `max_event_group_unpaired_usd` | 5 % | $5 | $50 | $125 | $500 | $1,000 |
| Owner-wide max unpaired per event | `shared_event_exposure_usd` | 5 % | $5 | $50 | $125 | $500 | $1,000 |
| Max unpaired total | `max_unpaired_total_usd` | 21 % | $21 | $210 | $525 | $2,100 | $4,200 |

- **Bankroll source.** `EngineState.capital.bankroll`, which equals `gdsm_strategies.bankroll_usd`
  (`save_locked` refuses a state where they differ). It is the configured capital, not free
  cash: fills, reservations and realized P&L do not move it, so a purchase can never shrink the
  caps and block the completion of the position it opened (test `e10`).
- **When.** Every `gdsm::step` and every universe-admission check derives the caps again from
  the bankroll, so a changed bankroll applies from the next step (test `e11`). The bankroll is
  not editable through `PATCH` today; it is set on create. Create and patch also write the
  derived dollars into the stored config, so every reader sees the same numbers.
- **No silent fallback.** With `exposure_limits_pct` set, stored dollar values are overwritten,
  never used as a fallback (test `e4`). The UI shows the three derived fields read-only.
- **Invalid bankroll.** Zero, negative or missing: create and start are refused with a clear
  error; a step fails closed (caps 0, note `EXPOSURE_LIMITS_INVALID`), so no new first leg opens
  while a completing second leg is still allowed (tests `e3`, `e12`).
- **Visibility.** `diagnostics.exposure_limits` and `strategy_metrics.exposure_limits` (mode,
  bankroll, shares, dollars, error); the create/start log line `gdsm exposure limits on …`
  (target `gdsm::exposure_limits`); every hold-first record's `risk_limits`, e.g.
  `market<=500 event<=500 owner_event<=500 total<=2100 (dynamic 5%/5%/5%/21% of bankroll)`.
- **Atomicity.** One strategy's step is sequential under its row lock, and every placement
  updates the reserves the next check reads (test `e8`: ten markets in one step stop at the
  total cap). Owner-wide checks run under the owner advisory lock; the DB test
  `dynamic_limits_are_stored_derived_and_hold_under_concurrent_steps` runs two strategies of one
  owner concurrently and the 5 % event cap holds.
- Stored configs without `exposure_limits_pct` keep fixed dollars (serde default).

Under hold-first the three per-strategy checks use worst-case **commitment** accounting
(`hold_first::market_commitment`):

- **Commitment of a market** = `max over legs (unpaired cost on the leg + reserve of live buys
  that would add to that leg)`.
- **No double counting.** A second-leg bid reduces the residual, so its reserve is not added.
  The part of a second-leg bid larger than the deficit does count. The two first-leg bids of a
  paired entry cannot both end unpaired, so the larger counts, not the sum. Reserves of
  `CancelPending` orders count until the cancel is effective, because they can still fill.
- **Event** = the sum over markets with the same `event_group`. That is the Gamma event slug,
  a genuine shared event. A listing without a slug falls back to the shared group `"event"`,
  which is conservative.
- **Total** = the sum over all markets.
- **A completing second leg is exempt.** A buy on the missing leg that does not exceed the
  deficit can only reduce exposure. Before this change it was counted as more unpaired
  exposure and could be refused, trapping the residual (test `r1`).
- Owner-wide caps already exempted second legs. They are unchanged.

Test `r4` pins the `paper_10k` shares; tests `e1`–`e16` (`exposure_limits_scenarios.rs`) cover the
five bankrolls, rounding, invalid inputs, boundaries, bankroll change, partial fills, several
strategies, owner-wide exposure and paired entries.

## 5. Lifecycle and state

- **Phases.** With hold-first an unpaired market is `SecondLegCompletion` or
  `SecondLegPending`. `ResidualClosed` (an operator action) stays sticky. A position parked by
  an earlier policy in `ManualResidual` or `Unwind*` returns to seeking its second leg.
  14 days still sets `capital_review` (a flag only). 30 days does nothing.
- **Leftover exit asks.** On the first active book, an earlier policy's `Unwind` or
  `ResidualExit` ask is cancelled once (`CANCEL_HOLD_FIRST_EXIT_ASK`). Operator `ManualSell`
  and HARD CLOSE `Liquidation` orders are never touched.
- **Persistence.** `EngineState.hold_first` (`records`, bounded `log` of 500 changes,
  `stats`) is `serde(default)`. An older state loads empty. There is no migration.
- **Restarts and merges.** Fill and merge idempotency is unchanged (`fill_keys`,
  `merge_keys`). A reload followed by the same book places nothing new and logs nothing new
  (test `l1`).

## 6. Selling paths audited

| Path | Under hold-first |
|---|---|
| Adaptive exit (`quote_adaptive_exit`) | Unreachable: `adaptive_selling_enabled` false; the function also returns early |
| Controlled unwind (`try_place_unwind_sell`) | Unreachable: no unwind phase; the function also returns early |
| Residual review ask (`try_place_residual_sell`) | Unreachable: no `ResidualReview`; the function also returns early |
| Leftover `Unwind` / `ResidualExit` ask | Cancelled once |
| Operator manual residual sale (`gdsm::residuals`) | Unchanged: explicit, previewed, confirmed operator action |
| HARD CLOSE (`liquidation`, `liquidation_ops`) | Unchanged: explicit account-level operator action |
| Smart replacement on a resting sell | **Fixed (pre-existing defect).** `reprice_resting_for_market` took the first open order on a leg whatever its side, so a resting sell could be cancelled as "existing bid is at or through the ask". It now considers buys only, for every config (test `g4`) |

## 7. Tail release (disabled extension point)

`hold_first::tail_release_decision` always returns `None`. An implementation must:

- sit behind its own config flag, default off;
- never cross the spread (post-only ask only);
- be recorded as its own decision label;
- use the research's trigger (a held leg near certain to lose, late in its life, held below a
  floor for a sustained period).

The research measured both a regret case (blockade, example 5) and a saving case, so it stays
off until the owner decides.

## 8. Decision records

On every step, for each market with inventory, a hold-first event or a risk block:

- one `HoldFirstRecord` is written to `EngineState.hold_first.records[condition_id]`;
- it is appended to `log`, logged at info (`target: gdsm::hold_first`, message
  `gdsm hold-first decision`), and noted in the step report, **only when the decision,
  reason, position or second-leg limit changed**.

| Label | When |
|---|---|
| `HOLD` | Unpaired; no second-leg bid can rest inside the cap now (reason says why) |
| `SEEK_SECOND_LEG` | A second-leg bid rests inside the cap |
| `PLACE_SECOND_LEG` | A new second-leg bid was placed this step |
| `REPRICE_SECOND_LEG` | The second-leg bid is being replaced (cancel pending with a queued replacement, or the replacement was placed) |
| `CANCEL_STALE_SECOND_LEG` | A stale second-leg bid was cancelled this step |
| `PAIR_COMPLETED` | The unpaired leg was fully matched this step |
| `MERGE_ELIGIBLE` | Matched shares wait for merge economics |
| `RISK_LIMIT_BLOCKED` | A wanted buy was refused by an exposure limit (`REJECT_QUOTE_UNPAIRED_*`, `_EVENT_GROUP`, `_SHARED_EXPOSURE`) |

Each record carries these fields:

- **Position:** `position_id` (`condition:leg:first_fill_ts`), market and event, held and
  missing leg, held shares, `entry_price`, age.
- **Prices:** `held_best_bid`, `missing_best_bid` / `missing_best_ask`, `second_leg_cap`,
  pair cost at bid and at ask.
- **Exposure and P&L:** `exposure_usd`, commitment for the market, event and total,
  `unrealized_pnl` (executable-bid mark less cost; null without a mark).
- **Decision and orders:** `phase`, `decision`, `reason`, `risk_limits`, `order_action`, the
  second-leg order id and limit, `ts`.

## 9. Metrics

`strategy_metrics.hold_first` (in `operator_view`), only for hold-first strategies, from
`hold_first::compute_metrics`:

- **Unpaired positions:** count, capital, average and median age.
- **Completion:** episodes started and completed, completion rate, median completion time.
- **Pair cost:** distribution of merged pair cost per share (`<0.90`, `0.90-0.95`,
  `0.95-0.97`, `0.97-0.98`, `>0.98`) and its average.
- **Capital:** unpaired capital per market and per event, and total commitment.
- **Cancels:** stale cancels (second and first leg) and exit asks withdrawn.
- **Second legs:** placements, fill events, fills per placement.
- **Refusals:** average-down and held-leg-add refusals, risk-limit blocks, decision counts.

## 10. Configuration

| Field | Units / bounds | `paper_10k` | Serde default (stored rows) | Enforced |
|---|---|---|---|---|
| `hold_first` | bool | `true` | `false` | `hold_first.rs`; validated with `adaptive_unpaired` |
| `stale_bid_cancel_ticks` | book ticks, 1..=50 | `2` | `2` | `hold_first::cancel_stale_bids` |
| `exposure_limits_pct` | four percentages, each in (0, 100] | 5 / 5 / 5 / 21 | absent (fixed dollars) | `exposure_limits.rs`, applied in `step` and admission |

A stored strategy, or an API create with a `config` object that omits the field, stays on its
previous policy. To switch an existing paper strategy on, send its full config with
`"hold_first": true` and `"adaptive_unpaired": false` in a `PATCH /api/v1/gdsm/{id}`. The UI
Limits form keeps the stored value because it spreads the stored config.

## 11. Limitations

- **Fills come from the public tape.** A bid at the touch fills only when prints exceed the
  displayed queue (`queue_ahead`). The queue position is an estimate, as before.
- **The stale cancel runs once per tick.** A move that happens and fills inside one tick is
  filled. This is the honest paper model; a live venue has the same race.
- **Missing event slug.** A listing without an event slug shares the `"event"` group with every
  other such listing (conservative).
- **Historical replay** applies the same rules through `gdsm::step`, still on the 0.01 replay
  tick (skill §10).
