//! Offline comparison of the strategy against itself with one component or one parameter
//! changed (`profiles::ResearchArm`), on a seeded synthetic market with a microstructure.
//!
//! Not a market replay and not evidence of a market return. What the generator has:
//!
//! * markets differ in trade frequency, spread, depth, volatility and in how much of
//!   their flow is informed; none of these is tied to another, so a wide spread says
//!   nothing about the flow;
//! * a price move is known one step ahead and, with the market's informed share, prints
//!   on the side that is about to lose arrive before it: bids are hit before the price
//!   falls;
//! * every arm has market slots and a bounded universe, and markets are admitted by the
//!   real candidate evaluation (`selection::evaluate_candidate`, `auto_add_eligible`) on a
//!   15-minute tape, so opportunity scoring and waiting inventory have something to act on.
//!
//! Every arm sees the same books and prints; what an arm is offered differs only through
//! its own admissions. Fills come from the engine's conservative PAPER model: a print at
//! the limit fills only after the displayed queue, a touch is not a fill.
//!
//! Run (release):
//! `GDSM_STRATEGY_VALIDATION_SPLIT=research GDSM_STRATEGY_VALIDATION_OUT=/path/out.json \
//!  cargo test --release --lib gdsm::engine::strategy_validation -- --ignored --nocapture`

use super::*;
use crate::gdsm::hybrid_exit::{buy_claims, sell_claims};
use crate::gdsm::metrics;
use crate::gdsm::profiles::{research_config, ResearchArm};
use crate::gdsm::selection::{auto_add_eligible, evaluate_candidate, EvaluateInput};
use crate::gdsm::ListedMarket;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    /// True with probability `permille / 1000`.
    fn chance(&mut self, permille: u64) -> bool {
        self.below(1000) < permille
    }
}

const START: i64 = 1_800_000_000;
const STEP_SECS: i64 = 300;
const DAY: i64 = 86_400;
const TAPE_SECS: i64 = 900;
const SCAN_EVERY_STEPS: i64 = 2;
/// A market without a position and without a fill for this long leaves the universe.
const ROTATE_AFTER_SECS: i64 = 6 * 3600;

#[derive(Clone, Copy)]
struct Scenario {
    name: &'static str,
    /// Multiplier of every market's uninformed print rate, percent.
    flow_pct: u64,
    /// Multiplier of every market's informed share, percent.
    informed_pct: u64,
    fee_bps: i32,
    /// Markets generated at once.
    pool: usize,
    /// Market slots of every arm from B on (A keeps its own number, capped by this).
    slots: u32,
    /// Performance runs only: give every arm exactly `slots` slots and put every
    /// generated market into its universe, so each step handles `pool` markets.
    force_slots: bool,
}

const SCENARIOS: [Scenario; 5] = [
    Scenario {
        name: "base",
        flow_pct: 100,
        informed_pct: 100,
        fee_bps: 0,
        pool: 60,
        slots: 24,
        force_slots: false,
    },
    Scenario {
        name: "toxic_flow",
        flow_pct: 100,
        informed_pct: 220,
        fee_bps: 0,
        pool: 60,
        slots: 24,
        force_slots: false,
    },
    Scenario {
        name: "thin_flow",
        flow_pct: 40,
        informed_pct: 100,
        fee_bps: 0,
        pool: 60,
        slots: 24,
        force_slots: false,
    },
    Scenario {
        name: "fee_50bps",
        flow_pct: 100,
        informed_pct: 100,
        fee_bps: 50,
        pool: 60,
        slots: 24,
        force_slots: false,
    },
    Scenario {
        name: "tight_slots",
        flow_pct: 100,
        informed_pct: 100,
        fee_bps: 0,
        pool: 80,
        slots: 12,
        force_slots: false,
    },
];

struct Market {
    id: String,
    group: String,
    /// YES fair value in cents, 3..=97.
    fair: i64,
    /// The move of the next step, known to informed traders now.
    pending: i64,
    yes_wins: bool,
    end_ts: i64,
    /// Chance of an uninformed print on a leg in one step, per mille.
    rate: u64,
    /// Chance that a pending move is traded on before it happens, per mille.
    informed: u64,
    /// Chance of a move in one step, per mille.
    vol: u64,
    spread: i64,
    depth: u64,
    tape: VecDeque<Print>,
}

fn new_market(serial: &mut u64, now: i64, rng: &mut Lcg, sc: &Scenario) -> Market {
    *serial += 1;
    let fair = 12 + rng.below(77) as i64;
    // Log-uniform rate: 10 to 600 per mille a step (0.12 to 7 prints an hour and leg).
    // Production paper orders of 2026-12-18 waited a median 93 minutes for a first fill.
    let rate = (10.0 * (600.0f64 / 10.0).powf(rng.below(1000) as f64 / 1000.0)) as u64;
    Market {
        id: format!("m{serial}"),
        group: format!("g{}", *serial / 4),
        fair,
        pending: 0,
        yes_wins: (rng.below(100) as i64) < fair,
        end_ts: now + (5 + rng.below(20) as i64) * DAY,
        rate: (rate * sc.flow_pct / 100).clamp(1, 900),
        informed: (rng.below(450) * sc.informed_pct / 100).min(950),
        vol: [12, 30, 70, 150][rng.below(4) as usize],
        spread: 1 + rng.below(5) as i64,
        depth: 40 + rng.below(12) * rng.below(120),
        tape: VecDeque::new(),
    }
}

