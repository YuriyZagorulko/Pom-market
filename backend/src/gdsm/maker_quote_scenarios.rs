//! Adaptive maker quoting: decision, safety and state tests.
//!
//! A child module of `engine`. Everything runs in memory: no database, no network, no
//! worker. Books and prints are scripted; the tests prove the mechanics and the limits,
//! not a market return.

use super::*;
use crate::gdsm::hybrid_exit::{buy_claims, sell_claims};
use crate::gdsm::maker_quote::{self, EntryPlan, MakerQuotingConfig};
use crate::gdsm::profiles::adaptive_maker_inventory_config;

const T0: i64 = 1_800_000_000;
const DAY: i64 = 86_400;

fn d(s: &str) -> Decimal {
    dec(s)
}

fn bk(bid: &str, ask: &str, size: &str) -> Book {
    let (b, a) = (d(bid), d(ask));
    Book {
        bids: vec![
            Level {
                price: b,
                size: d(size),
            },
            Level {
                price: b - d("0.01"),
                size: d(size),
            },
        ],
        asks: vec![
            Level {
                price: a,
                size: d(size),
            },
            Level {
                price: a + d("0.01"),
                size: d(size),
            },
        ],
        tick_size: d("0.01"),
    }
}

fn mk(cid: &str, now: i64, yes: (&str, &str), no: (&str, &str)) -> MarketSnap {
    MarketSnap {
        condition_id: cid.into(),
        event_group: "g1".into(),
        title: "Maker quoting fixture".into(),
        yes_token: format!("{cid}-yes"),
        no_token: format!("{cid}-no"),
        yes: bk(yes.0, yes.1, "300"),
        no: bk(no.0, no.1, "300"),
        trades: vec![],
        data_ok: true,
        book_ts: now,
        venue_confirmed_ts: 0,
        jump: zero(),
        volatility: d("0.01"),
        liquidity_usd: d("50000"),
        neg_risk: false,
        closed: false,
        resolved: false,
        end_ts: T0 + 60 * DAY,
        tags: vec!["geopolitics".into()],
        binary: true,
        signed_flow: zero(),
        tape_since: 0,
    }
}

fn print(id: String, leg: Leg, price: &str, size: &str, ts: i64, aggressor: Aggressor) -> Print {
    Print {
        id,
        leg,
        price: d(price),
        size: d(size),
        ts,
        aggressor,
    }
}

/// The strategy profile with every valuation component off, then the given switches: a
/// test names the component it is about.
fn cfg(f: impl FnOnce(&mut MakerQuotingConfig)) -> GdsmConfig {
    let mut c = adaptive_maker_inventory_config(d("10000"));
    c.fee_bps = 0;
    c.late_print_grace_secs = 0;
    let mut mq = MakerQuotingConfig::mechanics();
    f(&mut mq);
    c.maker_quoting = mq;
    maker_quote::validate(&c).unwrap();
    c
}

fn run(state: &mut EngineState, c: &GdsmConfig, now: i64, snaps: &[MarketSnap]) -> StepReport {
    let report = step(
        state,
        StepInput {
            now,
            mode: QuoteMode::Hybrid,
            sim: SimMode::Conservative,
            config: c,
            snaps,
        },
    );
    assert!(state.capital.identity_ok(), "capital identity at {now}");
    for (cid, inv) in &state.markets {
        for leg in [Leg::Yes, Leg::No] {
            let asks = sell_claims(state, cid, leg);
            if asks > zero() {
                let bids = buy_claims(state, cid, leg.other());
                assert!(
                    asks + bids <= inv.unpaired(leg) + d("0.0000001"),
                    "{cid} {leg:?}: asks {asks} + bids {bids} claim more than {}",
                    inv.unpaired(leg)
                );
            }
        }
    }
    report
}

/// Two-sided flow on both legs at the touch, one print a minute for `minutes`, observed
/// without stepping the engine. The book does not move.
fn observe_flow(state: &mut EngineState, c: &GdsmConfig, snap: &MarketSnap, minutes: i64) -> i64 {
    let mut now = T0;
    for k in 0..minutes {
        now = T0 + k * 60;
        let mut s = snap.clone();
        s.book_ts = now;
        for (leg, bid, ask) in [
            (Leg::Yes, s.yes.bids[0].price, s.yes.asks[0].price),
            (Leg::No, s.no.bids[0].price, s.no.asks[0].price),
        ] {
            s.trades.push(Print {
                id: format!("s{k}{leg:?}"),
                leg,
                price: bid,
                size: d("60"),
                ts: now - 1,
                aggressor: Aggressor::Sell,
            });
            s.trades.push(Print {
                id: format!("b{k}{leg:?}"),
                leg,
                price: ask,
                size: d("60"),
                ts: now - 1,
                aggressor: Aggressor::Buy,
            });
        }
        maker_quote::observe(state, c, now, &[s]);
    }
    now
}

fn live_bids(state: &EngineState) -> Vec<&RestingOrder> {
    state
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Buy && o.live())
        .collect()
}

// ---- settings ----------------------------------------------------------------------------

#[test]
fn a_stored_config_without_the_block_reads_as_the_defaults() {
    let mut doc = serde_json::to_value(paper_10k()).unwrap();
    doc.as_object_mut().unwrap().remove("maker_quoting");
    let read: GdsmConfig = serde_json::from_value(doc.clone()).unwrap();
    assert_eq!(read.maker_quoting, MakerQuotingConfig::default());
    doc["maker_quoting"] = serde_json::Value::Null;
    let read: GdsmConfig = serde_json::from_value(doc.clone()).unwrap();
    assert_eq!(read.maker_quoting, MakerQuotingConfig::default());
    // A partial block keeps the defaults of what it does not name.
    doc["maker_quoting"] = serde_json::json!({"adaptive_price": false});
    let read: GdsmConfig = serde_json::from_value(doc).unwrap();
    assert!(!read.maker_quoting.adaptive_price && read.maker_quoting.inventory_skew);
    assert!(read.maker_quoting.refuse_negative_ev);
}

#[test]
fn the_profile_has_every_component_on_and_no_loss_exit() {
    let c = adaptive_maker_inventory_config(d("10000"));
    maker_quote::validate(&c).unwrap();
    crate::gdsm::hybrid_exit::validate(&c).unwrap();
    assert_eq!(c.max_unpaired_per_market_usd, d("500"));
    assert_eq!(c.max_event_group_unpaired_usd, d("750"));
    assert_eq!(c.max_unpaired_total_usd, d("2100"));
    assert!(c.hybrid_exit.loss_exit.is_none());
    let mq = &c.maker_quoting;
    assert!(mq.adaptive_price && mq.inventory_skew && mq.adverse_selection);
    assert!(mq.opportunity_scoring && mq.complete_initial_entry && mq.waiting_max_markets > 0);
    assert!(mq.refuse_negative_ev && !mq.require_merge_path);
}

