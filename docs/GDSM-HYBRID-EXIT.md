# GDSM hybrid exit: SELL, MERGE or HOLD

Status: implemented locally on 2026-12-18, PAPER only, not committed and not deployed.
This is the exit part of the one GDSM strategy, described as a whole in
`docs/GDSM-ADAPTIVE-MAKER-INVENTORY.md`. Every strategy has it. Code:
`backend/src/gdsm/hybrid_exit.rs`. Tests: `backend/src/gdsm/hybrid_exit_scenarios.rs`.
Research background: `reports/validation/TE0N2-ENTRY-EXIT-RULES.md`.

## What it does

A position is closed by the better of two maker routes, or held. Every step, for each
market with an unpaired leg, both routes are priced for the same shares. MERGE is one way
out; it is not required, and its economics (`max_pair_cost`, `min_net_edge`) are not a
limit on buying or selling.

| Route | Order | Net per share | Cash needed |
|---|---|---|---|
| SELL | post-only ask on the held leg, joined to the best ask | `ask − fee` | none |
| MERGE | second-leg bid at the opposite touch, inside `max_second_leg_price`, then merge | `1 − merge fee − bid − fee` | `bid + fee` |
| HOLD | none; optionally an ask at the profit floor | — | none |

Both routes are maker orders at the touch. Neither is assumed to fill.

- SELL is allowed when the best ask is at or above the profit floor:
  `(average cost + max(min_profit_per_share, average cost × min_profit_roi)) / (1 − fee)`,
  rounded up to the tick.
- MERGE is allowed when the opposite touch is inside the normal second-leg cap.
- The higher net wins. A tie goes to SELL, which needs no cash and returns it at once.
- The route chosen on the previous step is kept unless the other is better by more than
  one tick, so two routes of nearly equal value do not cancel each other's orders.

The held leg is never bought below its cost, the second leg never rests above its cap,
and a bid the touch left behind is withdrawn. A sale of part of a position and a merge of
part of it are normal: the rest goes to the next decision.

## Shares are claimed once

`live asks on the held leg + live bids on the missing leg ≤ unpaired shares`.

"Live" includes orders whose cancel is pending, because a late print can still fill them.

- An ask is sized from the shares no live order claims.
- Every second-leg bid, whatever policy asked for it, is capped at the unpaired shares no
  live ask claims (`hybrid_exit::second_leg_share_cap`, applied in `place_leg_internal`).
- One exit ask rests at a time. A partly filled ask is not topped up.
- A bid is withdrawn for an ask only when the ask needs its shares, and the ask is placed
  only after the bid can no longer fill.

So a sale of the first leg and a fill of the second leg cannot both close the same share,
and the position cannot flip to the other side.

## Settings (`GdsmConfig.hybrid_exit`)

| Field | Default | Meaning |
|---|---|---|
| `min_profit_per_share` | 0.02 | Smallest profit per share after the fee, USD |
| `min_profit_roi` | 0.02 | Smallest profit as a fraction of average cost; the larger minimum applies |
| `sell_fraction` | 1 | Share of the unpaired quantity one ask offers |
| `rest_take_profit` | true | On HOLD, rest an ask at the profit floor |
| `merge_preference_edge` | 0 | MERGE must beat SELL by more than this, USD per share |
| `reentry_cooldown_secs` | 0 (off) | No new purchase of the sold outcome for this long |
| `reentry_below_exit_secs` | 0 (off) | Inside this window a new purchase of the sold outcome must be priced below the sale |
| `allow_sell` | true | Research switch: false leaves MERGE or HOLD only (the "no hybrid exit" arm) |
| `loss_exit` | absent | Research only, see below |

Validation runs on create, on patch and on start.

## Loss exits are research only

`loss_exit` lets a position under water be closed at a loss. It is not a stop-loss.

- It is considered only when no profitable exit exists **and** a risk reason holds: the
  market ends within `near_resolution_secs`, or the total unpaired cost has reached
  `exposure_pressure_pct` of `max_unpaired_total_usd`. A config without a risk reason is
  rejected.
- The size of the loss and the age of the position never trigger it. `max_loss_pct` (of
  average cost) and `loss_budget_usd` (total, per strategy) only bound it.
- Loss SELL is a post-only ask joined to the best ask.
- Loss MERGE gives one market a grant: its second leg and its merge may reach a pair cost
  of `1 + average cost × max_loss_pct`. No other market sees the grant. It stays while a
  bid placed under it can still fill, so that fill is merged and no pair above `$1` is
  left behind.

A strategy with `loss_exit` is refused on create, on patch and on start unless the process
runs with `GDSM_RESEARCH_LOSS_EXITS=true`. The variable is not set in any compose file.

## Research arms

`profiles::research_config(arm, bankroll)` builds the configurations compared in
`reports/validation/GDSM-NEW-STRATEGY-VALIDATION.md`: the profile, one arm per component
switched off, a merge-first baseline (`MergeFirstBaseline`), the parameter arms (order size,
exposure limits, profit floor) and the two
loss-exit arms (`LossSell`, `LossSellMerge`). None of them is offered by
`GET /api/v1/gdsm/profile`.

## State and persistence

- `Inventory.hybrid`: the last decision (both routes, the reason), the last exit sale and
  a loss grant. It is stored in the market's own state row.
- `EngineState.hybrid`: the loss budget spent and counters per mechanism.
- A step that changes no decision opens no transaction: the numbers of an unchanged
  decision are recomputed, and only a change of action or mode, an exit sale or a grant is
  a durable change.
- No migration.

## Limits

- The paper fill model is unchanged: an ask fills on a buy-aggressor print through its
  limit, or at its limit after the displayed queue; in conservative mode an ask with an
  unknown queue fills only on a print through it.
- One `fee_bps` applies to every fill. Liquidity rewards are not modelled.
- Nothing is sold below cost and nothing exits on age in any profile.
