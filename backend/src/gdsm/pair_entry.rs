//! Pair-relative entry (2026-12-16): which leg opens a pair, at what passive price, how many
//! shares, and how much cash has to stay free to complete what is already open.
//!
//! Everything here is opt-in. A stored config without the new fields keeps the earlier
//! behaviour exactly: the cheaper leg opens (`FirstLegSelection::Cheapest`), the price is the
//! passive walk below the touch (`FirstLegQuote::Legacy`), the order is a dollar clip
//! (`pair_sizing = None`) and no completion reserve is held (`completion_reserve_pct = 0`).
//!
//! The ranking of the two legs is a heuristic. Its `quality` factor is an ordinal proxy built
//! from the displayed queue and the prints of one snapshot; it is not a calibrated probability
//! of completion and must not be reported as one.

use std::collections::BTreeSet;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    cheapest_first_leg, dec, fee_on, floor_to_tick, friction, held_unpaired_avg,
    max_second_leg_price, min_d, one, valid_tick, zero, Aggressor, Book, EngineState, GdsmConfig,
    Leg, MarketSnap, OrderSide, Print, MAX_FIRST_LEG_PASSIVE_TICKS,
};

/// Which leg opens a new pair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstLegSelection {
    /// The leg with the lower best bid (the behaviour before 2026-12-16; the control arm).
    #[default]
    Cheapest,
    /// YES and NO are scored as independent candidates (`choose_first_leg`).
    Economics,
}

/// Where a first-leg bid rests relative to its (shaded, post-only) touch bid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstLegQuote {
    /// `first_leg_passive_entry` / `first_leg_passive_ticks`: start at the touch and walk
    /// down until the completion path holds.
    #[default]
    Legacy,
    /// Exactly the touch bid; no entry when the completion path fails there.
    BestBid,
    /// One tick below the touch bid, no further walk.
    BidMinusOne,
    /// Two ticks below the touch bid, no further walk.
    BidMinusTwo,
    /// One tick above the touch bid, only while strictly below the ask and with the
    /// completion path intact. Never applied on top of a shaded touch.
    BidPlusOne,
}

impl FirstLegQuote {
    /// Tick offset from the touch; `None` for the legacy walk.
    pub fn offset_ticks(self) -> Option<i32> {
        match self {
            Self::Legacy => None,
            Self::BestBid => Some(0),
            Self::BidMinusOne => Some(-1),
            Self::BidMinusTwo => Some(-2),
            Self::BidPlusOne => Some(1),
        }
    }

    pub fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }
}

impl FirstLegSelection {
    pub fn is_cheapest(&self) -> bool {
        matches!(self, Self::Cheapest)
    }
}

/// Preferred first-leg price range. Soft: a price outside the range is not refused. For every
/// 0.10 of distance from the range the pair has to be `penalty_per_10c` cheaper than the pair
/// ceiling, so a tail-priced first leg is still opened when the pair edge is large enough.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PriceBand {
    pub min: Decimal,
    pub max: Decimal,
    /// Dollars of pair edge per share required on top of the minimum, per 0.10 outside.
    #[serde(default)]
    pub penalty_per_10c: Decimal,
}

impl PriceBand {
    pub fn distance(&self, price: Decimal) -> Decimal {
        if price < self.min {
            self.min - price
        } else if price > self.max {
            price - self.max
        } else {
            zero()
        }
    }

    pub fn penalty(&self, price: Decimal) -> Decimal {
        self.distance(price) / dec("0.10") * self.penalty_per_10c.max(zero())
    }
}

/// Sizing relative to the full pair instead of a dollar clip on one leg.
///
/// `pair budget = clamp(bankroll × budget_pct / 100, min_budget_usd, max_budget_usd)`,
/// `pair shares = floor(pair budget / maximum pair cost)`, the first leg costs
/// `pair shares × first-leg price` and the completion needs at most
/// `pair shares × maximum second-leg price`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairSizing {
    /// Percent of the configured bankroll budgeted for one full pair.
    pub budget_pct: Decimal,
    pub min_budget_usd: Decimal,
    pub max_budget_usd: Decimal,
    /// Largest share of the displayed bid size near the entry price (the smaller of the two
    /// legs) one first-leg order may be. `0` switches the liquidity cap off.
    #[serde(default)]
    pub liquidity_fraction: Decimal,
}