#[test]
fn settings_outside_their_bounds_are_refused() {
    let mut c = cfg(|m| m.adaptive_price = true);
    c.maker_quoting.max_improve_ticks = 9;
    assert!(maker_quote::validate(&c).is_err());
}

// ---- price selection ---------------------------------------------------------------------

#[test]
fn without_prints_the_standard_price_is_quoted() {
    let c = cfg(|m| m.adaptive_price = true);
    let mut st = EngineState::new(d("10000"));
    let snap = mk("c1", T0, ("0.40", "0.45"), ("0.52", "0.57"));
    maker_quote::observe(&mut st, &c, T0, std::slice::from_ref(&snap));
    let diag = maker_quote::decide_buy(&st, &c, &snap, Leg::Yes, 0, None, true);
    assert_eq!(diag.code, "uncertain_standard");
    assert_eq!(diag.chosen, Some(d("0.40")));
    assert!(diag.uncertain);
    // A displayed size that disappears is not a trade: the flow stays empty.
    let mut thinner = snap.clone();
    thinner.book_ts = T0 + 60;
    thinner.yes.bids[0].size = d("5");
    maker_quote::observe(&mut st, &c, T0 + 60, &[thinner]);
    let m = &st.maker_markets["c1"];
    assert_eq!(m.yes.sell_n, 0.0);
    assert_eq!(m.yes.buy_n, 0.0);
}

#[test]
fn every_considered_bid_is_post_only_on_the_tick_and_bounded() {
    let c = cfg(|m| m.adaptive_price = true);
    let mut st = EngineState::new(d("10000"));
    let snap = mk("c1", T0, ("0.40", "0.45"), ("0.52", "0.57"));
    observe_flow(&mut st, &c, &snap, 40);
    let diag = maker_quote::decide_buy(&st, &c, &snap, Leg::Yes, 0, None, true);
    assert!(!diag.uncertain, "{diag:?}");
    let chosen = diag.chosen.expect("a price");
    assert!(chosen < d("0.45"), "below the ask");
    assert!(chosen <= d("0.41"), "at most one tick above the best bid");
    assert!(chosen >= d("0.38"), "at most two ticks below the best bid");
    for cand in &diag.candidates {
        assert_eq!((cand.price * d("100")).fract(), zero(), "{cand:?}");
        if cand.eligible {
            assert!(cand.price < d("0.45") && cand.price > zero(), "{cand:?}");
            assert!(cand.price <= d("0.41"), "{cand:?}");
        }
        // More queue never means a higher fill probability.
        assert!(cand.p_fill_low <= cand.p_fill.last().copied().unwrap_or(1.0) + 1e-9);
    }
    let at = |label: &str| diag.candidates.iter().find(|c| c.label == label).unwrap();
    assert!(at("best_bid+1").p_fill_low > at("best_bid").p_fill_low);
    assert!(at("best_bid").p_fill_low >= at("best_bid-1").p_fill_low);
    // A fill is not certain at any price, and a price is not chosen on probability alone:
    // the improved bid gives up a tick of the result per share.
    assert!(at("best_bid+1").p_fill[0] < 1.0);
    assert!(at("best_bid+1").ev_per_share < at("best_bid").ev_per_share);
}

#[test]
fn a_bid_is_not_improved_when_the_standard_price_already_steps_back() {
    let c = cfg(|m| m.adaptive_price = true);
    let mut st = EngineState::new(d("10000"));
    let snap = mk("c1", T0, ("0.40", "0.45"), ("0.52", "0.57"));
    observe_flow(&mut st, &c, &snap, 40);
    // The market regime asks for one tick below the best bid.
    let diag = maker_quote::decide_buy(&st, &c, &snap, Leg::Yes, 1, None, true);
    for cand in diag.candidates.iter().filter(|c| c.price > d("0.40")) {
        assert!(!cand.eligible, "{cand:?}");
    }
    assert!(diag.chosen.is_none_or(|p| p <= d("0.40")));
}

#[test]
fn a_crossing_or_floor_breaking_ask_is_never_chosen() {
    let c = cfg(|m| m.adaptive_price = true);
    let mut st = EngineState::new(d("10000"));
    let snap = mk("c1", T0, ("0.40", "0.45"), ("0.52", "0.57"));
    observe_flow(&mut st, &c, &snap, 40);
    // Floor at the best ask: nothing below it is allowed.
    let diag = maker_quote::decide_sell(&st, &c, &snap, Leg::Yes, d("0.45"), d("0.45"), d("100"));
    assert!(diag.chosen.unwrap() >= d("0.45"), "{diag:?}");
    // Floor two ticks lower: one tick of improvement at most, never at or below the bid.
    let diag = maker_quote::decide_sell(&st, &c, &snap, Leg::Yes, d("0.45"), d("0.43"), d("100"));
    let chosen = diag.chosen.unwrap();
    assert!(chosen >= d("0.44") && chosen > d("0.40"), "{diag:?}");
    for cand in diag.candidates.iter().filter(|c| c.eligible) {
        assert!(cand.price >= d("0.43") && cand.price > d("0.40") && cand.price < one());
    }
    // A one-tick market: the only price above the bid is the ask.
    let tight = mk("c1", T0, ("0.44", "0.45"), ("0.54", "0.55"));
    let diag = maker_quote::decide_sell(&st, &c, &tight, Leg::Yes, d("0.45"), d("0.30"), d("100"));
    assert_eq!(diag.chosen, Some(d("0.45")));
}