/// Apply the pending move and draw the next one.
fn advance(m: &mut Market, now: i64, rng: &mut Lcg) {
    m.fair = (m.fair + m.pending).clamp(3, 97);
    let steps_left = ((m.end_ts - now) / STEP_SECS).max(1) as u64;
    m.pending = if rng.below(steps_left) < 6 {
        // The closer the end, the more often the price moves to the outcome.
        if m.yes_wins {
            1
        } else {
            -1
        }
    } else if rng.chance(m.vol) {
        // One move in four is a jump of two or three ticks.
        let size = if rng.below(4) == 0 {
            2 + rng.below(2) as i64
        } else {
            1
        };
        if rng.below(2) == 0 {
            size
        } else {
            -size
        }
    } else {
        0
    };
}

fn level(cents: i64, size: u64) -> Level {
    Level {
        price: Decimal::new(cents, 2),
        size: Decimal::from(size),
    }
}

/// One step of a market: its books and the prints of this step. Returns the snapshot
/// with this step's prints; the market's 15-minute tape is kept on the side.
fn snap_for(m: &mut Market, now: i64, seq: &mut u64, rng: &mut Lcg) -> MarketSnap {
    let spread = m.spread + (rng.below(4) == 0) as i64;
    let yes_bid = (m.fair - (spread + 1) / 2).clamp(1, 97);
    let yes_ask = (yes_bid + spread).min(99);
    let skew = (rng.below(3) == 0) as i64;
    let no_bid = (100 - yes_ask - skew).clamp(1, 97);
    let no_ask = (100 - yes_bid).clamp(no_bid + 1, 99);
    let depth = m.depth;
    let book = |bid: i64, ask: i64, rng: &mut Lcg| Book {
        bids: vec![
            level(bid, depth / 2 + rng.below(depth)),
            level((bid - 1).max(1), depth + rng.below(depth)),
            level((bid - 2).max(1), 2 * depth),
        ],
        asks: vec![
            level(ask, depth / 2 + rng.below(depth)),
            level((ask + 1).min(99), depth + rng.below(depth)),
            level((ask + 2).min(99), 2 * depth),
        ],
        tick_size: dec("0.01"),
    };
    let yes = book(yes_bid, yes_ask, rng);
    let no = book(no_bid, no_ask, rng);
    let mut trades = vec![];
    let mut print = |leg: Leg, sell: bool, cents: i64, size: u64, seq: &mut u64| {
        *seq += 1;
        trades.push(Print {
            id: format!("{}-{seq}", m.id),
            leg,
            price: Decimal::new(cents.clamp(1, 99), 2),
            size: Decimal::from(size),
            ts: now - 1,
            aggressor: if sell {
                Aggressor::Sell
            } else {
                Aggressor::Buy
            },
        });
    };
    // Informed flow: the side that is about to lose is sold, the other is bought.
    if m.pending != 0 && rng.chance(m.informed) {
        // An informed seller takes the touch and, half of the time, the next level.
        let size = depth / 2 + rng.below(depth.max(20));
        let through = (rng.below(2) == 0) as i64;
        if m.pending < 0 {
            print(Leg::Yes, true, yes_bid - through, size, seq);
            print(Leg::No, false, no_ask + through, size, seq);
        } else {
            print(Leg::No, true, no_bid - through, size, seq);
            print(Leg::Yes, false, yes_ask + through, size, seq);
        }
    }
    for (leg, bid, ask) in [(Leg::Yes, yes_bid, yes_ask), (Leg::No, no_bid, no_ask)] {
        if !rng.chance(m.rate) {
            continue;
        }
        let sell = rng.below(2) == 0;
        // Nine prints in ten trade at the touch and are small against the displayed size;
        // the rest walk a level or two. 36 of the 46 production paper fills of
        // 2026-12-18 came from prints through the bid.
        let through = match rng.below(40) {
            0 => 2,
            1..=3 => 1,
            _ => 0,
        };
        let cents = if sell { bid - through } else { ask + through };
        print(leg, sell, cents, 5 + rng.below((depth / 3).max(10)), seq);
    }
    for p in &trades {
        m.tape.push_back(p.clone());
    }
    while m.tape.front().is_some_and(|p| p.ts < now - TAPE_SECS) {
        m.tape.pop_front();
    }
    MarketSnap {
        condition_id: m.id.clone(),
        event_group: m.group.clone(),
        title: m.id.clone(),
        yes_token: format!("{}-yes", m.id),
        no_token: format!("{}-no", m.id),
        yes,
        no,
        trades,
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: now,
        jump: zero(),
        volatility: dec("0.01"),
        liquidity_usd: Decimal::from(depth * 40),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: m.end_ts,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: zero(),
        tape_since: 0,
    }
}