pub fn validate(cfg: &GdsmConfig) -> Result<(), String> {
    let needs_passive = !cfg.first_leg_quote.is_legacy() || !cfg.first_leg_selection.is_cheapest();
    if needs_passive && !cfg.first_leg_passive_entry {
        return Err(
            "first_leg_quote and first_leg_selection other than the defaults need \
             first_leg_passive_entry = true"
                .into(),
        );
    }
    if let Some(band) = &cfg.first_leg_preferred {
        if band.min <= zero() || band.max >= one() || band.min > band.max {
            return Err("first_leg_preferred must satisfy 0 < min <= max < 1".into());
        }
        if band.penalty_per_10c < zero() {
            return Err("first_leg_preferred.penalty_per_10c must not be negative".into());
        }
    }
    if let Some(pair) = &cfg.pair_sizing {
        if pair.budget_pct <= zero() || pair.budget_pct > dec("100") {
            return Err("pair_sizing.budget_pct must be above 0 and at most 100".into());
        }
        if pair.min_budget_usd <= zero() || pair.max_budget_usd < pair.min_budget_usd {
            return Err("pair_sizing needs 0 < min_budget_usd <= max_budget_usd".into());
        }
        if pair.liquidity_fraction < zero() || pair.liquidity_fraction > one() {
            return Err("pair_sizing.liquidity_fraction must be between 0 and 1".into());
        }
    }
    if cfg.completion_reserve_pct < zero() || cfg.completion_reserve_pct > dec("100") {
        return Err("completion_reserve_pct must be between 0 and 100".into());
    }
    Ok(())
}

fn book(snap: &MarketSnap, leg: Leg) -> &Book {
    match leg {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    }
}

/// The passive first-leg price for `leg`, given its touch bid (already shaded and on tick).
/// One definition for the quote, the reprice target and the leg ranking, so a resting first
/// leg is never repriced toward a price its own placement would not have chosen.
pub fn first_leg_target(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    touch: Decimal,
) -> Option<Decimal> {
    let held = held_unpaired_avg(state, &snap.condition_id, leg);
    let Some(offset) = cfg.first_leg_quote.offset_ticks() else {
        if !cfg.first_leg_passive_entry {
            return Some(touch);
        }
        return super::feasibility::passive_first_leg_limit(
            snap,
            cfg,
            leg,
            touch,
            cfg.first_leg_passive_ticks.min(MAX_FIRST_LEG_PASSIVE_TICKS),
            held,
        );
    };
    let own = book(snap, leg);
    let tick = valid_tick(own.tick_size)?;
    let bid = own.best_bid()?.price;
    let ask = own.best_ask()?.price;
    let base = floor_to_tick(touch, tick);
    // An improvement is only taken from the unshaded touch: Trending, skew and flow shading
    // exist to step back, and improving on top of them would undo that.
    let offset = if offset > 0 && base < floor_to_tick(bid, tick) {
        0
    } else {
        offset
    };
    let limit = base + Decimal::from(offset) * tick;
    if limit <= zero() || limit >= ask {
        return None;
    }
    super::feasibility::assess_passive_first_leg_entry(snap, cfg, leg, limit, zero(), held)
        .feasible
        .then_some(limit)
}

/// `bid_plus_one` only: the resting first-leg bid at `own_limit` stays the target while it
/// still leads the touch by at most one tick, is strictly below the ask and keeps its
/// completion path. Without this the target would be "one tick above the best bid" again as
/// soon as the venue shows our own order as the best bid.
pub fn keep_own_improvement(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    own_limit: Decimal,
) -> Option<Decimal> {
    if cfg.first_leg_quote != FirstLegQuote::BidPlusOne {
        return None;
    }
    let own = book(snap, leg);
    let tick = valid_tick(own.tick_size)?;
    let bid = own.best_bid()?.price;
    let ask = own.best_ask()?.price;
    if own_limit < bid || own_limit > bid + tick || own_limit >= ask {
        return None;
    }
    let held = held_unpaired_avg(state, &snap.condition_id, leg);
    super::feasibility::assess_passive_first_leg_entry(snap, cfg, leg, own_limit, zero(), held)
        .feasible
        .then_some(own_limit)
}