#[test]
fn a_resting_bid_is_not_chased_while_the_book_stands_still() {
    let c = cfg(|m| m.adaptive_price = true);
    let mut st = EngineState::new(d("10000"));
    let mut placed = 0;
    let mut highest = zero();
    for k in 0..90 {
        let now = T0 + k * 60;
        let mut snap = mk("c1", now, ("0.40", "0.45"), ("0.52", "0.57"));
        // Prints at the touch on both sides of both legs; none below 0.40, so a bid at
        // or below the best bid does not fill and one above it would.
        for (leg, bid, ask) in [(Leg::Yes, "0.41", "0.45"), (Leg::No, "0.53", "0.57")] {
            snap.trades.push(print(
                format!("s{k}{leg:?}"),
                leg,
                bid,
                "20",
                now - 1,
                Aggressor::Sell,
            ));
            snap.trades.push(print(
                format!("b{k}{leg:?}"),
                leg,
                ask,
                "20",
                now - 1,
                Aggressor::Buy,
            ));
        }
        let report = run(&mut st, &c, now, &[snap]);
        placed += report
            .placed
            .iter()
            .filter(|id| {
                st.orders
                    .iter()
                    .any(|o| &o.id == *id && o.side == OrderSide::Buy)
            })
            .count();
        for o in live_bids(&st) {
            if st
                .markets
                .get("c1")
                .is_none_or(|i| i.shares(o.leg) <= zero() && i.shares(o.leg.other()) <= zero())
            {
                highest = highest.max(o.limit);
                let book_bid = if o.leg == Leg::Yes {
                    d("0.40")
                } else {
                    d("0.52")
                };
                assert!(
                    o.limit <= book_bid + d("0.01"),
                    "bid {} at step {k}",
                    o.limit
                );
            }
            assert!(o.post_only);
        }
    }
    assert!(highest > zero(), "a first leg was quoted");
    // No ladder of replacements: the book never moved.
    assert!(placed <= 4, "{placed} bids placed on a standing book");
}

// ---- adverse selection -------------------------------------------------------------------

/// A minute of one-sided selling into YES while its ask collapses onto the bid.
/// A first-leg bid follows the standard quote when the market moves away from it, with
/// and without a confident flow estimate: it is not left behind, above or below the
/// touch, because "a resting bid is kept".
#[test]
fn a_resting_bid_follows_the_standard_quote_when_the_market_moves() {
    for with_prints in [false, true] {
        let c = cfg(|m| m.adaptive_price = true);
        let mut st = EngineState::new(d("10000"));
        let mut quoted = false;
        for k in 0..40 {
            let now = T0 + k * 60;
            // Twenty minutes at 0.40 / 0.52, then YES three ticks higher and NO three lower.
            let (yes, no) = if k < 20 {
                (("0.40", "0.45"), ("0.52", "0.57"))
            } else {
                (("0.43", "0.48"), ("0.49", "0.54"))
            };
            let mut snap = mk("c1", now, yes, no);
            // No prints in the minute of the move: a bid the move left above the touch
            // would be crossed by a buyer of the other leg (a MINT match: a YES buyer at
            // 0.48 fills a NO bid at 0.53), which is a fill, not a missed reprice. The
            // stale bid is withdrawn before the next buyers arrive.
            if with_prints && k != 20 {
                // Buyers only: the estimate becomes confident and no bid fills.
                for (leg, ask) in [(Leg::Yes, yes.1), (Leg::No, no.1)] {
                    for n in 0..2 {
                        snap.trades.push(print(
                            format!("b{k}{leg:?}{n}"),
                            leg,
                            ask,
                            "20",
                            now - 1,
                            Aggressor::Buy,
                        ));
                    }
                    snap.trades.push(print(
                        format!("s{k}{leg:?}"),
                        leg,
                        "0.30",
                        "0",
                        now - 1,
                        Aggressor::Sell,
                    ));
                }
            }
            run(&mut st, &c, now, &[snap]);
            quoted |= !live_bids(&st).is_empty();
            if k >= 30 {
                for o in live_bids(&st) {
                    let touch = if o.leg == Leg::Yes {
                        d("0.43")
                    } else {
                        d("0.49")
                    };
                    assert!(
                        (o.limit - touch).abs() <= d("0.01"),
                        "prints {with_prints}: bid {} on {:?} was left behind the touch \
                         {touch} at step {k}",
                        o.limit,
                        o.leg
                    );
                }
            }
        }
        assert!(quoted, "prints {with_prints}: a first leg was quoted");
        assert!(st.fills.is_empty(), "prints {with_prints}: nothing filled");
    }
}

fn toxic_snaps(cid: &str, from: i64, size: &str) -> Vec<MarketSnap> {
    (0..4)
        .map(|k| {
            let now = from + k * 60;
            let ask = ["0.44", "0.41", "0.41", "0.41"][k as usize];
            let mut snap = mk(cid, now, ("0.40", ask), ("0.52", "0.56"));
            for j in 0..3 {
                snap.trades.push(print(
                    format!("tox{k}-{j}"),
                    Leg::Yes,
                    "0.40",
                    size,
                    now - 1,
                    Aggressor::Sell,
                ));
            }
            snap
        })
        .collect()
}

#[test]
fn one_sided_selling_into_a_falling_price_raises_the_score() {
    let c = cfg(|m| m.adverse_selection = true);
    let mut calm = EngineState::new(d("10000"));
    let snap = mk("c1", T0, ("0.40", "0.44"), ("0.52", "0.56"));
    let end = observe_flow(&mut calm, &c, &snap, 30);
    let calm_score = maker_quote::toxicity(&calm.maker_markets["c1"], &snap, Leg::Yes).score;
    let mut toxic = calm.clone();
    let mut last = snap.clone();
    for s in toxic_snaps("c1", end + 60, "120") {
        maker_quote::observe(&mut toxic, &c, s.book_ts, std::slice::from_ref(&s));
        last = s;
    }
    let tox = maker_quote::toxicity(&toxic.maker_markets["c1"], &last, Leg::Yes);
    assert!(tox.score > calm_score + 0.2, "{calm_score} -> {tox:?}");
    assert!(tox.score <= 1.0);
    let part = |name: &str| tox.parts.iter().find(|(n, _)| n == name).unwrap().1;
    assert!(
        part("flow_imbalance") > 0.2 && part("one_sided_run") > 0.5,
        "{tox:?}"
    );
    // The same flow does not threaten a bid on the other leg.
    let other = maker_quote::toxicity(&toxic.maker_markets["c1"], &last, Leg::No).score;
    assert!(other < tox.score);
    // A smaller order while the score is elevated; never a larger one.
    let wary = cfg(|m| {
        m.adverse_selection = true;
        m.toxicity_reduce_at = d("0.1");
    });
    let mult = maker_quote::size_multiplier(&toxic, &wary, &last, Leg::Yes);
    assert!(mult < one() && mult >= d("0.5"), "{mult}");
    assert!(maker_quote::size_multiplier(&toxic, &c, &last, Leg::Yes) <= one());
    assert_eq!(
        maker_quote::size_multiplier(&calm, &c, &snap, Leg::Yes),
        one()
    );
}