fn listed(snap: &MarketSnap) -> ListedMarket {
    ListedMarket {
        condition_id: snap.condition_id.clone(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: snap.yes_token.clone(),
        no_token: snap.no_token.clone(),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: snap.neg_risk,
        closed: snap.closed,
    }
}

fn mid(snap: &MarketSnap, leg: Leg) -> Option<f64> {
    let b = if leg == Leg::Yes { &snap.yes } else { &snap.no };
    Some(f((b.best_bid()?.price + b.best_ask()?.price) / dec("2")))
}

/// A fill waiting for its markout.
struct Pending {
    market: usize,
    id: String,
    leg: Leg,
    /// +1 for a buy, −1 for a sell.
    sign: f64,
    price: f64,
    shares: f64,
    due: i64,
}

#[derive(Default)]
struct Markout {
    n: u64,
    shares: f64,
    /// Σ shares × sign × (mid at the horizon − fill price).
    value: f64,
    /// Σ shares × max(0, −sign × (mid at the horizon − fill price)).
    adverse: f64,
    against: u64,
}

impl Markout {
    fn add(&mut self, p: &Pending, mid: f64) {
        let v = p.sign * (mid - p.price);
        self.n += 1;
        self.shares += p.shares;
        self.value += p.shares * v;
        if v < 0.0 {
            self.adverse += -v * p.shares;
            self.against += 1;
        }
    }
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "n": self.n,
            "per_share": if self.shares > 0.0 { self.value / self.shares } else { 0.0 },
            "usd": self.value,
            "adverse_usd": self.adverse,
            "against_pct": if self.n > 0 { self.against as f64 / self.n as f64 * 100.0 } else { 0.0 },
        })
    }
}

struct Arm {
    arm: ResearchArm,
    cfg: GdsmConfig,
    state: EngineState,
    /// Markets in this arm's universe: admitted at, last fill at.
    universe: BTreeMap<String, (i64, i64)>,
    universe_cap: usize,
    admitted: u64,
    rotated: u64,
    refused_opportunity: u64,
    peak: Decimal,
    max_drawdown: Decimal,
    max_unpaired: Decimal,
    unpaired_sum: Decimal,
    deployed_sum: Decimal,
    slots_sum: u64,
    waiting_sum: u64,
    max_slots: usize,
    samples: u64,
    resolution_pnl: Decimal,
    resolution_losses: Decimal,
    buy_notional: Decimal,
    sell_notional: Decimal,
    buy_fills: u64,
    sell_fills: u64,
    gains: Decimal,
    losses: Decimal,
    merges: u64,
    hold_secs: Vec<i64>,
    /// Orders placed: id → (placed at, shares, is a sell).
    open: BTreeMap<String, (i64, Decimal, bool)>,
    orders_placed: [u64; 2],
    shares_placed: [Decimal; 2],
    orders_filled: BTreeSet<String>,
    orders_filled_n: [u64; 2],
    shares_filled: [Decimal; 2],
    cancels: u64,
    reprices: u64,
    life_secs: Vec<u64>,
    wait_secs: Vec<u64>,
    spread_capture: [f64; 2],
    pending_5m: VecDeque<Pending>,
    pending_1h: VecDeque<Pending>,
    markout_5m: [Markout; 2],
    markout_1h: [Markout; 2],
    violations: Vec<String>,
    step_nanos: Vec<u64>,
    /// Markets given to the engine, summed over the steps.
    snaps_sum: u64,
}

fn check(arm: &mut Arm, bankroll: Decimal, k: i64) {
    let st = &arm.state;
    if !st.capital.identity_ok() {
        arm.violations.push(format!("step {k}: capital identity"));
    }
    let _ = bankroll;
    if st.unpaired_total() > arm.cfg.max_unpaired_total_usd + dec("0.01") {
        arm.violations.push(format!(
            "step {k}: unpaired {} above the limit {}",
            st.unpaired_total(),
            arm.cfg.max_unpaired_total_usd
        ));
    }
    for o in st.orders.iter().filter(|o| o.live()) {
        if !o.post_only {
            arm.violations
                .push(format!("step {k}: order {} is not post-only", o.id));
        }
        if (o.limit * dec("100")).fract() != zero() {
            arm.violations
                .push(format!("step {k}: order {} is off the tick", o.id));
        }
    }
    for (cid, inv) in &st.markets {
        for leg in [Leg::Yes, Leg::No] {
            let asks = sell_claims(st, cid, leg);
            if asks > zero() {
                let bids = buy_claims(st, cid, leg.other());
                if asks + bids > inv.unpaired(leg) + dec("0.0000001") {
                    arm.violations.push(format!(
                        "step {k}: {cid} {leg:?} asks {asks} + bids {bids} > unpaired {}",
                        inv.unpaired(leg)
                    ));
                }
            }
        }
        if inv.yes_shares < zero() || inv.no_shares < zero() {
            arm.violations
                .push(format!("step {k}: {cid} negative shares"));
        }
    }
}

/// A bid placed this step must not cross its book, and a first purchase is never added to
/// below its price: both are checked against the books of the step.
fn check_placed(arm: &mut Arm, snaps: &[MarketSnap], placed: &[String], k: i64) {
    for id in placed {
        let Some(o) = arm.state.orders.iter().find(|o| &o.id == id) else {
            continue;
        };
        let Some(snap) = snaps.iter().find(|s| s.condition_id == o.condition_id) else {
            continue;
        };
        let book = if o.leg == Leg::Yes {
            &snap.yes
        } else {
            &snap.no
        };
        let crossed = match o.side {
            OrderSide::Buy => book.best_ask().is_some_and(|a| o.limit >= a.price),
            OrderSide::Sell => book.best_bid().is_some_and(|b| o.limit <= b.price),
        };
        if crossed {
            arm.violations.push(format!(
                "step {k}: {} {:?} {:?} at {} crosses the book",
                o.condition_id, o.side, o.leg, o.limit
            ));
        }
        if o.side == OrderSide::Buy {
            if let Some(inv) = arm.state.markets.get(&o.condition_id) {
                let held = inv.shares(o.leg);
                let completing = inv.shares(o.leg.other()) > held;
                if held > zero() && !completing && o.limit < inv.avg(o.leg) {
                    arm.violations.push(format!(
                        "step {k}: {} adds to {:?} at {} below its cost {}",
                        o.condition_id,
                        o.leg,
                        o.limit,
                        inv.avg(o.leg)
                    ));
                }
            }
        }
    }
}

