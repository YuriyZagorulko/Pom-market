# GDSM Adaptive Maker Inventory Trading

Status: implemented locally on 2026-12-18, PAPER only, not committed and not deployed.
It replaces the merge-first GDSM strategy. There is one engine (`backend/src/gdsm/engine.rs`)
and one profile (`profiles::adaptive_maker_inventory_config`).

Reports: `reports/validation/GDSM-STRATEGY-REWRITE.md` (what changed and why),
`GDSM-LEGACY-CLEANUP.md` (what was removed), `GDSM-NEW-STRATEGY-VALIDATION.md` (results).

## The strategy in one paragraph

GDSM rests post-only limit bids on the outcomes of binary markets, and closes what it buys
by the better of three ways: a post-only ask (SELL), the other leg and a merge (MERGE), or
holding to a later opportunity or to resolution (HOLD). A purchase is placed when its
expected net result over those three ways, for the capital and time it ties up, is
positive. A pair that can be merged is one way out. It is not a condition of a purchase.

## What is no longer required to buy

The former strategy bought a first leg only when the opposite best bid already allowed a
pair inside `max_pair_cost`. That rule is removed, together with everything built on it:

| Removed rule | Replaced by |
|---|---|
| passive completion path for every first leg | expected value over SELL, MERGE and HOLD (`maker_quote::EntryScenarios`) |
| entry price bounded by `max_pair_cost − opposite bid` | `max_pair_cost` binds only a bid that completes a pair |
| first leg = the cheaper leg, or a pair-economics score | both legs valued; the more efficient one, or both when their bids close a pair |
| pair budget, liquidity fraction, completion reserve | an adaptive size around one base order (`maker_quote::entry_size`, 2026-12-19), adjusted by inventory skew and adverse selection; exposure limits |
| `$50` of bid depth on both legs (2026-12-19) | depth of the leg bought; MERGE needs the other leg as well |
| neg-risk markets excluded (2026-12-19) | neg-risk outcomes traded as binary markets, BUY → SELL and HOLD only |
| quote modes simultaneous / asymmetric / sequential | one mode |
| residual policies, timed review, controlled unwind | the exit engine: SELL at a profit, MERGE, or HOLD |

`require_merge_path` in `maker_quoting` restores the old entry rule for research
comparison only. No profile sets it.

## Entry (`maker_quote.rs`)

For each leg of a flat market, `decide_buy` builds the allowed prices: the best bid, up to
`max_improve_ticks` above it (always below the ask) and up to `max_passive_ticks` below
it. Each price gets:

- the probability and expected share of a fill inside `decision_horizon_secs`, from the
  market's own sell-aggressor prints and the displayed queue ahead of the bid;