#[test]
fn a_toxic_market_pauses_entries_and_withdraws_the_unfilled_bid_but_sells_nothing() {
    let c = cfg(|m| {
        m.adverse_selection = true;
        // Low thresholds: the test is about what happens at them.
        m.toxicity_reduce_at = d("0.1");
        m.toxicity_pause_at = d("0.15");
        m.toxicity_cancel_at = d("0.2");
    });
    let mut st = EngineState::new(d("10000"));
    // A held position on another market of the same strategy.
    let mut inv = Inventory::new("c2", "g2", "held");
    inv.add(Leg::Yes, d("50"), d("20"), T0);
    inv.first_fill_ts = Some(T0);
    st.markets.insert("c2".into(), inv);
    st.capital.available -= d("20");
    st.capital.invested += d("20");
    let mut now = T0;
    for k in 0..20 {
        now = T0 + k * 60;
        let mut snap = mk("c1", now, ("0.40", "0.44"), ("0.52", "0.56"));
        snap.trades.push(print(
            format!("s{k}"),
            Leg::Yes,
            "0.42",
            "10",
            now - 1,
            Aggressor::Sell,
        ));
        snap.trades.push(print(
            format!("b{k}"),
            Leg::Yes,
            "0.44",
            "10",
            now - 1,
            Aggressor::Buy,
        ));
        snap.trades.push(print(
            format!("n{k}"),
            Leg::No,
            "0.54",
            "10",
            now - 1,
            Aggressor::Sell,
        ));
        snap.trades.push(print(
            format!("m{k}"),
            Leg::No,
            "0.56",
            "10",
            now - 1,
            Aggressor::Buy,
        ));
        let held = mk("c2", now, ("0.30", "0.33"), ("0.66", "0.69"));
        run(&mut st, &c, now, &[snap, held]);
    }
    let resting: Vec<String> = live_bids(&st)
        .iter()
        .filter(|o| o.condition_id == "c1")
        .map(|o| o.id.clone())
        .collect();
    assert!(
        !resting.is_empty(),
        "a first leg rests before the storm: refusals {:?} maker {:?}",
        st.stats.refusals,
        st.maker_markets.get("c1").map(|m| (&m.buy, m.pause_until))
    );
    let mut cancelled = false;
    for snap in toxic_snaps("c1", now + 60, "5") {
        now = snap.book_ts;
        let held = mk("c2", now, ("0.30", "0.33"), ("0.66", "0.69"));
        let paused = maker_quote::entry_block(&st, &c, now, "c1").is_some();
        let report = run(&mut st, &c, now, &[snap, held]);
        cancelled |= report.order_events.iter().any(|e| {
            e.reason
                .as_deref()
                .is_some_and(|r| r.contains(maker_quote::CANCEL_ADVERSE_SELECTION))
        }) || resting.iter().any(|id| {
            st.cancel_meta
                .get(id)
                .is_some_and(|m| m.reason.contains(maker_quote::CANCEL_ADVERSE_SELECTION))
        });
        assert!(
            !paused
                || report
                    .placed
                    .iter()
                    .all(|id| st.orders.iter().any(
                        |o| &o.id == id && (o.condition_id != "c1" || o.side != OrderSide::Buy)
                    )),
            "no new bid on the paused market"
        );
        assert!(st.markets.get("c1").is_none_or(|i| i.yes_shares <= zero()));
    }
    assert!(st.maker_stats.adverse_pauses >= 1);
    assert!(
        cancelled,
        "the unfilled first leg is withdrawn for adverse selection"
    );
    assert!(st.maker_stats.adverse_cancels >= 1);
    assert!(maker_quote::entry_block(&st, &c, now, "c1").is_some());
    // The pause ends by itself.
    assert!(maker_quote::entry_block(&st, &c, now + 901, "c1").is_none());
    // Nothing owned was sold and no ask was placed below cost.
    assert_eq!(st.markets["c2"].yes_shares, d("50"));
    assert!(st
        .orders
        .iter()
        .filter(|o| o.side == OrderSide::Sell)
        .all(|o| o.limit > d("0.40")));
}

// ---- inventory skew ----------------------------------------------------------------------

#[test]
fn a_full_unpaired_limit_steps_the_next_first_leg_back_and_makes_it_smaller() {
    let c = cfg(|m| m.inventory_skew = true);
    let snap = mk("c1", T0, ("0.40", "0.45"), ("0.52", "0.57"));
    let mut empty = EngineState::new(d("10000"));
    maker_quote::observe(&mut empty, &c, T0, std::slice::from_ref(&snap));
    let flat = maker_quote::decide_buy(&empty, &c, &snap, Leg::Yes, 0, None, true);
    assert_eq!(flat.chosen, Some(d("0.40")));
    assert_eq!(
        maker_quote::size_multiplier(&empty, &c, &snap, Leg::Yes),
        one()
    );

    // The event group of this market already carries most of its unpaired limit.
    let mut loaded = empty.clone();
    let cost = c.max_event_group_unpaired_usd * d("0.95");
    let mut inv = Inventory::new("c2", "g1", "same group");
    inv.add(Leg::Yes, cost / d("0.5"), cost, T0);
    loaded.markets.insert("c2".into(), inv);
    assert!(maker_quote::utilisation(&loaded, &c, &snap) > 0.9);
    let skewed = maker_quote::decide_buy(&loaded, &c, &snap, Leg::Yes, 0, None, true);
    assert_eq!(skewed.chosen, Some(d("0.38")), "{skewed:?}");
    let mult = maker_quote::size_multiplier(&loaded, &c, &snap, Leg::Yes);
    assert!(mult <= d("0.55") && mult >= d("0.5"), "{mult}");
    // Skew never raises a bid and never crosses.
    for cand in skewed.candidates.iter().filter(|c| c.eligible) {
        assert!(cand.price <= d("0.38"), "{cand:?}");
    }
    // An exit is worth more with a full limit: the ask may step down, never under its floor.
    let mut both = cfg(|m| {
        m.inventory_skew = true;
        m.adaptive_price = true;
    });
    both.fee_bps = 0;
    let mut st = loaded.clone();
    observe_flow(&mut st, &both, &snap, 40);
    let ask = maker_quote::decide_sell(&st, &both, &snap, Leg::Yes, d("0.45"), d("0.44"), d("50"));
    assert!(ask.chosen.unwrap() >= d("0.44"));
}

// ---- completing the first purchase -------------------------------------------------------

fn partly_filled() -> EngineState {
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "Maker quoting fixture");
    inv.add(Leg::Yes, d("40"), d("16"), T0);
    inv.first_fill_ts = Some(T0);
    inv.entry = Some(EntryPlan {
        leg: Leg::Yes,
        shares: d("100"),
        limit: d("0.40"),
        ts: T0,
    });
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d("16");
    st.capital.invested += d("16");
    st
}

