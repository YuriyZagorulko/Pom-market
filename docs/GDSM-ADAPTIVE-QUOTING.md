# GDSM adaptive maker quoting

Status: implemented locally on 2026-12-18, PAPER only, not committed and not deployed.
This is the entry and quoting part of the one GDSM strategy, described as a whole in
`docs/GDSM-ADAPTIVE-MAKER-INVENTORY.md`. It is on in the profile and in the defaults of
`MakerQuotingConfig`. Code: `backend/src/gdsm/maker_quote.rs`. Tests:
`maker_quote_scenarios.rs`, `strategy_validation.rs`
(offline arm comparison), `state_persistence_db_tests.rs` (database). Research and
validation: `reports/validation/GDSM-MAKER-EXECUTION-RESEARCH.md`,
`reports/validation/GDSM-NEW-STRATEGY-VALIDATION.md`.

## What it is

One block of the strategy config, `maker_quoting`. It decides whether a market is bought,
which leg, at what price and in what size, and it prices the exit ask:

| Decision | Rule |
|---|---|
| Whether to buy, and which leg | expected value over SELL, MERGE and HOLD for each leg; both legs when their bids close a pair inside the MERGE ceiling |
| Price of an entry bid | the best bid, or another allowed price with a better expected result |
| Size of an entry bid | the order size, times a multiplier in (0, 1] from inventory skew and adverse selection |
| Price of a profitable exit ask | the best ask when it clears the profit floor, or a tick inside the spread, never under the floor |
| Whether a held position takes a market slot | not while it has no profitable exit and no order |

Every order stays a post-only limit order on the tick. The block never crosses the book,
never sells at a loss, never exits on age, never adds to a position below its cost and
never sells inventory because a score is high. The exit engine (`docs/GDSM-HYBRID-EXIT.md`)
decides SELL, MERGE or HOLD; this block prices the ask it places.

A purchase does not need a pair that can be completed. `require_merge_path` restores that
old rule for research comparison only; no profile sets it.

## Components

Each component has its own switch, used by the ablation arms of the validation
(`profiles::ResearchArm`). `MakerQuotingConfig::default()` has all of them on;
`MakerQuotingConfig::mechanics()` has the valuation off and is the base of the engine's
mechanics tests.

| Setting | Effect |
|---|---|
| `adaptive_price` | choose the bid and the exit ask among several prices by expected value |
| `refuse_negative_ev` | place no entry bid whose best allowed price has a non-positive expected value or no observed way out |
| `inventory_skew` | step a new purchase back and shrink it as exposure limits fill; value an exit more |
| `adverse_selection` | smaller and more conservative bids, a pause of new entries, withdrawal of an unfilled entry bid |
| `opportunity_scoring` | discovery orders candidates by expected efficiency and refuses a confident non-positive one |
| `complete_initial_entry` | re-post the unfilled remainder of a market's first purchase at its original price |
| `waiting_max_markets` > 0 | positions without a profitable exit and without orders stop taking a market slot |

## Fill probability

A transparent statistical model, no machine learning.

- Per market and leg the engine keeps exponentially decayed counters of sell-aggressor and
  buy-aggressor prints (count and volume) over two half-lives: `flow_half_life_secs`
  (default one hour) and six times that. Each print is counted once: a watermark of the
  newest print time and how many prints of that second were counted survives repeated
  tapes and restarts.
- A leg's tape includes the other leg's prints mirrored (`maker_quote::leg_prints`): a
  taker buying NO at `q` is matched against YES bids at `1 − q` or more by minting, and a
  taker selling NO at `q` against YES asks at `1 − q` or less by merging. The CTF
  Exchange runs all three match types (COMPLEMENTARY, MINT, MERGE), and the public tape
  has one row per match, the taker's. On the bot's markets 72 % of maker BUY fills by
  count (80 % by volume) were MINT matches (2026-12-19, Data API maker rows).