fn f(x: Decimal) -> f64 {
    x.round_dp(6).to_f64().unwrap_or(0.0)
}

fn percentile(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p) as usize]
}

fn mean(v: &[u64]) -> f64 {
    v.iter().sum::<u64>() as f64 / v.len().max(1) as f64
}

/// One run: every arm on the same generated markets for `days`.
fn run(seed: u64, sc: &Scenario, days: i64, arms: &[ResearchArm]) -> Vec<serde_json::Value> {
    run_for(seed, sc, days * DAY, arms)
}

fn run_for(seed: u64, sc: &Scenario, secs: i64, arms: &[ResearchArm]) -> Vec<serde_json::Value> {
    let days = (secs / DAY).max(1);
    let bankroll = dec("10000");
    let mut rng = Lcg(seed);
    let mut serial = 0u64;
    let mut seq = 0u64;
    let mut markets: Vec<Market> = (0..sc.pool)
        .map(|_| new_market(&mut serial, START, &mut rng, sc))
        .collect();
    let mut runs: Vec<Arm> = arms
        .iter()
        .map(|arm| {
            let mut cfg = research_config(*arm, bankroll);
            cfg.fee_bps = sc.fee_bps;
            cfg.max_concurrent_markets = if sc.force_slots {
                sc.slots
            } else {
                cfg.max_concurrent_markets.min(sc.slots)
            };
            let waiting = crate::gdsm::profiles::waiting_markets_for(&cfg);
            if cfg.maker_quoting.waiting_max_markets > 0 {
                cfg.maker_quoting.waiting_max_markets = waiting;
            }
            crate::gdsm::exposure_limits::materialize(&mut cfg, bankroll).unwrap();
            crate::gdsm::hybrid_exit::validate(&cfg).unwrap();
            crate::gdsm::maker_quote::validate(&cfg).unwrap();
            let universe_cap = (cfg.max_concurrent_markets as usize * 3 / 2).max(4);
            Arm {
                arm: *arm,
                cfg,
                state: EngineState::new(bankroll),
                universe: BTreeMap::new(),
                universe_cap,
                admitted: 0,
                rotated: 0,
                refused_opportunity: 0,
                peak: bankroll,
                max_drawdown: zero(),
                max_unpaired: zero(),
                unpaired_sum: zero(),
                deployed_sum: zero(),
                slots_sum: 0,
                waiting_sum: 0,
                max_slots: 0,
                snaps_sum: 0,
                samples: 0,
                resolution_pnl: zero(),
                resolution_losses: zero(),
                buy_notional: zero(),
                sell_notional: zero(),
                buy_fills: 0,
                sell_fills: 0,
                gains: zero(),
                losses: zero(),
                merges: 0,
                hold_secs: vec![],
                open: BTreeMap::new(),
                orders_placed: [0; 2],
                shares_placed: [zero(); 2],
                orders_filled: BTreeSet::new(),
                orders_filled_n: [0; 2],
                shares_filled: [zero(); 2],
                cancels: 0,
                reprices: 0,
                life_secs: vec![],
                wait_secs: vec![],
                spread_capture: [0.0; 2],
                pending_5m: VecDeque::new(),
                pending_1h: VecDeque::new(),
                markout_5m: [Markout::default(), Markout::default()],
                markout_1h: [Markout::default(), Markout::default()],
                violations: vec![],
                step_nanos: vec![],
            }
        })
        .collect();
    let steps = secs / STEP_SECS;
    for k in 0..steps {
        let now = START + k * STEP_SECS;
        // Markets past their end resolve and are replaced by new ones.
        for index in 0..markets.len() {
            if markets[index].end_ts > now {
                continue;
            }
            let winner = if markets[index].yes_wins {
                Leg::Yes
            } else {
                Leg::No
            };
            for arm in runs.iter_mut() {
                let id = markets[index].id.as_str();
                arm.universe.remove(id);
                if !arm.state.markets.contains_key(id) {
                    let _ = release_orders_for_market(&mut arm.state, id);
                    continue;
                }
                release_orders_for_market(&mut arm.state, id).unwrap();
                let before = arm.state.capital.realized;
                settle(&mut arm.state, id, winner, now).unwrap();
                let pnl = arm.state.capital.realized - before;
                arm.resolution_pnl += pnl;
                if pnl < zero() {
                    arm.resolution_losses += pnl;
                    arm.losses -= pnl;
                } else {
                    arm.gains += pnl;
                }
            }
            markets[index] = new_market(&mut serial, now, &mut rng, sc);
        }
        for m in markets.iter_mut() {
            advance(m, now, &mut rng);
        }
        let snaps: Vec<MarketSnap> = markets
            .iter_mut()
            .map(|m| snap_for(m, now, &mut seq, &mut rng))
            .collect();
        let scan = k % SCAN_EVERY_STEPS == 0;
        for arm in runs.iter_mut() {
            // Rotation: a market with nothing held and no fill for a while leaves.
            if scan {
                let idle: Vec<String> = arm
                    .universe
                    .iter()
                    .filter(|(id, (_, last))| {
                        now - *last >= ROTATE_AFTER_SECS
                            && arm.state.markets.get(*id).is_none_or(|inv| {
                                inv.yes_shares <= zero() && inv.no_shares <= zero()
                            })
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in idle {
                    let _ = release_orders_for_market(&mut arm.state, &id);
                    arm.universe.remove(&id);
                    arm.rotated += 1;
                }
                // A performance run steps every generated market: no evaluation.
                if sc.force_slots {
                    for snap in &snaps {
                        arm.universe
                            .entry(snap.condition_id.clone())
                            .or_insert((now, now));
                    }
                }
                // Admission: the real candidate evaluation on the 15-minute tape.
                if arm.universe.len() < arm.universe_cap {
                    let universe: Vec<ListedMarket> = snaps
                        .iter()
                        .filter(|s| arm.universe.contains_key(&s.condition_id))
                        .map(listed)
                        .collect();
                    let mut ranked = vec![];
                    for (index, snap) in snaps.iter().enumerate() {
                        if arm.universe.contains_key(&snap.condition_id) {
                            continue;
                        }
                        let mut scan_snap = snap.clone();
                        scan_snap.trades = markets[index].tape.iter().cloned().collect();
                        let ev = evaluate_candidate(EvaluateInput {
                            market: &listed(snap),
                            snap: Some(&scan_snap),
                            snap_miss: None,
                            cfg: &arm.cfg,
                            state: &arm.state,
                            universe: &universe,
                            now,
                        });
                        match auto_add_eligible(&ev) {
                            None => ranked.push((ev.rank_score(), snap.condition_id.clone())),
                            Some("opportunity_negative") => arm.refused_opportunity += 1,
                            Some(_) => {}
                        }
                    }
                    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    for (_, id) in ranked {
                        if arm.universe.len() >= arm.universe_cap {
                            break;
                        }
                        arm.universe.insert(id, (now, now));
                        arm.admitted += 1;
                    }
                }
            }
            let own: Vec<MarketSnap> = snaps
                .iter()
                .filter(|s| {
                    arm.universe.contains_key(&s.condition_id)
                        || arm.state.markets.contains_key(&s.condition_id)
                })
                .cloned()
                .collect();
            arm.snaps_sum += own.len() as u64;
            let started = std::time::Instant::now();
            let report = step(
                &mut arm.state,
                StepInput {
                    now,
                    mode: QuoteMode::Hybrid,
                    sim: SimMode::Conservative,
                    config: &arm.cfg,
                    snaps: &own,
                },
            );
            arm.step_nanos.push(started.elapsed().as_nanos() as u64);
            check_placed(arm, &own, &report.placed, k);
            for id in &report.placed {
                if let Some(o) = arm.state.orders.iter().find(|o| &o.id == id) {
                    let sell = o.side == OrderSide::Sell;
                    arm.open
                        .insert(id.clone(), (o.placed_ts, o.original_shares, sell));
                    arm.orders_placed[sell as usize] += 1;
                    arm.shares_placed[sell as usize] += o.original_shares;
                }
            }
            arm.cancels += report.cancelled.len() as u64;
            arm.reprices += report
                .order_events
                .iter()
                .filter(|e| e.kind == "repriced")
                .count() as u64;
            for fill in &report.new_fills {
                let Some(&(placed_ts, _, sell)) = arm.open.get(&fill.order_id) else {
                    continue;
                };
                let side = sell as usize;
                if sell {
                    arm.sell_notional += fill.notional;
                    arm.sell_fills += 1;
                } else {
                    arm.buy_notional += fill.notional;
                    arm.buy_fills += 1;
                }
                arm.shares_filled[side] += fill.shares;
                if arm.orders_filled.insert(fill.order_id.clone()) {
                    arm.orders_filled_n[side] += 1;
                    arm.wait_secs.push((fill.ts - placed_ts).max(0) as u64);
                }
                if let Some(entry) = arm.universe.get_mut(&fill.condition_id) {
                    entry.1 = now;
                }
                let Some(index) = snaps
                    .iter()
                    .position(|s| s.condition_id == fill.condition_id)
                else {
                    continue;
                };
                let sign = if sell { -1.0 } else { 1.0 };
                let (price, shares) = (f(fill.price), f(fill.shares));
                if let Some(m) = mid(&snaps[index], fill.leg) {
                    arm.spread_capture[side] += sign * (m - price) * shares;
                }
                for (queue, horizon) in [(&mut arm.pending_5m, 300), (&mut arm.pending_1h, 3600)] {
                    queue.push_back(Pending {
                        market: index,
                        id: fill.condition_id.clone(),
                        leg: fill.leg,
                        sign,
                        price,
                        shares,
                        due: now + horizon,
                    });
                }
            }
            for (queue, agg) in [
                (&mut arm.pending_5m, &mut arm.markout_5m),
                (&mut arm.pending_1h, &mut arm.markout_1h),
            ] {
                while queue.front().is_some_and(|p| p.due <= now) {
                    let p = queue.pop_front().unwrap();
                    // A market that resolved before the horizon has no later mid.
                    if snaps[p.market].condition_id != p.id {
                        continue;
                    }
                    if let Some(m) = mid(&snaps[p.market], p.leg) {
                        agg[(p.sign < 0.0) as usize].add(&p, m);
                    }
                }
            }
            for merge in &report.new_merges {
                arm.merges += 1;
                if merge.pnl >= zero() {
                    arm.gains += merge.pnl;
                } else {
                    arm.losses -= merge.pnl;
                }
                if let Some(first) = arm
                    .state
                    .markets
                    .get(&merge.condition_id)
                    .and_then(|m| m.first_fill_ts)
                {
                    arm.hold_secs.push((now - first).max(0));
                }
            }
            // The engine's own bounded history is not needed here; keep the run light.
            arm.state.fills.clear();
            arm.state.merges.clear();
            for o in arm.state.orders.iter().filter(|o| !o.live()) {
                if let Some((placed_ts, _, _)) = arm.open.remove(&o.id) {
                    arm.life_secs.push((o.updated_at - placed_ts).max(0) as u64);
                }
            }
            arm.state
                .orders
                .retain(|o| o.live() || now - o.updated_at < 3_600);
            check(arm, bankroll, k);
            let equity = metrics::marked_equity(&arm.state)
                .0
                .unwrap_or_else(|| arm.state.capital.equity());
            arm.peak = arm.peak.max(equity);
            arm.max_drawdown = arm.max_drawdown.max(arm.peak - equity);
            let unpaired = arm.state.unpaired_total();
            arm.max_unpaired = arm.max_unpaired.max(unpaired);
            arm.unpaired_sum += unpaired;
            arm.deployed_sum += arm.state.capital.deployed();
            let slots = crate::gdsm::slots::occupied_markets(&arm.state).len();
            arm.slots_sum += slots as u64;
            arm.max_slots = arm.max_slots.max(slots);
            arm.waiting_sum += crate::gdsm::maker_quote::waiting_count(&arm.state) as u64;
            arm.samples += 1;
        }
    }
    if std::env::var("GDSM_STRATEGY_VALIDATION_DUMP").is_ok() {
        for arm in &runs {
            let mut shown = 0;
            for (cid, m) in &arm.state.maker_markets {
                for d in [m.buy.as_ref(), m.sell.as_ref()].into_iter().flatten() {
                    if d.uncertain || shown >= 6 {
                        continue;
                    }
                    shown += 1;
                    eprintln!(
                        "DUMP {} {cid} {}",
                        arm.arm.label(),
                        serde_json::to_string(d).unwrap()
                    );
                }
            }
        }
    }
    runs.into_iter()
        .map(|mut arm| {
            let st = &arm.state;
            let equity = metrics::marked_equity(st)
                .0
                .unwrap_or_else(|| st.capital.equity());
            let mtm = equity - bankroll;
            let realized = st.capital.realized;
            let h = &st.hybrid.stats;
            arm.gains += h.profit_sell_pnl.max(zero());
            let samples = Decimal::from(arm.samples.max(1));
            let avg_deployed = arm.deployed_sum / samples;
            let mut hold = arm.hold_secs.iter().map(|s| *s as u64).collect::<Vec<_>>();
            let mut nanos = arm.step_nanos.clone();
            let mut life = arm.life_secs.clone();
            let mut wait = arm.wait_secs.clone();
            let ms = &st.maker_stats;
            let pct = |a: Decimal, b: Decimal| {
                if b > zero() {
                    f(a / b * dec("100"))
                } else {
                    0.0
                }
            };
            let ratio = |a: u64, b: u64| {
                if b > 0 {
                    a as f64 / b as f64 * 100.0
                } else {
                    0.0
                }
            };
            let turnover = arm.buy_notional + arm.sell_notional;
            serde_json::json!({
                "scenario": sc.name,
                "seed": seed,
                "days": days,
                "arm": arm.arm.label(),
                "mtm_pnl": f(mtm),
                "realized_pnl": f(realized),
                "unrealized_pnl": f(mtm - realized),
                "roi_pct": f(mtm / bankroll * dec("100")),
                "max_drawdown": f(arm.max_drawdown),
                "profit_factor": if arm.losses > zero() { f(arm.gains / arm.losses) } else { -1.0 },
                "pnl_per_capital_day_pct": if avg_deployed > zero() {
                    f(mtm / avg_deployed / Decimal::from(days) * dec("100"))
                } else { 0.0 },
                "turnover": f(turnover),
                "capital_turnover_per_day": if avg_deployed > zero() {
                    f(turnover / avg_deployed / Decimal::from(days))
                } else { 0.0 },
                "capital_utilization_pct": f(avg_deployed / bankroll * dec("100")),
                "avg_unpaired": f(arm.unpaired_sum / samples),
                "max_unpaired": f(arm.max_unpaired),
                "end_unpaired": f(st.unpaired_total()),
                "buy_orders": arm.orders_placed[0],
                "sell_orders": arm.orders_placed[1],
                "buy_fills": arm.buy_fills,
                "sell_fills": arm.sell_fills,
                "buy_order_fill_rate_pct": ratio(arm.orders_filled_n[0], arm.orders_placed[0]),
                "sell_order_fill_rate_pct": ratio(arm.orders_filled_n[1], arm.orders_placed[1]),
                "buy_share_fill_rate_pct": pct(arm.shares_filled[0], arm.shares_placed[0]),
                "sell_share_fill_rate_pct": pct(arm.shares_filled[1], arm.shares_placed[1]),
                "cancels": arm.cancels,
                "cancel_rate_pct": ratio(arm.cancels, arm.orders_placed[0] + arm.orders_placed[1]),
                "reprices": arm.reprices,
                "reprice_rate_pct": ratio(arm.reprices, arm.orders_placed[0] + arm.orders_placed[1]),
                "order_life_median_min": percentile(&mut life, 0.5) as f64 / 60.0,
                "order_life_mean_min": mean(&life) / 60.0,
                "fill_wait_median_min": percentile(&mut wait, 0.5) as f64 / 60.0,
                "fill_wait_mean_min": mean(&wait) / 60.0,
                "spread_capture_buy_usd": arm.spread_capture[0],
                "spread_capture_sell_usd": arm.spread_capture[1],
                "markout_5m_buy": arm.markout_5m[0].json(),
                "markout_5m_sell": arm.markout_5m[1].json(),
                "markout_1h_buy": arm.markout_1h[0].json(),
                "markout_1h_sell": arm.markout_1h[1].json(),
                "adverse_loss_1h_usd": arm.markout_1h[0].adverse + arm.markout_1h[1].adverse,
                "resolution_pnl": f(arm.resolution_pnl),
                "resolution_losses": f(arm.resolution_losses),
                "merges": arm.merges,
                "merge_pnl": f(st.stats.merge_pnl),
                "median_hold_to_merge_hours": percentile(&mut hold, 0.5) as f64 / 3600.0,
                "profit_sell_fills": h.profit_sell_fills,
                "profit_sell_pnl": f(h.profit_sell_pnl),
                "loss_sell_fills": h.loss_sell_fills,
                "loss_merges": h.loss_merges,
                "completed_cycles": arm.merges + h.profit_sell_fills,
                "avg_slots": arm.slots_sum as f64 / arm.samples.max(1) as f64,
                "max_slots": arm.max_slots,
                "markets_per_step": arm.snaps_sum as f64 / arm.step_nanos.len().max(1) as f64,
                "state_bytes": serde_json::to_vec(&arm.state).map(|v| v.len()).unwrap_or(0),
                "slot_limit": arm.cfg.max_concurrent_markets,
                "avg_waiting": arm.waiting_sum as f64 / arm.samples.max(1) as f64,
                "open_positions_end": st.markets.values()
                    .filter(|i| i.yes_shares > zero() || i.no_shares > zero()).count(),
                "admitted": arm.admitted,
                "rotated": arm.rotated,
                "refused_opportunity": arm.refused_opportunity,
                "maker": {
                    "buy_standard": ms.buy_standard, "buy_adaptive": ms.buy_adaptive,
                    "buy_improved": ms.buy_improved, "buy_passive": ms.buy_passive,
                    "buy_uncertain": ms.buy_uncertain, "buy_refused_ev": ms.buy_refused_ev,
                    "buy_refused_adverse": ms.buy_refused_adverse,
                    "sell_standard": ms.sell_standard, "sell_adaptive": ms.sell_adaptive,
                    "adverse_pauses": ms.adverse_pauses, "adverse_cancels": ms.adverse_cancels,
                    "size_reductions": ms.size_reductions,
                    "entry_completions": ms.entry_completions,
                    "waiting_moves": ms.waiting_moves, "waiting_returns": ms.waiting_returns,
                    "fills_at_limit": ms.fills_at_limit, "fills_through": ms.fills_through,
                    "calibration": ms.calibration,
                },
                "step_micros_mean": mean(&nanos) / 1000.0,
                "step_micros_p50": percentile(&mut nanos, 0.5) as f64 / 1000.0,
                "step_micros_p95": percentile(&mut nanos, 0.95) as f64 / 1000.0,
                "step_micros_p99": percentile(&mut nanos, 0.99) as f64 / 1000.0,
                "violations": arm.violations.len(),
                "first_violations": arm.violations.iter().take(3).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn all_arms() -> Vec<ResearchArm> {
    ResearchArm::COMPONENTS
        .into_iter()
        .chain(ResearchArm::PARAMETERS)
        .chain(ResearchArm::LOSS_EXITS)
        .collect()
}

/// The seeds of a split. `research` seeds were looked at while the defaults were chosen;
/// `validation` seeds decided between configurations; `out_of_sample` seeds are run once,
/// after everything is fixed.
fn seeds(split: &str) -> Vec<u64> {
    match split {
        "research" => vec![1, 2, 3],
        "validation" => vec![11, 12, 13, 14],
        "out_of_sample" => vec![101, 102, 103, 104, 105, 106],
        _ => vec![],
    }
}

#[test]
#[ignore = "validation run; writes a JSON summary"]
fn strategy_validation_run() {
    let split =
        std::env::var("GDSM_STRATEGY_VALIDATION_SPLIT").unwrap_or_else(|_| "research".into());
    let days: i64 = std::env::var("GDSM_STRATEGY_VALIDATION_DAYS")
        .ok()
        .and_then(|d| d.parse().ok())
        .unwrap_or(10);
    let threads: usize = std::env::var("GDSM_STRATEGY_VALIDATION_THREADS")
        .ok()
        .and_then(|d| d.parse().ok())
        .unwrap_or(4);
    // The base scenario runs every arm; the robustness scenarios run the main arms on the
    // first three seeds of the split.
    // `GDSM_STRATEGY_VALIDATION_SEEDS=1,2` and `GDSM_STRATEGY_VALIDATION_ARMS=components` narrow a
    // run while the harness itself is being checked.
    let only: Option<Vec<u64>> = std::env::var("GDSM_STRATEGY_VALIDATION_SEEDS")
        .ok()
        .map(|list| {
            list.split(',')
                .filter_map(|s| s.trim().parse().ok())
                .collect()
        });
    let main_only = std::env::var("GDSM_STRATEGY_VALIDATION_ARMS").is_ok_and(|v| v == "components");
    let mut jobs: Vec<(&Scenario, u64, Vec<ResearchArm>)> = vec![];
    for sc in &SCENARIOS {
        for (n, seed) in seeds(&split).into_iter().enumerate() {
            if only.as_ref().is_some_and(|list| !list.contains(&seed)) {
                continue;
            }
            if sc.name == "base" {
                jobs.push((
                    sc,
                    seed,
                    if main_only {
                        ResearchArm::COMPONENTS.to_vec()
                    } else {
                        all_arms()
                    },
                ));
            } else if n < 3 && split != "research" {
                jobs.push((sc, seed, ResearchArm::COMPONENTS.to_vec()));
            }
        }
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::Mutex::new(Vec::<(usize, Vec<serde_json::Value>)>::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some((sc, seed, arms)) = jobs.get(index) else {
                    break;
                };
                let mut rows = run(*seed, sc, days, arms);
                for row in &mut rows {
                    row["split"] = serde_json::json!(split);
                }
                eprintln!(
                    "strategy validation run {} of {} done: {} seed {seed}",
                    index + 1,
                    jobs.len(),
                    sc.name
                );
                done.lock().unwrap().push((index, rows));
            });
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|(index, _)| *index);
    let out: Vec<serde_json::Value> = done.into_iter().flat_map(|(_, rows)| rows).collect();
    let violations: u64 = out
        .iter()
        .map(|row| row["violations"].as_u64().unwrap_or(0))
        .sum();
    let text = serde_json::to_string_pretty(&out).unwrap();
    match std::env::var("GDSM_STRATEGY_VALIDATION_OUT") {
        Ok(path) => std::fs::write(path, &text).unwrap(),
        Err(_) => println!("{text}"),
    }
    assert_eq!(violations, 0, "invariant violations in the validation run");
}

/// Step time, memory and state size by number of markets, the strategy profile. The peak memory is that of the whole process so far (it
/// never falls), so read it together with the current figure and the state size.
#[test]
#[ignore = "performance measurement, run on request"]
fn strategy_step_performance() {
    let mut out = vec![];
    for universe in [30usize, 100, 200] {
        let sc = Scenario {
            name: "performance",
            flow_pct: 100,
            informed_pct: 100,
            fee_bps: 0,
            pool: universe,
            slots: universe as u32,
            force_slots: true,
        };
        for arm in [ResearchArm::Full] {
            let cpu = cpu_seconds();
            let wall = std::time::Instant::now();
            let mut row = run_for(7, &sc, DAY, &[arm]).remove(0);
            row["target_markets"] = serde_json::json!(universe);
            row["wall_secs"] = serde_json::json!(wall.elapsed().as_secs_f64());
            row["cpu_secs"] = serde_json::json!(cpu_seconds() - cpu);
            row["peak_rss_kb"] = serde_json::json!(status_kb("VmHWM"));
            row["rss_kb"] = serde_json::json!(status_kb("VmRSS"));
            out.push(row);
        }
    }
    let text = serde_json::to_string_pretty(&out).unwrap();
    match std::env::var("GDSM_STRATEGY_VALIDATION_OUT") {
        Ok(path) => std::fs::write(path, &text).unwrap(),
        Err(_) => println!("{text}"),
    }
}

/// User and system CPU time of this process, seconds (Linux `/proc/self/stat`).
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let fields: Vec<&str> = stat
        .rsplit(')')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    let ticks = |i: usize| {
        fields
            .get(i)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    (ticks(11) + ticks(12)) / 100.0
}

fn status_kb(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find(|line| line.starts_with(key))
        .and_then(|line| line.split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(0)
}

/// A short run of every arm in the normal test suite: the invariants hold.
#[test]
fn every_research_arm_holds_its_invariants_on_a_short_run() {
    if std::env::var("GDSM_STRATEGY_VALIDATION_DUMP").is_ok() {
        run(1, &SCENARIOS[0], 1, &[ResearchArm::Full]);
        return;
    }
    // Three hours of the main arms: long enough for entries, exits and admissions, short
    // enough for the debug build of the normal suite.
    let rows = run_for(11, &SCENARIOS[0], 3 * 3600, &ResearchArm::COMPONENTS);
    assert!(rows
        .iter()
        .any(|row| row["buy_fills"].as_u64().unwrap_or(0) > 0));
    for row in rows {
        assert_eq!(row["violations"], 0, "{row}");
    }
}