- the three scenarios of a filled share over `cycle_horizon_secs` (or to the market's end):
  SELL (a maker ask at or above the profit floor fills), MERGE (the second leg fills at or
  below its cap), HOLD (neither; the share is worth its mid less the adverse move and a
  charge for price risk);
- the cost of adverse selection, fees and capital for the length of the cycle.

```
EV per share = P(sell) × sell net + P(merge) × merge net + P(hold) × hold value
               − adverse cost − carry − price
efficiency   = expected filled share × EV per share / capital per share / days of the cycle
```

Decision codes (`QuoteDiag.code`, shown in the UI):

| Code | Meaning |
|---|---|
| `adaptive` | a price other than the best bid is better by `min_advantage_pct` |
| `standard` | the best bid, with a confident estimate |
| `uncertain_standard` | the best bid; too few prints for a confident estimate |
| `keep_resting` | the resting bid stays: no price is better by `min_reprice_advantage_pct` |
| `negative_ev` | no order: the best allowed price has a non-positive expected value |
| `no_exit` | no order: the probability of a profitable SELL or MERGE is below `min_exit_probability` |
| `no_flow` | no order: nothing trades on this leg |
| `no_price` | no post-only price exists |

`decide_entry` then chooses for the market: both legs when both have a price and the two
bids close a pair inside the MERGE ceiling; otherwise the leg with the higher efficiency,
then the higher expected value, then the lower price. A bid already resting keeps its leg.

`no_exit` is the guard against directional buying. A purchase needs an observed way out:
buy-aggressor prints that can take an ask above cost, or a second leg inside its cap that
trades. A market that only falls gives neither and is not bought.

Nothing in the valuation reads a price or a print later than the step it runs in.

## Quoting

- Every order is a post-only limit order on the market's own tick. A bid is below the ask
  and an ask is above the bid when submitted.
- A bid is raised above the best bid only by the expected-value rule and only by
  `max_improve_ticks`. Never to be first in the queue.
- Inventory skew (`inventory_skew`): as the exposure limits fill, a new purchase steps back
  up to `skew_max_ticks` and shrinks by up to `skew_size_reduction`; an exit ask is valued
  more.
- Adverse selection (`adverse_selection`): a score in [0, 1] from the price move, flow
  imbalance, one-sided runs, spread, depth, volatility and the markouts of the strategy's
  own fills. It shrinks a new purchase, pauses new purchases on a market and withdraws an
  unfilled entry bid. It never sells inventory and never touches a second leg.
- Fill probability uses prints only. A displayed size that disappears is not a trade, and a
  touch is not a fill.

## A held position

- The unfilled remainder of the first purchase keeps its own price while that price is
  still below the ask and within the reprice band; it is withdrawn at once when the
  position is being sold.
- The held leg is never bought below its cost: no averaging down. The only add is the
  remainder of the first purchase at exactly its original price (`complete_initial_entry`).
- The second leg rests at the opposite touch, inside `max_second_leg_price(average cost)`,
  for the unpaired shares that no ask claims.
- A failed entry screen (spread, liquidity, time to the market's end) stops new purchases.
  It does not stop the second leg or the ask of a position already held.

## Exit (`hybrid_exit.rs`)

Every step, for each market with an unpaired leg, SELL and MERGE are priced for the same
shares as maker orders at the touch, and the better net per share wins. A tie goes to
SELL, which needs no cash. Neither profitable: HOLD, with an optional take-profit ask at
the profit floor.

- SELL needs the best ask at or above `(average cost + minimum profit) / (1 − fee)`.
- MERGE needs the opposite touch inside the second-leg cap. `max_pair_cost` and
  `min_net_edge` are the economics of MERGE only.
- Partial SELL and partial MERGE are normal: a partly filled ask or second leg leaves the
  rest to the next decision.
- Shares are claimed once: live asks on the held leg plus live bids on the missing leg
  never exceed the unpaired shares, orders with a pending cancel included.
- Re-entry after a sale is a new entry decision. `reentry_cooldown_secs` and
  `reentry_below_exit_secs` can restrict it; both are off in the profile.
- Nothing is sold below cost and nothing exits on age. Loss SELL and loss MERGE exist as
  research arms behind `GDSM_RESEARCH_LOSS_EXITS`; the profile does not set `loss_exit`.

## Inventory and slots

| Thing | Definition | Limit |
|---|---|---|
| Active slots | markets with a live bid or a position that needs trading | `max_concurrent_markets` |
| Waiting inventory | positions whose decision is HOLD, with no bid and nothing queued, for `waiting_after_secs` | `maker_quoting.waiting_max_markets` |
| Watched markets | everything the strategy receives books for | `technical_max_markets` |
| Exposure | cost of unpaired inventory plus live entry bids: total, per event group, per market | the exposure limits |

A waiting position frees a market slot, never an exposure limit. It is evaluated on every
book and returns to a slot when an exit becomes profitable. The age of a position never
blocks new purchases and never triggers a sale.

A pair entry reserves cash for both bids. Its exposure is the larger of the two legs: the
other leg completes a pair and does not add directional risk.

## Market selection

`maker_quote::opportunity` takes the entry decision on the candidate's own snapshot and
tape, so discovery and the engine cannot disagree about what is tradable. Its points (up
to 45 of the score) follow the expected efficiency of repeated cycles: fill probability
of the entry, probability and value of the exits, adverse selection, capital and time.

- A candidate with a confident non-positive expected value is not admitted.
- A wide spread without trades earns nothing.
- A pair that can be completed earns nothing by itself.
- No category, tag or market name enters the score.
- The candidate is judged on 24 hours of prints, with the other leg's prints mirrored
  (MINT and MERGE matches), not on the last 15 minutes; the estimate it makes is stored
  as the market's first flow observation at admission. A refusal is journaled with its
  reason (`opportunity_reason_no_flow`, `_no_exit`, `_negative_ev`, ...) and the numbers
  behind it. Neg-risk candidates have their own funnel counts (`neg_risk` in the scan stats).

## The profile

`GET /api/v1/gdsm/profile?bankroll=…` and a create without `config` return
`profiles::adaptive_maker_inventory_config(bankroll)`. At $10,000:

| Setting | Value |
|---|---|
| Cash reserve | 30 % ($7,000 deployable) |
| One order (base) | $50 (0.5 % of the bankroll), minimum $4 |
| Adaptive size | $15 to $250 around the base, by expected result, inside every limit below |
| Neg-risk outcomes | traded (BUY → SELL, HOLD); "Other" placeholder excluded |
| Exposure limits | market 5 % ($500), event group 7.5 % ($750), total 21 % ($2,100) |
| Market slots / waiting / watched | 42 / 21 / 84 |
| Open orders | 126 |
| MERGE ceiling / minimum edge | 0.98 / 0.01 |
| Daily loss stop | 5 % ($500) |
| Entry and quoting | every component on (`MakerQuotingConfig::default()`) |
| Exit | SELL at a profit, MERGE or HOLD; no loss exit |
| Selection | automatic, 300 s pause between scans, market rotation on |

No setting of a stored strategy is migrated. A config stored before the rewrite still
loads: removed fields are ignored and missing blocks read as the defaults.

## Guarantees that did not change

Reservations, cost basis, partial and late fills, the cancel race and its grace, SELL and
MERGE on the same shares, idempotent fills and merges, crash recovery, stale-book and
reconnect handling, tick and post-only compliance, the cash identity, event-driven
execution, the step cache and per-market state rows. See `docs/GDSM-STATE-PERSISTENCE.md`
and `docs/GDSM-EVENT-EXECUTION.md`.

## What it does not do

- No LIVE orders. `CONFIRM_LIVE_TRADING` stays false.
- No taker orders and no crossing.
- No sale below cost, no stop, no exit on age, no averaging down.
- No control of Capture V2. The capture watchlist is independent of the GDSM universe.