/// One leg judged as the opener of a pair.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FirstLegCandidate {
    pub leg: Leg,
    pub limit: Decimal,
    /// `max_second_leg_price` at this limit, on the opposite book's tick.
    pub second_cap: Decimal,
    /// Where the completing bid would rest now: `min(cap, opposite best bid)`.
    pub expected_second: Decimal,
    /// `1 − (limit + expected_second + friction)`: pair edge per share if completed there.
    pub edge: Decimal,
    /// Ticks between the cap and the opposite best bid (negative: it has to fall first).
    pub slack_ticks: Decimal,
    pub entry_fill: Decimal,
    pub completion_fill: Decimal,
    /// Ordinal proxy in (0, 1]; not a probability.
    pub quality: Decimal,
    pub band_penalty: Decimal,
    pub score: Decimal,
}

/// Displayed-queue proxy for a passive bid of `shares` at `limit`:
/// `(shares + sell prints seen on this leg) / (that + displayed bid size at or above limit)`.
/// 1 with nothing ahead, toward 0 behind a long queue. One snapshot of prints is a thin
/// sample, so this ranks candidates and predicts nothing.
fn fill_proxy(own: &Book, limit: Decimal, leg: Leg, prints: &[Print], shares: Decimal) -> Decimal {
    let ahead: Decimal = own
        .bids
        .iter()
        .filter(|l| l.price >= limit && l.size > zero())
        .map(|l| l.size)
        .sum();
    let sold: Decimal = prints
        .iter()
        .filter(|p| p.leg == leg && p.aggressor == Aggressor::Sell && p.size > zero())
        .map(|p| p.size)
        .sum();
    let ours = shares.max(one()) + sold;
    ours / (ours + ahead)
}

fn evaluate(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    now: i64,
    leg: Leg,
    touch: Decimal,
) -> Option<FirstLegCandidate> {
    let limit = first_leg_target(state, cfg, snap, leg, touch)?;
    let held = held_unpaired_avg(state, &snap.condition_id, leg);
    let avg = held.map_or(limit, |h| h.max(limit));
    let cap = max_second_leg_price(cfg, avg)?;
    let opposite = book(snap, leg.other());
    let opp_tick = valid_tick(opposite.tick_size)?;
    let opp_bid = opposite.best_bid()?.price;
    let opp_ask = opposite.best_ask()?.price;
    let second_cap = floor_to_tick(cap, opp_tick);
    let expected_second = second_cap.min(opp_bid);
    if expected_second <= zero() {
        return None;
    }
    let (yes, no) = match leg {
        Leg::Yes => (limit, expected_second),
        Leg::No => (expected_second, limit),
    };
    let edge = one() - (yes + no + friction(cfg, yes, no));
    let slack_ticks = (second_cap - opp_bid) / opp_tick;
    let readiness = if slack_ticks >= zero() {
        one()
    } else {
        one() / (one() - slack_ticks)
    };
    let shares = reference_shares(cfg, state.capital.bankroll, limit);
    let entry_fill = fill_proxy(book(snap, leg), limit, leg, &snap.trades, shares);
    let completion_fill = fill_proxy(opposite, expected_second, leg.other(), &snap.trades, shares);
    let spread_ticks = (opp_ask - opp_bid) / opp_tick;
    let spread = one() / (one() + (spread_ticks - one()).max(zero()) / dec("10"));
    let horizon = if snap.end_ts > now && cfg.second_leg_window_secs > 0 {
        min_d(
            one(),
            Decimal::from(snap.end_ts - now) / Decimal::from(cfg.second_leg_window_secs),
        )
    } else {
        one()
    };
    let calm = if cfg.max_volatility > zero() {
        one() / (one() + snap.volatility.max(zero()) / cfg.max_volatility)
    } else {
        one()
    };
    // Completion is the constraint (a first leg that never fills costs nothing), so the
    // completing side carries full weight and the entry side half.
    let quality =
        readiness * completion_fill * (one() + entry_fill) / dec("2") * spread * horizon * calm;
    let band_penalty = cfg
        .first_leg_preferred
        .as_ref()
        .map_or(zero(), |band| band.penalty(limit));
    Some(FirstLegCandidate {
        leg,
        limit,
        second_cap,
        expected_second,
        edge,
        slack_ticks,
        entry_fill,
        completion_fill,
        quality,
        band_penalty,
        score: (edge - band_penalty) * quality,
    })
}