- The rate (`LegFlow::estimate`) is the long-run rate; it is raised to the recent rate
  only when the recent rate's lower bound is above it, and after a long silence it is
  capped at three prints over the silence. The observation starts at the start of the
  tape read (15 minutes for a paper read, 24 hours for a selection candidate,
  `MarketSnap.tape_since`), never at the oldest print, so a few prints seen in the first
  minute are not read as a burst. The diag reports the basis (`long`, `recent_higher`,
  `silence_cap`, `strategy_prior`, `none`).
- Fills of an order are modelled as a Poisson stream of prints of the mean observed size.
  An order fills only after the displayed size ahead of it at its price has traded. A bid
  inside the spread has no displayed queue.
- The probability is reported at every horizon in `fill_horizons_secs` (default 1, 5, 15
  and 60 minutes). Decisions use the horizon `decision_horizon_secs` with the trade rate
  lowered by one standard error (`rate × (1 − 1/√n)`), so few prints mean a low
  probability, and one print means zero.
- Fewer than four decayed prints on the leg: the estimate is marked uncertain; it is
  still used, at its lower rate. With one print or none there is no usable estimate: no
  improved price, and the standard quote is followed (`min_flow_samples` was removed on
  2026-12-19).
- A displayed size that disappears from the book is not a trade and changes nothing.
  Only prints move the counters.
- **Paper fills from a print (2026-12-19).** The Data API reports one row per taker order
  (one transaction); its maker rows sum to the taker's size (1,401 of 1,401 transactions
  of six markets over 24 hours). A taker that swept several levels is reported at its
  volume-weighted price, between ticks (421 of those 1,401). `engine::print_on_tick`:
  a price within 1 % of a tick is that tick; an average on the far side of a resting
  order's limit fills it only past the queue ahead, as a print at the limit (never the
  whole taker size as a trade-through); an average that does not cross the limit fills
  nothing (counter `prints_sweep_average`). Every row of one transaction shares the
  taker's one size across all orders it reaches, and one transaction fills an order once.
  The rule applies only to a print identified by its transaction (`print_tx`, the Data API
  id); a print without one (a replay trade, a fixture) keeps the earlier through/at-limit
  rule, because its price may sit between ticks for another reason (replay slippage).
- The second leg and the take-profit ask are priced by the same estimates
  (`decide_second_leg`, `decide_sell`); see `docs/GDSM-HYBRID-EXIT.md`.
- Every placed bid and exit ask stores its predicted any-fill and full-fill probability
  (`FillPrediction`). The prediction lives until its horizon even when its order fills
  earlier, and is then counted in one of five buckets (`maker_stats.calibration`,
  `calibration_sell`). An order withdrawn unfilled before its horizon is a censored
  observation: it counts `1 − (1 − p)^(watched / horizon)` expected fills, not a miss. The
  summary reports realised over expected fills and whether at least 30 orders were
  scored. Before 2026-12-19 a prediction was dropped when its order left the book, so only
  slow fills and orders that ran to their horizon were scored.

## Adverse selection

A score in [0, 1] per market and leg, a weighted sum of seven parts, each in [0, 1]:

| Part | Weight | Meaning |
|---|---|---|
| price move | 0.25 | the mid moved against the bid over the last five minutes (three ticks = 1) |
| flow imbalance | 0.20 | recent volume is one-sided against the bid |
| one-sided run | 0.10 | consecutive prints of the side that fills the bid (five = 1) |
| spread widening | 0.10 | the spread against its 30-minute average |
| depth loss | 0.10 | top-of-book bid size against its 30-minute average |
| volatility rise | 0.10 | 5-minute against 6-hour variance |
| own markout | 0.15 | this market's own fills lost value a minute later (two ticks = 1) |

Actions, by threshold:

- `toxicity_reduce_at` (0.35): a new first leg is smaller (up to `max_size_reduction`), is
  not improved above the best bid, and steps one tick back.