#[test]
fn the_first_purchase_is_completed_only_at_its_price_and_inside_its_share_count() {
    let c = cfg(|m| m.complete_initial_entry = true);
    let st = partly_filled();
    let at = |yes: (&str, &str)| mk("c1", T0 + 60, yes, ("0.58", "0.61"));
    // The market still trades at the original price: the missing 60 shares at 0.40.
    assert_eq!(
        maker_quote::entry_completion(&st, &c, T0 + 60, &at(("0.40", "0.42"))),
        Some((Leg::Yes, d("0.40"), d("60")))
    );
    assert_eq!(
        maker_quote::entry_completion(&st, &c, T0 + 60, &at(("0.39", "0.42"))),
        Some((Leg::Yes, d("0.40"), d("60")))
    );
    // The market moved away below it: buying now would chase a falling price.
    assert_eq!(
        maker_quote::entry_completion(&st, &c, T0 + 60, &at(("0.37", "0.39"))),
        None
    );
    // The ask came down to the price: a bid there would cross.
    assert_eq!(
        maker_quote::entry_completion(&st, &c, T0 + 60, &at(("0.38", "0.40"))),
        None
    );
    // After the window nothing is completed.
    assert_eq!(
        maker_quote::entry_completion(&st, &c, T0 + 3601, &at(("0.40", "0.42"))),
        None
    );
    // Any other price is an add to the position, which hold-first refuses.
    let inv = &st.markets["c1"];
    assert!(maker_quote::entry_completion_allowed(
        &c,
        inv,
        Leg::Yes,
        d("0.40")
    ));
    assert!(!maker_quote::entry_completion_allowed(
        &c,
        inv,
        Leg::Yes,
        d("0.39")
    ));
    assert!(!maker_quote::entry_completion_allowed(
        &c,
        inv,
        Leg::Yes,
        d("0.41")
    ));
    assert!(!maker_quote::entry_completion_allowed(
        &c,
        inv,
        Leg::No,
        d("0.40")
    ));
    assert!(
        crate::gdsm::hold_first::held_leg_buy_refusal(&c, Some(inv), Leg::Yes, d("0.40")).is_none()
    );
    assert!(
        crate::gdsm::hold_first::held_leg_buy_refusal(&c, Some(inv), Leg::Yes, d("0.39")).is_some()
    );
    assert!(
        crate::gdsm::hold_first::held_leg_buy_refusal(&c, Some(inv), Leg::Yes, d("0.41")).is_some()
    );
    // The whole count is held: nothing is missing.
    let mut full = st.clone();
    full.markets
        .get_mut("c1")
        .unwrap()
        .add(Leg::Yes, d("60"), d("24"), T0 + 10);
    assert_eq!(
        maker_quote::entry_completion(&full, &c, T0 + 60, &at(("0.40", "0.42"))),
        None
    );
    assert!(!maker_quote::entry_completion_allowed(
        &c,
        &full.markets["c1"],
        Leg::Yes,
        d("0.40")
    ));
    // Switched off: the plan is ignored and hold-first refuses the add.
    let off = cfg(|_| {});
    assert_eq!(
        maker_quote::entry_completion(&st, &off, T0 + 60, &at(("0.40", "0.42"))),
        None
    );
    assert!(
        crate::gdsm::hold_first::held_leg_buy_refusal(&off, Some(inv), Leg::Yes, d("0.40"))
            .is_some()
    );
}

#[test]
fn a_completion_bid_never_takes_the_position_past_its_original_count() {
    let c = cfg(|m| m.complete_initial_entry = true);
    let mut st = partly_filled();
    let mut bought = d("40");
    for k in 1..40 {
        let now = T0 + k * 60;
        // No profitable ask (a tick above cost), and the pair can still be completed.
        let mut snap = mk("c1", now, ("0.40", "0.41"), ("0.57", "0.59"));
        if k % 2 == 0 {
            // Sellers walk through the bid: a resting completion bid fills.
            snap.trades.push(print(
                format!("s{k}"),
                Leg::Yes,
                "0.39",
                "25",
                now - 1,
                Aggressor::Sell,
            ));
        }
        run(&mut st, &c, now, &[snap]);
        let inv = &st.markets["c1"];
        let resting: Decimal = live_bids(&st)
            .iter()
            .filter(|o| o.leg == Leg::Yes)
            .map(|o| {
                assert_eq!(
                    o.limit,
                    d("0.40"),
                    "a completion rests at the original price"
                );
                o.remaining()
            })
            .sum();
        assert!(
            inv.yes_shares + resting <= d("100"),
            "step {k}: {} + {resting}",
            inv.yes_shares
        );
        assert!(inv.yes_shares >= bought);
        bought = inv.yes_shares;
        // The average cost is never lowered by buying below the first price.
        assert_eq!(inv.avg(Leg::Yes), d("0.40"));
    }
    assert!(
        st.maker_stats.entry_completions >= 1,
        "a completion was quoted: refusals {:?} decision {:?} orders {:?}",
        st.stats.refusals,
        st.markets["c1"]
            .hybrid
            .as_ref()
            .map(|h| h.decision.as_ref().map(|d| (d.action, d.reason.clone()))),
        st.orders
            .iter()
            .map(|o| (o.leg, o.side, o.limit, o.status))
            .collect::<Vec<_>>()
    );
    assert!(bought > d("40") && bought <= d("100"), "{bought}");
}

// ---- waiting inventory -------------------------------------------------------------------

#[test]
fn a_position_without_an_exit_frees_its_slot_and_stays_in_every_limit() {
    let c = cfg(|m| {
        m.waiting_max_markets = 2;
        m.waiting_after_secs = 600;
    });
    let mut st = EngineState::new(d("10000"));
    let mut inv = Inventory::new("c1", "g1", "Maker quoting fixture");
    inv.add(Leg::Yes, d("100"), d("40"), T0);
    inv.first_fill_ts = Some(T0);
    st.markets.insert("c1".into(), inv);
    st.capital.available -= d("40");
    st.capital.invested += d("40");
    let unpaired = st.unpaired_total();
    // No profitable exit: YES trades below cost and NO is too dear for the pair.
    let stuck = |now: i64| mk("c1", now, ("0.30", "0.32"), ("0.68", "0.70"));
    let mut now = T0;
    for k in 1..=5 {
        now = T0 + k * 60;
        run(&mut st, &c, now, &[stuck(now)]);
    }
    assert!(
        !maker_quote::is_waiting(&st, "c1"),
        "not before the waiting time"
    );
    assert!(crate::gdsm::slots::occupied_markets(&st).contains("c1"));
    for k in 6..=14 {
        now = T0 + k * 60;
        run(&mut st, &c, now, &[stuck(now)]);
    }
    assert!(maker_quote::is_waiting(&st, "c1"));
    assert_eq!(maker_quote::waiting_count(&st), 1);
    assert!(!crate::gdsm::slots::occupied_markets(&st).contains("c1"));
    // The position is still owned, marked and counted in the unpaired exposure.
    assert_eq!(st.markets["c1"].yes_shares, d("100"));
    assert_eq!(st.unpaired_total(), unpaired);
    assert!(st
        .orders
        .iter()
        .all(|o| !o.live() || o.side == OrderSide::Buy || o.limit > d("0.40")));
    // A profitable merge appears: the position goes back to a slot and completes.
    for k in 15..=20 {
        now = T0 + k * 60;
        let mut snap = mk("c1", now, ("0.42", "0.44"), ("0.54", "0.56"));
        snap.trades.push(print(
            format!("n{k}"),
            Leg::No,
            "0.53",
            "200",
            now - 1,
            Aggressor::Sell,
        ));
        run(&mut st, &c, now, &[snap]);
    }
    assert!(!maker_quote::is_waiting(&st, "c1"));
    assert!(st.maker_stats.waiting_moves >= 1 && st.maker_stats.waiting_returns >= 1);
}