/// Result of the first-leg decision for one market.
#[derive(Clone, Debug, PartialEq)]
pub struct FirstLegChoice {
    pub leg: Leg,
    /// `None`: no passive price satisfies the completion path on the chosen leg(s).
    pub limit: Option<Decimal>,
    /// False only when a preferred range is configured and, outside it, the pair edge less
    /// the range penalty is below the minimum pair edge.
    pub score_ok: bool,
    pub candidates: Vec<FirstLegCandidate>,
}

impl FirstLegChoice {
    pub fn note(&self) -> String {
        let parts: Vec<String> = self
            .candidates
            .iter()
            .map(|c| {
                format!(
                    "{:?}: limit={} second<={} edge={} slack_ticks={} quality={} penalty={} score={}",
                    c.leg,
                    c.limit.normalize(),
                    c.expected_second.normalize(),
                    c.edge.normalize(),
                    c.slack_ticks.normalize(),
                    c.quality.round_dp(4).normalize(),
                    c.band_penalty.round_dp(4).normalize(),
                    c.score.round_dp(5).normalize()
                )
            })
            .collect();
        format!(
            "first_leg_choice={:?} (heuristic rank, not a probability) [{}]",
            self.leg,
            parts.join("; ")
        )
    }
}

/// The smallest pair edge the pair checks allow: `1 − min(max_pair_cost, 1 − min_net_edge)`.
pub fn minimum_edge(cfg: &GdsmConfig) -> Decimal {
    one() - min_d(cfg.max_pair_cost, one() - cfg.min_net_edge)
}

/// Pick the leg that opens the pair and its passive price.
///
/// `Cheapest` keeps the earlier rule. `Economics` scores both legs with
/// `score = (edge − range penalty) × quality` and takes the higher. A candidate outside the
/// preferred range is refused only when `edge − penalty` falls below the minimum pair edge; an exact tie goes to the
/// leg with the lower first-leg price (less cash at risk while unpaired). A leg whose passive
/// first-leg check fails now (thin own bid, no completion path) is not a candidate
/// (`first_leg_target`), so the other leg opens the pair when it can. `resting` is the leg
/// that already carries this market's only live first-leg bid, if any.
pub fn choose_first_leg(
    state: &EngineState,
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    now: i64,
    yes_touch: Decimal,
    no_touch: Decimal,
    resting: Option<Leg>,
) -> FirstLegChoice {
    let touch = |leg: Leg| match leg {
        Leg::Yes => yes_touch,
        Leg::No => no_touch,
    };
    if cfg.first_leg_selection.is_cheapest() {
        let leg = cheapest_first_leg(snap);
        return FirstLegChoice {
            leg,
            limit: first_leg_target(state, cfg, snap, leg, touch(leg)),
            score_ok: true,
            candidates: vec![],
        };
    }
    // A first-leg bid already rests on one leg: only that leg is a candidate. If it stops
    // qualifying, the reprice path cancels it and both legs compete again on a later step.
    let candidates: Vec<FirstLegCandidate> = [Leg::Yes, Leg::No]
        .into_iter()
        .filter(|leg| resting.is_none_or(|held| held == *leg))
        .filter_map(|leg| evaluate(state, cfg, snap, now, leg, touch(leg)))
        .collect();
    let best = candidates
        .iter()
        .fold(None::<&FirstLegCandidate>, |best, c| match best {
            None => Some(c),
            Some(b) if c.score > b.score || (c.score == b.score && c.limit < b.limit) => Some(c),
            keep => keep,
        });
    match best {
        Some(b) => FirstLegChoice {
            leg: b.leg,
            limit: Some(b.limit),
            score_ok: b.band_penalty <= zero() || b.edge - b.band_penalty >= minimum_edge(cfg),
            candidates: candidates.clone(),
        },
        None => FirstLegChoice {
            leg: resting.unwrap_or_else(|| cheapest_first_leg(snap)),
            limit: None,
            score_ok: true,
            candidates,
        },
    }
}