- `toxicity_pause_at` (0.6): no new first leg on that market for `toxicity_pause_secs`.
  The pause holds for every path that places a first leg, queued replacements included.
- `toxicity_cancel_at` (0.8): an unfilled first-leg bid on that leg is withdrawn
  (`CANCEL_ADVERSE_SELECTION`).

A second leg is never paused, shrunk or withdrawn by this, and nothing owned is sold.

Signed markout is measured after every fill at `markout_horizons_secs` (default 1 s, 5 s,
30 s, 1 min, 5 min, 15 min, 1 h): against the fill price and against the mid at the fill.
A horizon is sampled from the first usable book at or after it; a book that arrives too
late is counted as missed, not guessed.

## Expected value

For every allowed price of an entry bid, a filled share has three outcomes over
`cycle_horizon_secs` (or the time to the market's end):

```
EV per share = P(sell) × sell net + P(merge) × merge net + P(hold) × hold value
               − adverse cost − carry − price
efficiency   = expected filled share × EV per share / capital per share / days of the cycle
```

- SELL: a maker ask at or above the exit engine's profit floor fills. Its probability
  comes from the buy-aggressor prints of the leg and the queue at the ask.
- MERGE: the second leg fills at or below its cap (`max_pair_cost`, `min_net_edge`). Its
  probability comes from the sell-aggressor prints of the other leg. The capital of this
  route includes the second leg.
- HOLD: neither. The share is worth its mid less a charge for price risk
  (`risk_aversion × σ` over the horizon).
- `adverse cost` is the market's own measured markout once it has five fills, otherwise
  the score times half the spread.
- `carry` is `opportunity_cost_bps_per_day` on the capital for the length of the cycle.
- A market without prints of its own starts from `flow_prior_prints` of the strategy's
  average flow, so the first decision is not made from nothing. A market admitted by
  selection starts from the day of prints it was judged on (`seed_market`). The average applies
  only to a leg watched for less than ten minutes (`PRIOR_MIN_OBSERVED_SECS`): a leg
  watched longer has its own rate, zero included. An observed silence is never replaced
  by the average, so an exit through a leg that does not trade is not counted
  (2026-12-19: before, a silent opposite leg made a MERGE exit look certain over the
  24-hour cycle and justified a directional purchase).

## Adaptive size

`maker_quote::entry_size` sizes a new first purchase (never a completing second leg, never
a purchase below cost). Settings: `adaptive_size`, `size_min_usd` (15), `size_max_usd`
(250, and in the profile at most five orders and the market's unpaired limit),
`size_confident_samples` (16), `size_max_depth_share` (1).

```
for each size S on the grid  {min, base/2, base, 1.5, 2, 3, 4, 5 × base, max}:
  F = shares(S) × fill share(S)            (lower-rate Poisson fill share inside the horizon)
  x = 1 − (1 − P_sell(F)) × (1 − P_merge(F))
  V = F × [x × (exit net − adverse − p) + (1 − x) × (hold − p) − carry]
      − carry on the cash the unfilled part holds while it waits
ceiling = min(uncertainty ceiling, displayed bid depth × size_max_depth_share × p,
              cash, max_deployed_usd, market / event-group / total unpaired room)
uncertainty ceiling = base below 4 prints; rising linearly to size_max_usd at 16
size = argmax V among sizes ≤ ceiling with V > 0; then × the toxicity / skew multiplier (≤ 1)
```

A larger order fills a smaller share in the same time and needs more of the exit flow, so
size stops growing where the expected result does. No positive size → no order
(`REJECT_QUOTE_ADAPTIVE_SIZE`). The decision (base, chosen, ceiling, reasons and every
option) is on the buy diag; counters `size_above_base`, `size_at_base`,
`size_below_base`, `size_refused`.

## Depth and neg-risk markets

- Depth and spread are judged per leg (`engine::leg_tradable`): a leg trades when its
  spread is at most `max_spread` and its bid holds `min_depth_usd`, or at least
  `min_depth_order_multiple` smallest orders and 0.2 × `min_depth_usd`. A purchase needs
  its own leg tradable; MERGE as a route also needs the other leg. A market is screened
  out only when neither leg trades.
- Neg-risk outcomes (`neg_risk_trading`, on in the profile) trade as binary markets:
  BUY → SELL and HOLD. No MERGE, no second-leg bid, no conversion; every outcome of an
  event shares the event-group limit. The "Other" placeholder of an augmented event
  (`negRiskOther`) is excluded: what it pays for changes as outcomes are added.

The choice is not "profit times fill probability": a bid a tick higher fills more often
and earns a tick less on every share, and both enter the number.

Rules around the number:

- The best bid is kept unless another price is better by `min_advantage_pct` (25 %).
- A resting bid is kept unless another price is better by `min_reprice_advantage_pct`
  (50 %) and the bid is older than `reprice_min_age_secs`. A cancel gives up the place in
  the queue. A bid left above the best bid (the market fell away from it) is judged like
  a new order, so it is not kept above the touch.
- Without a confident estimate, or with `adaptive_price` off, the target is the best bid
  after skew and risk.
- A bid is not raised above the best bid when the adverse-selection score is elevated or
  when the strategy's own bid already leads. A bid is never raised just to be first.
- Improvement is at most `max_improve_ticks` (1) above the best bid and stays below the
  ask. Passive prices go down to `max_passive_ticks` (2) below the best bid.
- With `refuse_negative_ev`, no entry bid is placed when the best allowed price has a
  non-positive expected value (`REJECT_QUOTE_EXPECTED_VALUE`, code `negative_ev`), or when
  the probability of a profitable SELL or MERGE is below `min_exit_probability` (code
  `no_exit`). The second rule is the guard against directional buying: a market that only
  falls offers neither exit and is not bought.
- A bid that would complete a pair is bound by the MERGE economics; a first purchase is
  not. Exposure limits, cash and market slots bind every bid.
- When both legs have a price and their two bids close a pair inside the MERGE ceiling,
  both are placed (a pair entry). Otherwise the leg with the higher efficiency is bought.

The exit ask is chosen the same way among the best ask, up to `sell_improve_ticks` below
it and up to `max_passive_ticks` above it, by the gain over holding per day of waiting.
It never goes under the profit floor and never to or under the best bid. SELL against
MERGE is decided by the exit engine at the touch prices.

Smart replacement, stale-book and reconnect handling, late-print grace and the cancel race
rules are unchanged: the block only changes the target price they work towards.

## Inventory skew

`utilisation` is the largest of: total exposure over its limit, the market's event
group over its limit, the market over its limit. As it grows from 0 to 1:

- a new purchase steps back up to `skew_max_ticks` below the best bid;
- its size is multiplied down to `1 − skew_size_reduction`;
- holding is worth up to `skew_max_ticks` less per share when an exit ask is priced, so a
  nearer ask becomes more attractive. The profit floor still holds.

It never raises a bid, never crosses, and never sells at a loss.

## Completing the first purchase

When the first bid of a market fills partly and its remainder is later withdrawn, the
position stays smaller than planned. With `complete_initial_entry`:

- the first fill records the plan: leg, share count and price of that order
  (`Inventory.entry`, durable);
- the missing shares may be re-posted on the same leg at exactly that price;
- only while the best bid is not more than a tick below it, inside
  `entry_completion_secs`, while nothing of the position is being sold, no bid on that leg
  rests, and the market is not paused or elevated for adverse selection;
- the bid still needs room in every exposure limit and cash.

A lower price would average down and a higher one would exceed the agreed budget; both
stay refused.

## Slots and waiting inventory

Four things are counted separately:

| Thing | Definition | Limit |
|---|---|---|
| Active trading slots | markets with a live bid or a position that needs trading (`slots::occupied_markets`) | `max_concurrent_markets` |
| Waiting inventory | one-sided positions whose exit decision is HOLD, with no bid and nothing queued, for `waiting_after_secs` | `waiting_max_markets` |
| Watched markets | everything the strategy receives books for | `technical_max_markets` |
| Financial exposure | cost of unpaired inventory plus live entry bids, in total, per event group, per market | the exposure limits |

A waiting position keeps its take-profit ask, is evaluated on every book, and stays in
every exposure limit. It returns to a slot the moment an exit becomes profitable or an
order is placed for it; completing a position has priority over opening a new one, so the
slot count can be over its limit for a moment and new first legs then wait. Because the
exposure limits do not move, freeing slots cannot grow the unpaired inventory beyond what
was already allowed. Age alone never moves a position and never blocks new purchases.

## Market opportunity

`maker_quote::opportunity` takes the entry decision on a candidate's own snapshot and
tape: the same `decide_entry` the engine runs, so discovery and trading cannot disagree
about what is tradable.

- Its expected efficiency is the largest part of the score candidates are ordered by
  (`CandidateEvaluation::rank_score`).
- A candidate the entry decision refuses with a confident estimate is not admitted
  (`opportunity_negative_expected_value`).
- Without enough prints the estimate is uncertain and earns nothing. A wide spread with no
  trades therefore earns nothing.
- A pair that can be completed earns nothing by itself.
- No category, tag or market name enters the score.

## State and persistence

| State | Where | Class |
|---|---|---|
| flow counters, book averages, pending markouts, predictions, pause, last decisions | `EngineState.maker_markets[cid]` | reconstructible observation, in the market's small `o:<cid>` row |
| strategy counters, markouts by horizon, calibration | `EngineState.maker_stats` | reconstructible, in the core |
| plan of the first purchase | `Inventory.entry` | durable, in the market's `m:<cid>` row |
| waiting flag | `Inventory.waiting` | durable, in the market's `m:<cid>` row |

- An observation never forces a transaction; it is saved with the next one or by the
  timed flush (`GDSM_STATE_FLUSH_SECS`). A hard crash loses at most that many seconds of
  observations, a pause included.
- Everything is bounded per market: 16 pending markouts, 8 predictions, two decisions.
  A decision is stored when its price or outcome changes and otherwise at most once a
  minute. Markets without a book for a day are dropped once more than 256 are observed.
- No table, no migration and no history row was added.

## Interface and API

- Settings: the `maker_quoting` object of the strategy config, validated on create, patch
  and start (`maker_quote::validate`). The strategy page has a form for it.
- `GET /api/v1/gdsm/{id}/maker`: settings, active slots and waiting inventory, the last
  bid and ask decision of every market with all alternatives (price, queue, fill
  probability by horizon, expected value, efficiency, why a price is not allowed), the
  SELL/MERGE/HOLD decision and its reason, execution aggregates (decisions, fills at the
  limit and through it, wait to the first fill, markouts, calibration) and the realized
  result by mechanism. `GET /api/v1/admin/gdsm/{id}/maker` is the same for the admin desk.
- The same response carries `performance`: realized and unrealized P&L, MTM equity,
  bought and sold notional, turnover, capital turnover and net P&L per unit of turnover.
  It is computed from the state on request; nothing is written for it.
- `GET /api/v1/gdsm/profile?bankroll=…` returns the profile; a create without `config`
  uses it.

## Profile

`profiles::adaptive_maker_inventory_config(bankroll)`, the only profile. See
`docs/GDSM-ADAPTIVE-MAKER-INVENTORY.md` for its values.

## What it does not do

- No LIVE orders. PAPER only.
- No taker orders, no crossing, no price improvement for its own sake.
- No loss exit, no stop, no age-based exit, no averaging down.
- No purchase without an observed way out (`no_exit`), and no purchase that takes a market,
  an event group or the strategy over its exposure limit.
- It does not know its true place in the queue. The displayed size at a price is an upper
  estimate for a bid that joins it; nothing is known about hidden or cancelled size.