#[test]
fn the_number_of_waiting_positions_is_bounded() {
    let c = cfg(|m| {
        m.waiting_max_markets = 1;
        m.waiting_after_secs = 0;
    });
    let mut st = EngineState::new(d("10000"));
    for cid in ["c1", "c2", "c3"] {
        let mut inv = Inventory::new(cid, cid, "held");
        inv.add(Leg::Yes, d("100"), d("40"), T0);
        inv.first_fill_ts = Some(T0);
        st.markets.insert(cid.into(), inv);
        st.capital.available -= d("40");
        st.capital.invested += d("40");
    }
    for k in 1..=6 {
        let now = T0 + k * 60;
        let snaps: Vec<MarketSnap> = ["c1", "c2", "c3"]
            .iter()
            .map(|cid| {
                let mut s = mk(cid, now, ("0.30", "0.32"), ("0.68", "0.70"));
                s.event_group = cid.to_string();
                s
            })
            .collect();
        run(&mut st, &c, now, &snaps);
    }
    assert_eq!(maker_quote::waiting_count(&st), 1);
    assert_eq!(crate::gdsm::slots::occupied_markets(&st).len(), 2);
    // Switched off, every position takes a slot again.
    let off = cfg(|_| {});
    let now = T0 + 7 * 60;
    let snaps: Vec<MarketSnap> = ["c1", "c2", "c3"]
        .iter()
        .map(|cid| mk(cid, now, ("0.30", "0.32"), ("0.68", "0.70")))
        .collect();
    run(&mut st, &off, now, &snaps);
    assert_eq!(maker_quote::waiting_count(&st), 0);
    assert_eq!(crate::gdsm::slots::occupied_markets(&st).len(), 3);
}

// ---- market opportunity ------------------------------------------------------------------

#[test]
fn a_wide_spread_without_trades_earns_no_opportunity_points() {
    let mut c = adaptive_maker_inventory_config(d("10000"));
    c.fee_bps = 0;
    let st = EngineState::new(d("10000"));
    // Ten ticks of spread and nothing trading: nothing would fill and nothing would exit.
    let wide = mk("c1", T0, ("0.40", "0.50"), ("0.48", "0.58"));
    let quiet = maker_quote::opportunity(&st, &c, &wide, T0);
    assert!(quiet.uncertain);
    assert!(!quiet.entry, "{quiet:?}");
    assert_eq!(quiet.points, 0);
    // A narrower market that trades on both sides of both legs is entered and ranked.
    let mut busy = mk("c2", T0, ("0.40", "0.44"), ("0.53", "0.57"));
    for k in 0..12 {
        let ts = T0 - 880 + k * 70;
        for (leg, bid, ask) in [(Leg::Yes, "0.40", "0.44"), (Leg::No, "0.53", "0.57")] {
            busy.trades.push(print(
                format!("s{k}{leg:?}"),
                leg,
                bid,
                "400",
                ts,
                Aggressor::Sell,
            ));
            busy.trades.push(print(
                format!("b{k}{leg:?}"),
                leg,
                ask,
                "400",
                ts,
                Aggressor::Buy,
            ));
        }
    }
    let active = maker_quote::opportunity(&st, &c, &busy, T0);
    assert!(!active.uncertain, "{active:?}");
    assert!(active.entry, "{active:?}");
    // Twelve sellers of 400 shares on each side (mirrored buyers of the other leg count
    // too): the bid can be all but certain to fill.
    assert!(active.fill_probability > 0.0 && active.fill_probability <= 1.0);
    assert!(active.exit_probability > 0.0 && active.exit_probability <= 1.0);
    assert!(active.points > 0 && active.points <= maker_quote::OPPORTUNITY_POINTS);
    // Scoring off: a neutral half of the points and no refusal.
    let off = maker_quote::opportunity(&st, &cfg(|_| {}), &wide, T0);
    assert!(off.entry);
    assert_eq!(off.points, maker_quote::OPPORTUNITY_POINTS / 2);
}

#[test]
fn a_pair_that_can_be_completed_is_not_preferred_for_that_alone() {
    let mut c = adaptive_maker_inventory_config(d("10000"));
    c.fee_bps = 0;
    let st = EngineState::new(d("10000"));
    // Bids sum to 0.92: a cheap pair on paper. Nothing trades, so no bid would fill.
    let cheap_pair = mk("c1", T0, ("0.40", "0.44"), ("0.52", "0.56"));
    let o = maker_quote::opportunity(&st, &c, &cheap_pair, T0);
    assert!(!o.entry && o.points == 0, "{o:?}");
    // Bids sum to 1.00: no merge at the touch. Both sides of YES trade, so a share
    // bought at the bid can be sold at the ask: the market is still entered.
    let mut no_pair = mk("c2", T0, ("0.40", "0.44"), ("0.60", "0.64"));
    for k in 0..12 {
        let ts = T0 - 880 + k * 70;
        no_pair.trades.push(print(
            format!("s{k}"),
            Leg::Yes,
            "0.40",
            "400",
            ts,
            Aggressor::Sell,
        ));
        no_pair.trades.push(print(
            format!("b{k}"),
            Leg::Yes,
            "0.44",
            "400",
            ts,
            Aggressor::Buy,
        ));
    }
    let o = maker_quote::opportunity(&st, &c, &no_pair, T0);
    assert!(o.entry && !o.pair, "{o:?}");
    assert_eq!(o.leg, Some(Leg::Yes));
    assert!(o.points > 0, "{o:?}");
}