// ---- sizing ---------------------------------------------------------------------------

/// Dollar budget of one full pair, when pair sizing is configured.
pub fn pair_budget(cfg: &GdsmConfig, bankroll: Decimal) -> Option<Decimal> {
    let pair = cfg.pair_sizing.as_ref()?;
    let raw = bankroll.max(zero()) * pair.budget_pct / dec("100");
    Some(raw.max(pair.min_budget_usd).min(pair.max_budget_usd))
}

/// The most a completed pair may cost per share before fees are added back:
/// `min(max_pair_cost, 1 − min_net_edge)` less friction. `None` when no pair can be economic.
pub fn max_pair_cost_per_share(cfg: &GdsmConfig) -> Option<Decimal> {
    max_second_leg_price(cfg, zero())
}

/// Shares used for depth and queue estimates before the order is sized exactly.
pub fn reference_shares(cfg: &GdsmConfig, bankroll: Decimal, limit: Decimal) -> Decimal {
    if limit <= zero() {
        return zero();
    }
    let by_clip = (cfg.max_clip_usd / limit).floor();
    match (pair_budget(cfg, bankroll), max_pair_cost_per_share(cfg)) {
        (Some(budget), Some(cost)) if cost > zero() => min_d((budget / cost).floor(), by_clip),
        _ => by_clip,
    }
}

/// How a first-leg order was sized from the pair budget.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PairSize {
    pub shares: Decimal,
    pub pair_budget_usd: Decimal,
    pub max_pair_cost: Decimal,
    /// `shares × max second-leg price`: the most the completion can cost.
    pub completion_budget_usd: Decimal,
    /// Shares allowed by `liquidity_fraction`, when the cap is on.
    pub liquidity_cap: Option<Decimal>,
}

fn displayed_near(own: &Book, price: Decimal) -> Decimal {
    let Some(tick) = valid_tick(own.tick_size) else {
        return zero();
    };
    let floor = price - dec("2") * tick;
    own.bids
        .iter()
        .filter(|l| l.price >= floor && l.size > zero())
        .map(|l| l.size)
        .sum()
}

/// First-leg shares from the pair budget: `floor(budget / maximum pair cost)`, then the
/// per-order dollar cap (`max_clip_usd`) and the displayed-liquidity cap. Cash, deployed
/// room and the completion reserve are applied by the caller.
pub fn first_leg_pair_size(
    cfg: &GdsmConfig,
    snap: &MarketSnap,
    leg: Leg,
    limit: Decimal,
    budget: Decimal,
) -> Option<PairSize> {
    let pair = cfg.pair_sizing.as_ref()?;
    let max_pair_cost = max_pair_cost_per_share(cfg).filter(|c| *c > zero())?;
    if limit <= zero() {
        return None;
    }
    let mut shares = (budget / max_pair_cost).floor();
    shares = min_d(shares, (cfg.max_clip_usd / limit).floor());
    let second_cap = max_second_leg_price(cfg, limit).unwrap_or(zero());
    let liquidity_cap = if pair.liquidity_fraction > zero() {
        let own = displayed_near(book(snap, leg), limit);
        let opposite_px = book(snap, leg.other())
            .best_bid()
            .map(|l| l.price.min(second_cap))
            .unwrap_or(zero());
        let opposite = displayed_near(book(snap, leg.other()), opposite_px);
        let cap = (min_d(own, opposite) * pair.liquidity_fraction).floor();
        shares = min_d(shares, cap);
        Some(cap)
    } else {
        None
    };
    Some(PairSize {
        shares: shares.max(zero()),
        pair_budget_usd: budget,
        max_pair_cost,
        completion_budget_usd: shares.max(zero()) * second_cap,
        liquidity_cap,
    })
}

// ---- completion reserve ---------------------------------------------------------------