// ---- restart -----------------------------------------------------------------------------

#[test]
fn a_restart_in_the_middle_changes_nothing() {
    let c = adaptive_maker_inventory_config(d("10000"));
    let script = |k: i64| {
        let now = T0 + k * 60;
        let shift = [0, 1, 2, 1, 0, 0, 1, 0][(k / 4 % 8) as usize];
        let yes_bid = 40 - shift;
        let no_bid = 52 + shift;
        let mut snap = mk(
            "c1",
            now,
            (&format!("0.{yes_bid}"), &format!("0.{}", yes_bid + 4)),
            (&format!("0.{no_bid}"), &format!("0.{}", no_bid + 4)),
        );
        if k % 2 == 0 {
            snap.trades.push(print(
                format!("y{k}"),
                Leg::Yes,
                &format!("0.{}", yes_bid - 1),
                "30",
                now - 1,
                Aggressor::Sell,
            ));
            snap.trades.push(print(
                format!("yb{k}"),
                Leg::Yes,
                &format!("0.{}", yes_bid + 4),
                "30",
                now - 1,
                Aggressor::Buy,
            ));
        }
        if k % 3 == 0 {
            snap.trades.push(print(
                format!("n{k}"),
                Leg::No,
                &format!("0.{}", no_bid - 1),
                "30",
                now - 1,
                Aggressor::Sell,
            ));
        }
        (now, snap)
    };
    let mut straight = EngineState::new(d("10000"));
    let mut restarted = EngineState::new(d("10000"));
    for k in 0..150 {
        let (now, snap) = script(k);
        run(&mut straight, &c, now, std::slice::from_ref(&snap));
        run(&mut restarted, &c, now, std::slice::from_ref(&snap));
        if k % 25 == 24 {
            // Save and load: the state survives its own serialisation.
            let text = serde_json::to_string(&restarted).unwrap();
            restarted = serde_json::from_str(&text).unwrap();
            // The same step delivered twice is applied once.
            let before = restarted.clone();
            run(&mut restarted, &c, now, std::slice::from_ref(&snap));
            assert_eq!(
                restarted.fills.len(),
                before.fills.len(),
                "step {k} replayed"
            );
            assert_eq!(restarted.capital, before.capital, "step {k} replayed");
            restarted = before;
        }
        assert_eq!(straight.orders, restarted.orders, "step {k}");
        assert_eq!(straight.markets, restarted.markets, "step {k}");
        assert_eq!(straight.capital, restarted.capital, "step {k}");
        assert_eq!(straight.maker_markets, restarted.maker_markets, "step {k}");
    }
    assert!(!straight.fills.is_empty(), "the script must trade");
    assert_eq!(straight.maker_stats, restarted.maker_stats);
}

#[test]
fn a_stale_book_changes_no_estimate_and_places_nothing() {
    let c = adaptive_maker_inventory_config(d("10000"));
    let mut st = EngineState::new(d("10000"));
    let snap = mk("c1", T0, ("0.40", "0.45"), ("0.52", "0.57"));
    run(&mut st, &c, T0, std::slice::from_ref(&snap));
    let before = st.maker_markets["c1"].clone();
    // The same book, an hour old, with a very different price.
    let mut stale = mk("c1", T0, ("0.20", "0.25"), ("0.72", "0.77"));
    stale.book_ts = T0;
    let report = run(&mut st, &c, T0 + 3600, &[stale]);
    assert!(report.placed.is_empty());
    let after = &st.maker_markets["c1"];
    assert_eq!(after.mid_yes, before.mid_yes, "a stale book is not a price");
    assert_eq!(after.mid_ts, before.mid_ts);
}

// ---- the owner's control example (2026-12-19) --------------------------------------------
//
// NO: best bid 0.73, best ask 0.77. A maker bid at 0.74 and a maker ask at 0.77 earn three
// cents a share gross. YES rests at 0.25 / 0.27, so 0.74 + 0.25 = 0.99: no profitable pair
// at the opposite best bid, and selling at the best bid (0.73) would lose. The entry must
// still be able to pass on the value of the passive sale, and must be refused when the
// tape shows no buyer to sell to.

/// The control book.
fn control(now: i64) -> MarketSnap {
    mk("ctl", now, ("0.25", "0.27"), ("0.73", "0.77"))
}

/// One minute of the control market's tape: sellers into the NO bid and buyers lifting the
/// NO ask (`buyers`), and nothing on YES.
fn control_prints(snap: &mut MarketSnap, k: i64, now: i64, buyers: bool) {
    snap.trades.push(print(
        format!("s{k}"),
        Leg::No,
        "0.73",
        "60",
        now - 1,
        Aggressor::Sell,
    ));
    if buyers {
        snap.trades.push(print(
            format!("b{k}"),
            Leg::No,
            "0.77",
            "60",
            now - 1,
            Aggressor::Buy,
        ));
    }
}

/// The full profile, at the fees of the profile, after `minutes` of the control tape.
fn control_state(minutes: i64, buyers: bool) -> (GdsmConfig, EngineState, MarketSnap, i64) {
    let c = adaptive_maker_inventory_config(d("10000"));
    let mut st = EngineState::new(d("10000"));
    let mut now = T0;
    for k in 0..minutes {
        now = T0 + k * 60;
        let mut s = control(now);
        control_prints(&mut s, k, now, buyers);
        maker_quote::observe(&mut st, &c, now, &[s]);
    }
    (c, st, control(now), now)
}