/// Cash still needed, at the worst allowed second-leg price, to complete everything that is
/// open or resting, less the cash already reserved by live completing bids.
///
/// Per market and per leg `L`: unpaired shares on `L` at `max_second_leg_price(average)`, plus
/// every live buy on `L` that would add unpaired inventory at `max_second_leg_price(limit)`,
/// less the reserve of live buys on the opposite leg (they are the completion, and their cash
/// is already out of `available`). A market contributes the larger of its two legs, so the two
/// bids of a paired entry are not counted twice. `extra` adds a prospective first-leg order.
pub fn completion_need(
    state: &EngineState,
    cfg: &GdsmConfig,
    extra: Option<(&str, Leg, Decimal, Decimal)>,
) -> Decimal {
    let mut ids: BTreeSet<&str> = state.markets.keys().map(String::as_str).collect();
    for o in state.orders.iter().filter(|o| o.live()) {
        ids.insert(o.condition_id.as_str());
    }
    if let Some((cid, ..)) = extra {
        ids.insert(cid);
    }
    let mut total = zero();
    for cid in ids {
        let inv = state.markets.get(cid);
        let unpaired = |leg: Leg| inv.map_or(zero(), |m| m.unpaired(leg));
        let live_buys = |leg: Leg| {
            state.orders.iter().filter(move |o| {
                o.condition_id == cid && o.leg == leg && o.side == OrderSide::Buy && o.live()
            })
        };
        let leg_net = |leg: Leg| {
            let held = unpaired(leg);
            let held_avg = inv.filter(|_| held > zero()).map(|m| m.avg(leg));
            let cap_at = |price: Decimal| {
                let avg = held_avg.map_or(price, |h| h.max(price));
                max_second_leg_price(cfg, avg).unwrap_or(zero())
            };
            let mut need = held_avg.map_or(zero(), |avg| {
                held * max_second_leg_price(cfg, avg).unwrap_or(zero())
            });
            // A buy on `leg` adds unpaired inventory unless the opposite leg is the heavy one.
            if unpaired(leg.other()) <= zero() {
                for o in live_buys(leg) {
                    need += o.remaining() * cap_at(o.limit);
                }
                if let Some((ecid, eleg, shares, limit)) = extra {
                    if ecid == cid && eleg == leg {
                        need += shares * cap_at(limit);
                    }
                }
            }
            let mut cover: Decimal = live_buys(leg.other()).map(|o| o.reserved_usd).sum();
            if let Some((ecid, eleg, shares, limit)) = extra {
                // The prospective order is itself the completion of what rests opposite it.
                if ecid == cid && eleg == leg.other() {
                    cover += shares * limit;
                }
            }
            (need - cover).max(zero())
        };
        total += leg_net(Leg::Yes).max(leg_net(Leg::No));
    }
    total
}

/// Largest first-leg order (in shares, at most `shares`) that leaves `completion_reserve_pct`
/// of the completion need free after its own reserve: `room − cost ≥ pct × need`.
///
/// `room` is the smaller of free cash and room under `max_deployed_usd`. With the reserve
/// switched off (`0`) the size is returned unchanged.
pub fn shares_within_completion_reserve(
    state: &EngineState,
    cfg: &GdsmConfig,
    condition_id: &str,
    leg: Leg,
    limit: Decimal,
    shares: Decimal,
    room: Decimal,
) -> Decimal {
    let pct = cfg.completion_reserve_pct / dec("100");
    if pct <= zero() || shares <= zero() {
        return shares;
    }
    let cost_per_share = limit + fee_on(limit, cfg.fee_bps);
    let fits = |n: Decimal| {
        let need = completion_need(state, cfg, Some((condition_id, leg, n, limit)));
        room - n * cost_per_share + dec("0.0000001") >= pct * need
    };
    if fits(shares) {
        return shares;
    }
    // Linear bound: the need grows by at most `cap` per share, so this size always fits.
    let base = completion_need(state, cfg, None);
    let held = held_unpaired_avg(state, condition_id, leg);
    let cap = max_second_leg_price(cfg, held.map_or(limit, |h| h.max(limit))).unwrap_or(zero());
    let per_share = cost_per_share + pct * cap;
    if per_share <= zero() {
        return zero();
    }
    min_d(shares, ((room - pct * base) / per_share).floor()).max(zero())
}