#[test]
fn the_control_entry_passes_on_a_passive_sale_without_a_merge_or_an_immediate_exit() {
    let (c, st, snap, _) = control_state(40, true);
    // The rules of the profile under test.
    assert!(!c.maker_quoting.require_merge_path);
    assert!(c.maker_quoting.refuse_negative_ev);
    // No MERGE at the opposite best bid, and no profitable sale at the current best bid.
    assert!(
        !pair_ok(&c, d("0.25"), d("0.74")),
        "the pair at the touch costs 0.99"
    );
    assert!(
        sell_on_tick(&snap.no, d("0.73")).is_none(),
        "0.73 is not a maker ask"
    );

    let diag = maker_quote::decide_buy(&st, &c, &snap, Leg::No, 0, None, true);
    assert!(!diag.uncertain, "{diag:?}");
    let at = |price: &str| {
        diag.candidates
            .iter()
            .find(|cand| cand.price == d(price))
            .unwrap_or_else(|| panic!("no candidate at {price}: {diag:?}"))
    };
    // The improved bid inside the spread is allowed and valued on the passive sale.
    let improved = at("0.74");
    assert_eq!(improved.label, "best_bid+1");
    assert!(improved.eligible, "{improved:?}");
    let sc = improved.scenarios.as_ref().unwrap();
    assert_eq!(
        sc.sell_price, 0.77,
        "the exit is a maker ask at the best ask"
    );
    assert!(sc.p_sell > 0.0, "{sc:?}");
    // YES has no prints of its own, but every NO buyer at 0.77 can be matched against a
    // YES bid at 0.23 by minting (CTF Exchange MINT match), so a YES bid at 0.24 does get
    // filled: the MERGE route is observed through the mirror of the NO tape.
    assert!(sc.p_merge > 0.0, "NO buyers mint against YES bids: {sc:?}");
    assert!(sc.sell_net > 0.74, "the sale is above the purchase");
    assert!(improved.ev_per_share > 0.0, "{improved:?}");
    assert!(
        improved.ev_per_share < 0.03,
        "the spread is not the profit: {improved:?}"
    );
    // The fill probability carries its uncertainty: the decision uses the lower bound.
    assert!(improved.p_fill_low > 0.0);
    assert!(improved.p_fill_low < improved.p_fill.last().copied().unwrap());
    // Every price considered is on the tick and post-only.
    for cand in &diag.candidates {
        assert_eq!((cand.price * d("100")).fract(), zero(), "{cand:?}");
        if cand.eligible {
            assert!(cand.price > zero() && cand.price < d("0.77"), "{cand:?}");
            assert!(
                cand.price <= d("0.74"),
                "one tick of improvement at most: {cand:?}"
            );
        }
    }
    // A purchase is chosen; no MERGE is needed for it.
    let chosen = diag.chosen.expect("the control entry is bought");
    assert!(chosen == d("0.73") || chosen == d("0.74"), "{diag:?}");
    assert!(
        matches!(diag.code.as_str(), "standard" | "adaptive"),
        "{diag:?}"
    );
}

#[test]
fn the_merge_first_research_rule_is_what_would_refuse_the_improved_control_bid() {
    let (mut c, st, snap, _) = control_state(40, true);
    c.maker_quoting.require_merge_path = true;
    let diag = maker_quote::decide_buy(&st, &c, &snap, Leg::No, 0, None, true);
    // 0.74 + 0.25 = 0.99: the former entry rule refuses the bid inside the spread ...
    let improved = diag
        .candidates
        .iter()
        .find(|cand| cand.price == d("0.74"))
        .unwrap();
    assert!(!improved.eligible, "{improved:?}");
    assert!(improved
        .block
        .as_deref()
        .is_some_and(|b| b.contains("research rule")));
    // ... and allows only what closes a pair at the touch (0.73 + 0.25 = 0.98).
    for cand in diag.candidates.iter().filter(|cand| cand.eligible) {
        assert!(pair_ok(&c, d("0.25"), cand.price), "{cand:?}");
    }
    assert_ne!(diag.chosen, Some(d("0.74")), "{diag:?}");
    // The profile does not carry the rule: the same bid is eligible there.
    c.maker_quoting.require_merge_path = false;
    let diag = maker_quote::decide_buy(&st, &c, &snap, Leg::No, 0, None, true);
    let improved = diag
        .candidates
        .iter()
        .find(|cand| cand.price == d("0.74"))
        .unwrap();
    assert!(improved.eligible, "{improved:?}");
}

#[test]
fn the_control_book_without_buyers_at_the_ask_is_not_bought() {
    // Sellers only: nothing shows a way out by a sale, and nothing trades on YES.
    let (c, st, snap, _) = control_state(40, false);
    let diag = maker_quote::decide_buy(&st, &c, &snap, Leg::No, 0, None, true);
    assert_eq!(
        diag.chosen, None,
        "a directional purchase is refused: {diag:?}"
    );
    assert!(
        matches!(diag.code.as_str(), "no_exit" | "negative_ev"),
        "{diag:?}"
    );
    // No tape at all: the best bid is all that may be quoted, never an improvement.
    let c = adaptive_maker_inventory_config(d("10000"));
    let st = EngineState::new(d("10000"));
    let diag = maker_quote::decide_buy(&st, &c, &control(T0), Leg::No, 0, None, true);
    assert!(diag.uncertain);
    assert!(diag.chosen.is_none_or(|p| p <= d("0.73")), "{diag:?}");
}

#[test]
fn the_control_entry_is_placed_filled_and_offered_at_a_profit_without_a_second_leg() {
    let c = adaptive_maker_inventory_config(d("10000"));
    let mut st = EngineState::new(d("10000"));
    let mut bought = zero();
    let mut cost = zero();
    let mut asked = None;
    for k in 0..120 {
        let now = T0 + k * 60;
        let mut snap = control(now);
        control_prints(&mut snap, k, now, true);
        let report = run(&mut st, &c, now, &[snap]);
        for a in &report.audits {
            for check in &a.checks {
                assert!(
                    !(check.name == "pair_economics"
                        && !check.passed
                        && st
                            .markets
                            .get("ctl")
                            .is_none_or(|m| m.shares(Leg::Yes) <= zero())),
                    "a first purchase was held to pair economics: {a:?}"
                );
            }
        }
        for o in st.orders.iter().filter(|o| o.live()) {
            assert!(o.post_only, "{o:?}");
            match o.side {
                OrderSide::Buy => {
                    let ask = if o.leg == Leg::No {
                        d("0.77")
                    } else {
                        d("0.27")
                    };
                    assert!(o.limit < ask, "{o:?}");
                }
                OrderSide::Sell => {
                    let bid = if o.leg == Leg::No {
                        d("0.73")
                    } else {
                        d("0.25")
                    };
                    assert!(o.limit > bid, "{o:?}");
                }
            }
        }
        if let Some(inv) = st.markets.get("ctl") {
            if inv.shares(Leg::No) > bought {
                bought = inv.shares(Leg::No);
                cost = inv.avg(Leg::No);
            }
        }
        if let Some(o) = st
            .orders
            .iter()
            .find(|o| o.live() && o.side == OrderSide::Sell && o.leg == Leg::No)
        {
            asked = Some(o.limit);
        }
    }
    assert!(bought > zero(), "the NO entry was bought");
    assert!(
        cost <= d("0.74"),
        "bought inside the spread or at the bid: {cost}"
    );
    // No YES was needed to open or to exit the position.
    let ask = asked.expect("the position is offered by a maker ask");
    assert!(
        ask >= cost + d("0.02"),
        "the ask {ask} keeps the profit floor over {cost}"
    );
    assert!(ask <= d("0.77"));
}
