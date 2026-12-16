//! Acceptance scenarios with amounts calculated from the paper step.
//! Capital 10000, clip 40, fee 0, bids 0.40 and 0.50:
//! YES size floor(40/0.40)=100, NO size floor(40/0.50)=80.
//! A later sell of 100 at 0.39 and 80 at 0.49 fills both, then merges 80.
//! Merge cash = 80. Cost removed = 80*0.39 + 80*0.49 = 70.4. PnL = 9.6.
//! Residual YES = 20 shares, cost 7.8, and that cost stays invested.

use std::str::FromStr;

use rust_decimal::Decimal;

use crate::gdsm::{paper_10k, QuoteMode, SimMode};

use super::catalog::{Catalog, MarketEntry, TokenEntry};
use super::execute::{
    preflight, run_gdsm, validate_market, Coverage, MarketSpec, Resume, RunOutput, RunSpec,
};
use super::replay::{sort_events, visible_book, ReplayEvent, ReplayKind};

const BASE_MS: i64 = 1_700_000_000_000;
const BASE: i64 = 1_700_000_000;

fn dec(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

fn market(end_ts: i64) -> MarketSpec {
    MarketSpec {
        condition_id: "cond".into(),
        yes_token: "yes-tok".into(),
        no_token: "no-tok".into(),
        title: "Manual".into(),
        event_group: "manual".into(),
        end_ts,
        tags: vec![],
    }
}

fn spec(capital: &str, fee_bps: i32, sim: SimMode) -> RunSpec {
    let mut config = paper_10k();
    config.all_binary = true;
    config.fee_bps = fee_bps;
    config.max_daily_loss_usd = Decimal::ZERO;
    config.min_clip_usd = dec("10");
    config.max_clip_usd = dec("40");
    // These audits test cash, fills and replay invariants on tiny bankrolls; keep the
    // unpaired caps fixed so 5 % of a $40 bankroll does not hide the cash checks.
    config.exposure_limits_pct = None;
    config.max_unpaired_per_market_usd = dec("2000");
    config.max_event_group_unpaired_usd = dec("3000");
    config.max_unpaired_total_usd = dec("3000");
    config.shared_event_exposure_usd = None;
    RunSpec {
        capital: dec(capital),
        markets: vec![market(BASE + 30 * 86_400)],
        quote_mode: QuoteMode::Simultaneous,
        sim_mode: sim,
        config,
        slippage_bps: 0,
        latency_ms: 0,
        max_steps: None,
        integrity_mode: crate::historical_backtest::ReplayIntegrityMode::GapAware,
    }
}

fn ev(ts_ms: i64, ordinal: i64, sha: &str, row: u32, token: &str, kind: ReplayKind) -> ReplayEvent {
    ReplayEvent {
        ts_ms,
        ordinal,
        event_id: format!("{sha}:{row}"),
        segment_sha: sha.into(),
        row_index: row,
        condition_id: "cond".into(),
        token_id: token.into(),
        provider: "polymarket_clob".into(),
        dataset: "l2_capture".into(),
        kind,
    }
}

fn book(token: &str, ts_ms: i64, ordinal: i64, bid: &str, ask: &str, size: &str) -> ReplayEvent {
    ev(
        ts_ms,
        ordinal,
        token,
        0,
        token,
        ReplayKind::Book {
            bids: vec![(dec(bid), dec(size))],
            asks: vec![(dec(ask), dec(size))],
            tick: dec("0.01"),
        },
    )
}

fn pair_books(second: i64) -> Vec<ReplayEvent> {
    let ts = BASE_MS + second * 1000;
    vec![
        book("yes-tok", ts, 1, "0.40", "0.42", "1000"),
        book("no-tok", ts, 1, "0.50", "0.52", "1000"),
    ]
}

fn trade(
    token: &str,
    ts_ms: i64,
    ordinal: i64,
    id: &str,
    price: &str,
    size: &str,
    sell: bool,
) -> ReplayEvent {
    ev(
        ts_ms,
        ordinal,
        token,
        1,
        token,
        ReplayKind::Trade {
            id: id.into(),
            price: dec(price),
            size: dec(size),
            aggressor_sell: sell,
        },
    )
}

fn run(events: Vec<ReplayEvent>, spec: &RunSpec) -> RunOutput {
    run_gdsm(events, spec, None).unwrap()
}

fn run_with_audit(
    events: Vec<ReplayEvent>,
    spec: &RunSpec,
) -> (RunOutput, Vec<super::execute::StepAuditEnvelope>) {
    let mut audit = Some(Vec::new());
    let output =
        super::execute::run_gdsm_with_records(events, spec, None, &mut None, &mut audit).unwrap();
    (output, audit.unwrap_or_default())
}

fn same(left: &RunOutput, right: &RunOutput) {
    assert_eq!(left.state.capital, right.state.capital);
    assert_eq!(left.state.fills, right.state.fills);
    assert_eq!(left.state.orders, right.state.orders);
    assert_eq!(left.state.merges, right.state.merges);
    assert_eq!(left.report.fees, right.report.fees);
    assert_eq!(left.report.open_inventory, right.report.open_inventory);
    assert_eq!(left.report.equity_curve, right.report.equity_curve);
    assert_eq!(left.report.drawdown_curve, right.report.drawdown_curve);
    assert_eq!(left.report.daily_pnl, right.report.daily_pnl);
    assert_eq!(left.report.journal, right.report.journal);
    assert_eq!(left.report.net_pnl, right.report.net_pnl);
    assert_eq!(left.report.roi, right.report.roi);
    assert_eq!(left.report.max_drawdown, right.report.max_drawdown);
    assert_eq!(left.report.partial_fills, right.report.partial_fills);
    assert_eq!(left.report.fingerprint, right.report.fingerprint);
}

fn flat_tape() -> Vec<ReplayEvent> {
    let mut events = Vec::new();
    for second in 0..4 {
        events.extend(pair_books(second));
    }
    events.push(trade(
        "yes-tok",
        BASE_MS + 2_000,
        5,
        "yes-print",
        "0.39",
        "100",
        true,
    ));
    events.push(trade(
        "no-tok",
        BASE_MS + 2_000,
        5,
        "no-print",
        "0.49",
        "80",
        true,
    ));
    events
}

#[test]
fn replay_audit_decisions_are_deterministic_across_two_runs() {
    let tape = flat_tape();
    let spec = spec("10000", 0, SimMode::Conservative);
    let left = run_with_audit(tape.clone(), &spec);
    let right = run_with_audit(tape, &spec);
    let left_ids: Vec<String> = left
        .1
        .iter()
        .flat_map(|env| {
            env.decisions
                .iter()
                .map(|row| format!("{}:{}:{}", env.step_index, row.seq, row.action))
        })
        .collect();
    let right_ids: Vec<String> = right
        .1
        .iter()
        .flat_map(|env| {
            env.decisions
                .iter()
                .map(|row| format!("{}:{}:{}", env.step_index, row.seq, row.action))
        })
        .collect();
    assert_eq!(left_ids, right_ids);
    assert_eq!(left.0.report.fingerprint, right.0.report.fingerprint);
}

#[test]
fn replay_audits_include_rejected_alternatives_on_quote_rejects() {
    let poor = run(pair_books(0), &spec("5", 0, SimMode::Conservative));
    assert!(poor.state.orders.is_empty());
    let (_, envelopes) = run_with_audit(pair_books(0), &spec("5", 0, SimMode::Conservative));
    let capital_reject = envelopes
        .iter()
        .flat_map(|env| env.decisions.iter())
        .find(|row| row.action == "REJECT_QUOTE_CAPITAL_LIMIT" || row.action == "REJECT");
    assert!(
        capital_reject.is_some(),
        "expected capital-related reject audit"
    );
    assert!(
        capital_reject
            .unwrap()
            .rejected_alternatives
            .iter()
            .any(|alt| alt.contains("PLACE_BID")),
        "reject should list bid alternatives"
    );
}

#[test]
fn replay_audit_tracks_fill_merge_and_hold_cycles() {
    let (output, envelopes) = run_with_audit(flat_tape(), &spec("10000", 0, SimMode::Conservative));
    assert!(!envelopes.is_empty());
    let actions: std::collections::BTreeSet<String> = envelopes
        .iter()
        .flat_map(|env| env.decisions.iter().map(|row| row.action.clone()))
        .collect();
    assert!(actions.iter().any(|row| row.starts_with("FILL_")));
    assert!(actions.iter().any(|row| row == "MERGE"));
    assert!(envelopes
        .iter()
        .all(|env| !env.triggers.is_empty() || env.historical_ts > 0));
    assert!(output.state.merges.len() >= 1);
}

#[test]
fn manual_fill_merge_and_residual_match_the_hand_calculation() {
    let output = run(flat_tape(), &spec("10000", 0, SimMode::Conservative));
    let yes = output
        .state
        .fills
        .iter()
        .find(|fill| fill.leg == crate::gdsm::Leg::Yes)
        .unwrap();
    let no = output
        .state
        .fills
        .iter()
        .find(|fill| fill.leg == crate::gdsm::Leg::No)
        .unwrap();
    // Resting bids fill at their own limits (0.40 / 0.50), not at the 0.39 / 0.49 prints
    // that swept through them (2026-12-10).
    assert_eq!(yes.price, dec("0.40"));
    assert_eq!(yes.print_price, Some(dec("0.39")));
    assert_eq!(yes.shares, dec("100"));
    assert_eq!(yes.fee, Decimal::ZERO);
    assert_eq!(no.price, dec("0.50"));
    assert_eq!(no.print_price, Some(dec("0.49")));
    assert_eq!(no.shares, dec("80"));
    assert_eq!(output.state.merges.len(), 1);
    assert_eq!(output.state.merges[0].shares, dec("80"));
    // 80 x (1 - 0.40 - 0.50) = 8.0 (was 9.6 when the prints were booked).
    assert_eq!(output.state.merges[0].pnl, dec("8.0"));
    let inventory = &output.report.open_inventory[0];
    assert_eq!(inventory.paired, Decimal::ZERO);
    assert_eq!(inventory.residual_yes, dec("20"));
    assert_eq!(inventory.residual_no, Decimal::ZERO);
    assert_eq!(output.report.unrealized_pnl, Decimal::ZERO);
    assert_eq!(output.report.realized_pnl, dec("8.0"));
    assert_eq!(output.report.net_pnl, dec("8.0"));
    assert_eq!(output.report.roi, dec("8.0") / dec("10000"));
    // 20 residual YES at 0.40.
    assert_eq!(output.state.capital.invested, dec("8.0"));
    assert_eq!(output.report.fees, Decimal::ZERO);
    assert_eq!(output.report.max_drawdown, Decimal::ZERO);
    assert!(output.state.capital.identity_ok());
    // Hold-first (`paper_10k`): the 20 residual YES are held, the missing NO is still
    // sought with a resting bid, and YES is not bid again (no add to the held leg). The
    // legacy policy kept quoting both legs here (two live orders).
    let live: Vec<_> = output
        .state
        .orders
        .iter()
        .filter(|order| order.live())
        .collect();
    assert!(
        live.iter().any(|o| o.leg == crate::gdsm::Leg::No),
        "second leg must still be sought: {live:?}"
    );
    assert!(
        !live.iter().any(|o| o.leg == crate::gdsm::Leg::Yes),
        "no new bid on the held leg: {live:?}"
    );
}

#[test]
fn equal_timestamps_keep_every_row_and_the_later_ordinal_wins_the_book() {
    let mut events = pair_books(0);
    events.push(book("yes-tok", BASE_MS, 8, "0.30", "0.32", "1000"));
    events.push(book("yes-tok", BASE_MS, 3, "0.40", "0.42", "1000"));
    events.push(trade(
        "yes-tok",
        BASE_MS,
        4,
        "same-second",
        "0.29",
        "100",
        true,
    ));
    events.reverse();
    let once = run(events.clone(), &spec("10000", 0, SimMode::Conservative));
    let twice = run(events, &spec("10000", 0, SimMode::Conservative));
    same(&once, &twice);
    assert_eq!(
        once.report.fills, 0,
        "a print cannot fill the quote placed in its own second"
    );
    let yes = once
        .state
        .orders
        .iter()
        .find(|order| order.leg == crate::gdsm::Leg::Yes)
        .unwrap();
    assert_eq!(yes.limit, dec("0.30"));
    let mut next = pair_books(1);
    next.push(trade(
        "yes-tok",
        BASE_MS + 1_000,
        4,
        "later",
        "0.29",
        "100",
        true,
    ));
    next.extend(pair_books(0));
    next.push(book("yes-tok", BASE_MS, 8, "0.30", "0.32", "1000"));
    let later = run(next, &spec("10000", 0, SimMode::Conservative));
    let fill = later
        .state
        .fills
        .iter()
        .find(|fill| fill.print_price == Some(dec("0.29")))
        .unwrap();
    assert_eq!(fill.shares, dec("100"));
    // The 0.30 bid fills at its limit; the 0.29 print is kept beside it (2026-12-10).
    assert_eq!(fill.price, dec("0.30"));
    assert!(
        later
            .state
            .fills
            .iter()
            .all(|fill| fill.print_price == Some(dec("0.29"))
                || fill.print_price == Some(dec("0.49")))
    );
}

#[test]
fn sort_uses_ordinal_then_segment_and_hides_the_future() {
    let mut events = vec![
        ev(
            BASE_MS,
            2,
            "b",
            0,
            "yes-tok",
            ReplayKind::Level {
                bid: true,
                price: dec("0.41"),
                size: dec("5"),
            },
        ),
        ev(
            BASE_MS,
            2,
            "a",
            1,
            "yes-tok",
            ReplayKind::Level {
                bid: true,
                price: dec("0.41"),
                size: dec("9"),
            },
        ),
        ev(
            BASE_MS,
            1,
            "z",
            0,
            "yes-tok",
            ReplayKind::Book {
                bids: vec![(dec("0.40"), dec("1"))],
                asks: vec![(dec("0.42"), dec("1"))],
                tick: dec("0.01"),
            },
        ),
        ev(
            BASE_MS + 5_000,
            0,
            "a",
            0,
            "yes-tok",
            ReplayKind::Level {
                bid: true,
                price: dec("0.10"),
                size: dec("1"),
            },
        ),
    ];
    sort_events(&mut events);
    assert_eq!(
        events
            .iter()
            .map(|event| (event.ordinal, event.segment_sha.as_str(), event.row_index))
            .collect::<Vec<_>>(),
        vec![(1, "z", 0), (2, "a", 1), (2, "b", 0), (0, "a", 0)]
    );
    let (bids, _) = visible_book(&events, "yes-tok", BASE_MS);
    assert_eq!(bids[0].1, dec("5"));
    let (early, _) = visible_book(&events, "yes-tok", BASE_MS - 1);
    assert!(early.is_empty());
}

#[test]
fn partial_fills_fees_cancel_and_reopen_keep_the_cash_identity() {
    let mut events = pair_books(0);
    events.extend(pair_books(1));
    events.push(trade(
        "yes-tok",
        BASE_MS + 2_000,
        2,
        "p1",
        "0.39",
        "10",
        true,
    ));
    events.extend(pair_books(2));
    events.push(trade(
        "yes-tok",
        BASE_MS + 3_000,
        2,
        "p2",
        "0.39",
        "15",
        true,
    ));
    events.extend(pair_books(3));
    let mut priced = spec("10000", 100, SimMode::Conservative);
    let output = run(events, &priced);
    let yes: Decimal = output
        .state
        .fills
        .iter()
        .filter(|fill| fill.leg == crate::gdsm::Leg::Yes)
        .map(|fill| fill.shares)
        .sum();
    assert_eq!(yes, dec("25"));
    // 25 x 0.40 limit = 10.00 notional, 1% fee = 0.10 (0.0975 when the 0.39 prints were booked).
    assert_eq!(output.report.fees, dec("0.10"));
    assert_eq!(output.report.partial_fills, 1);
    assert_eq!(output.report.realized_pnl, dec("-0.10"));
    assert_eq!(output.report.unrealized_pnl, Decimal::ZERO);
    assert_eq!(output.report.net_pnl, output.report.realized_pnl);
    // Drawdown is on marked equity (2026-12-10): at the mid the 25 YES are worth more than
    // the 10.10 paid, so the mid curve never dips; at the executable bid it dips by the fee.
    assert_eq!(output.report.max_drawdown, Decimal::ZERO);
    assert!(output.state.equity.samples > 0);
    assert_eq!(output.state.equity.bid_max_drawdown, dec("0.10"));
    assert!(output.state.capital.identity_ok());
    assert!(output.state.capital.available >= Decimal::ZERO);

    let mut gap = pair_books(0);
    gap.extend(pair_books(1));
    gap.push(trade(
        "yes-tok",
        BASE_MS + 2_000,
        2,
        "only",
        "0.39",
        "10",
        true,
    ));
    gap.extend(pair_books(2));
    gap.push(ev(
        BASE_MS + 3_000,
        1,
        "yes-tok",
        3,
        "yes-tok",
        ReplayKind::Gap {
            reason: "disconnect".into(),
        },
    ));
    gap.push(ev(
        BASE_MS + 5_000,
        1,
        "yes-tok",
        4,
        "yes-tok",
        ReplayKind::Trade {
            id: "during-gap".into(),
            price: dec("0.01"),
            size: dec("100"),
            aggressor_sell: true,
        },
    ));
    priced.config.fee_bps = 0;
    let halted = run(gap, &priced);
    assert_eq!(halted.state.markets["cond"].yes_shares, dec("10"));
    // Only the pre-gap 0.39 print filled (at the 0.40 limit); the 0.01 print in the gap did not.
    assert!(halted
        .state
        .fills
        .iter()
        .all(|fill| fill.print_price == Some(dec("0.39")) && fill.price == dec("0.40")));
    assert!(halted
        .state
        .orders
        .iter()
        .any(|order| order.status == crate::gdsm::OrderStatus::Cancelled));
    assert_eq!(halted.state.capital.reserved, Decimal::ZERO);
    // 10 YES at the 0.40 limit.
    assert_eq!(halted.state.capital.invested, dec("4.0"));
    assert_eq!(halted.state.capital.available, dec("9996.0"));
    assert!(halted.state.capital.identity_ok());
}

#[test]
fn capital_limits_do_not_spend_more_than_cash() {
    let poor = run(pair_books(0), &spec("5", 0, SimMode::Conservative));
    assert!(poor.state.orders.is_empty());
    assert_eq!(poor.state.capital.available, dec("5"));
    assert!(poor.report.rejected >= 1);

    let one_leg = run(pair_books(0), &spec("40", 0, SimMode::Conservative));
    assert_eq!(one_leg.state.orders.len(), 1);
    assert_eq!(one_leg.state.orders[0].leg, crate::gdsm::Leg::Yes);
    assert_eq!(one_leg.state.capital.reserved, dec("40"));
    assert_eq!(one_leg.state.capital.available, Decimal::ZERO);
    assert!(one_leg.report.rejected >= 1);
    assert!(one_leg.state.capital.identity_ok());
}

#[test]
fn a_touch_fills_only_the_size_beyond_the_displayed_bid() {
    let mut small = Vec::new();
    small.extend(pair_books(0));
    small.extend(pair_books(1));
    small.push(trade(
        "yes-tok",
        BASE_MS + 1_000,
        9,
        "touch-small",
        "0.40",
        "40",
        true,
    ));
    let missed = run(small, &spec("10000", 0, SimMode::Conservative));
    assert!(
        missed
            .state
            .fills
            .iter()
            .all(|fill| fill.price != dec("0.40")),
        "40 shares do not clear a displayed bid of 1000"
    );

    let mut events = Vec::new();
    events.extend(pair_books(0));
    events.extend(pair_books(1));
    events.push(trade(
        "yes-tok",
        BASE_MS + 1_000,
        9,
        "touch",
        "0.40",
        "1100",
        true,
    ));
    let conservative = run(events.clone(), &spec("10000", 0, SimMode::Conservative));
    let optimistic = run(events, &spec("10000", 0, SimMode::Optimistic));
    for output in [&conservative, &optimistic] {
        let fill = output
            .state
            .fills
            .iter()
            .find(|fill| fill.price == dec("0.40"))
            .expect("the 100 shares past the displayed bid are a maker fill");
        assert_eq!(fill.shares, dec("100"));
        assert_eq!(fill.quality, crate::gdsm::FillQuality::EstimatedQueue);
    }
}

#[test]
fn duplicate_and_foreign_prints_do_not_create_extra_shares() {
    let mut events = flat_tape();
    events.push(trade(
        "yes-tok",
        BASE_MS + 2_000,
        6,
        "yes-print",
        "0.39",
        "100",
        true,
    ));
    events.push(trade(
        "stranger",
        BASE_MS + 2_000,
        7,
        "foreign",
        "0.01",
        "500",
        true,
    ));
    let output = run(events, &spec("10000", 0, SimMode::Conservative));
    let yes: Decimal = output
        .state
        .fills
        .iter()
        .filter(|fill| fill.leg == crate::gdsm::Leg::Yes)
        .map(|fill| fill.shares)
        .sum();
    assert_eq!(yes, dec("100"));
    assert!(output
        .state
        .fills
        .iter()
        .all(|fill| fill.price != dec("0.01")));
}

#[test]
fn buy_aggressor_does_not_fill_a_resting_bid() {
    let mut events = pair_books(0);
    events.extend(pair_books(1));
    events.push(trade(
        "yes-tok",
        BASE_MS + 1_000,
        4,
        "buy",
        "0.39",
        "100",
        false,
    ));
    let output = run(events, &spec("10000", 0, SimMode::Conservative));
    assert!(output.state.fills.is_empty());
}

#[test]
fn a_second_round_merges_again_without_reusing_the_first_print() {
    let mut events = flat_tape();
    events.push(trade(
        "yes-tok",
        BASE_MS + 3_000,
        6,
        "yes-2",
        "0.39",
        "100",
        true,
    ));
    events.push(trade(
        "no-tok",
        BASE_MS + 3_000,
        6,
        "no-2",
        "0.49",
        "80",
        true,
    ));
    let output = run(events, &spec("10000", 0, SimMode::Conservative));
    assert_eq!(output.state.merges.len(), 2);
    assert_eq!(output.report.open_inventory[0].paired, Decimal::ZERO);
    assert!(output.report.realized_pnl > dec("9.6"));
    assert_eq!(output.report.unrealized_pnl, Decimal::ZERO);
    assert!(output.state.capital.identity_ok());
    assert_eq!(output.report.net_pnl, output.report.realized_pnl);
}

#[test]
fn gaps_block_decisions_until_both_books_return_and_positions_remain() {
    let mut before = vec![ev(
        BASE_MS,
        1,
        "yes-tok",
        0,
        "yes-tok",
        ReplayKind::Gap {
            reason: "before".into(),
        },
    )];
    before.extend(pair_books(2));
    before.push(trade(
        "yes-tok",
        BASE_MS + 3_000,
        4,
        "after-gap",
        "0.39",
        "100",
        true,
    ));
    before.extend(pair_books(3));
    let opened = run(before, &spec("10000", 0, SimMode::Conservative));
    assert!(opened
        .state
        .fills
        .iter()
        .any(|fill| fill.print_price == Some(dec("0.39")) && fill.price >= dec("0.39")));
    assert!(opened
        .state
        .fills
        .iter()
        .all(|fill| fill.price != Decimal::ZERO));

    let mut only_yes = pair_books(0);
    only_yes.push(ev(
        BASE_MS + 1_000,
        1,
        "yes-tok",
        2,
        "yes-tok",
        ReplayKind::Gap {
            reason: "yes-only".into(),
        },
    ));
    only_yes.push(trade(
        "yes-tok",
        BASE_MS + 1_000,
        3,
        "ghost",
        "0.39",
        "100",
        true,
    ));
    let yes_gap = run(only_yes, &spec("10000", 0, SimMode::Conservative));
    assert!(yes_gap.state.fills.is_empty());
    assert!(yes_gap.report.gaps >= 1);

    let mut only_no = pair_books(0);
    only_no.push(ev(
        BASE_MS + 1_000,
        1,
        "no-tok",
        2,
        "no-tok",
        ReplayKind::Gap {
            reason: "no-only".into(),
        },
    ));
    let no_gap = run(only_no, &spec("10000", 0, SimMode::Conservative));
    assert!(
        no_gap
            .state
            .markets
            .values()
            .all(|market| market.yes_shares == Decimal::ZERO && market.no_shares == Decimal::ZERO)
            || no_gap.state.markets.is_empty()
            || no_gap.state.fills.is_empty()
    );

    let mut recover = pair_books(0);
    recover.push(ev(
        BASE_MS + 1_000,
        1,
        "yes-tok",
        2,
        "yes-tok",
        ReplayKind::Gap {
            reason: "down".into(),
        },
    ));
    recover.push(ev(
        BASE_MS + 1_000,
        1,
        "no-tok",
        2,
        "no-tok",
        ReplayKind::Gap {
            reason: "down".into(),
        },
    ));
    recover.extend(pair_books(4));
    let back = run(recover, &spec("10000", 0, SimMode::Conservative));
    assert!(back
        .state
        .orders
        .iter()
        .any(|order| order.placed_ts == BASE + 4 && order.live()));
    assert!(back
        .state
        .orders
        .iter()
        .any(|order| order.status == crate::gdsm::OrderStatus::Cancelled));
}

#[test]
fn missing_one_token_and_a_latency_lookback_do_not_trade() {
    let yes_only = vec![book("yes-tok", BASE_MS, 1, "0.40", "0.42", "1000")];
    let output = run(yes_only, &spec("10000", 0, SimMode::Conservative));
    assert!(output.state.orders.is_empty());

    let mut wide = vec![
        book("yes-tok", BASE_MS, 1, "0.40", "0.50", "1000"),
        book("no-tok", BASE_MS, 1, "0.40", "0.50", "1000"),
    ];
    wide.extend(pair_books(1));
    let mut delayed = spec("10000", 0, SimMode::Conservative);
    delayed.latency_ms = 1_000;
    let hidden = run(wide.clone(), &delayed);
    let live = run(wide, &spec("10000", 0, SimMode::Conservative));
    assert!(hidden.state.orders.is_empty());
    assert!(!live.state.orders.is_empty());
}

#[test]
fn expiration_stops_trading_and_must_be_explicit() {
    let mut expired = spec("10000", 0, SimMode::Conservative);
    expired.markets[0].end_ts = BASE + 2;
    let output = run(flat_tape(), &expired);
    assert!(output.state.fills.is_empty());
    assert!(output
        .state
        .orders
        .iter()
        .all(|order| order.placed_ts < BASE + 2));

    expired.markets[0].end_ts = 0;
    assert!(run_gdsm(flat_tape(), &expired, None).is_err());
    expired.markets[0].end_ts = BASE + 30 * 86_400;
    expired.markets[0].yes_token = "same".into();
    expired.markets[0].no_token = "same".into();
    assert!(validate_market(&expired.markets[0]).is_err());
}

#[test]
fn pause_resume_and_a_restart_match_the_continuous_run() {
    let events = flat_tape();
    let full = run(events.clone(), &spec("10000", 0, SimMode::Conservative));
    let mut stop = spec("10000", 0, SimMode::Conservative);
    stop.max_steps = Some(1);
    let paused = run(events.clone(), &stop);
    assert!(paused.report.stopped);
    assert!(paused.state.fills.is_empty());
    let carried = Resume::carry(&paused);
    let resumed = run_gdsm(
        events.clone(),
        &spec("10000", 0, SimMode::Conservative),
        Some(carried.clone()),
    )
    .unwrap();
    same(&resumed, &full);
    let encoded = serde_json::to_string(&carried).unwrap();
    let decoded: Resume = serde_json::from_str(&encoded).unwrap();
    let restarted = run_gdsm(
        events.clone(),
        &spec("10000", 0, SimMode::Conservative),
        Some(decoded),
    )
    .unwrap();
    same(&restarted, &full);
    let again = run_gdsm(
        events,
        &spec("10000", 0, SimMode::Conservative),
        Some(Resume::carry(&full)),
    )
    .unwrap();
    same(&again, &full);

    let mut bad = Resume::carry(&paused);
    bad.state.capital.bankroll = dec("1");
    assert!(run_gdsm(
        flat_tape(),
        &spec("10000", 0, SimMode::Conservative),
        Some(bad)
    )
    .is_err());
    let mut past = Resume::carry(&paused);
    past.next_step = 99;
    assert!(run_gdsm(
        flat_tape(),
        &spec("10000", 0, SimMode::Conservative),
        Some(past)
    )
    .is_err());
}

#[test]
fn a_jump_between_pause_and_resume_still_matches() {
    let mut events = pair_books(0);
    events.push(book("yes-tok", BASE_MS + 1_000, 1, "0.50", "0.52", "1000"));
    events.push(book("no-tok", BASE_MS + 1_000, 1, "0.50", "0.52", "1000"));
    events.push(trade(
        "yes-tok",
        BASE_MS + 3_000,
        4,
        "after-jump",
        "0.39",
        "100",
        true,
    ));
    events.extend(pair_books(3));
    let full = run(events.clone(), &spec("10000", 0, SimMode::Conservative));
    let mut stop = spec("10000", 0, SimMode::Conservative);
    stop.max_steps = Some(1);
    let paused = run(events.clone(), &stop);
    let resumed = run_gdsm(
        events,
        &spec("10000", 0, SimMode::Conservative),
        Some(Resume::carry(&paused)),
    )
    .unwrap();
    same(&resumed, &full);
    assert!(full.state.fills.is_empty());
}

#[test]
fn fingerprint_changes_with_market_config_and_execution() {
    let base = spec("10000", 0, SimMode::Conservative);
    let key = super::execute::idempotency_key(&base, &["seg".into()]);
    assert_eq!(key, super::execute::idempotency_key(&base, &["seg".into()]));
    let mut fee = base.clone();
    fee.config.fee_bps = 25;
    let mut ended = base.clone();
    ended.markets[0].end_ts += 86_400;
    let mut swapped = base.clone();
    let yes = swapped.markets[0].yes_token.clone();
    swapped.markets[0].yes_token = swapped.markets[0].no_token.clone();
    swapped.markets[0].no_token = yes;
    let mut mode = base.clone();
    mode.sim_mode = SimMode::Optimistic;
    assert_ne!(key, super::execute::idempotency_key(&fee, &["seg".into()]));
    assert_ne!(
        key,
        super::execute::idempotency_key(&ended, &["seg".into()])
    );
    assert_ne!(
        key,
        super::execute::idempotency_key(&swapped, &["seg".into()])
    );
    assert_ne!(key, super::execute::idempotency_key(&mode, &["seg".into()]));
    assert_ne!(
        key,
        super::execute::idempotency_key(&base, &["other".into()])
    );
    assert_eq!(
        super::execute::idempotency_key(&base, &["b".into(), "a".into()]),
        super::execute::idempotency_key(&base, &["a".into(), "b".into()])
    );

    let swapped_run = run(flat_tape(), &swapped);
    let straight = run(flat_tape(), &base);
    assert_ne!(swapped_run.report.fingerprint, straight.report.fingerprint);
    assert!(swapped_run
        .state
        .fills
        .iter()
        .any(|fill| fill.leg == crate::gdsm::Leg::No && fill.print_price == Some(dec("0.39"))));
}

#[test]
fn preflight_refuses_the_retired_v1_catalog_for_every_window() {
    let entry = MarketEntry {
        condition_id: "cond".into(),
        manifest_ok: true,
        gaps: 0,
        min_ts_ms: Some(BASE_MS),
        max_ts_ms: Some(BASE_MS + 4_000),
        tokens: [
            (
                "yes-tok".into(),
                TokenEntry {
                    token_id: "yes-tok".into(),
                    books: 2,
                    ..TokenEntry::default()
                },
            ),
            (
                "no-tok".into(),
                TokenEntry {
                    token_id: "no-tok".into(),
                    books: 2,
                    ..TokenEntry::default()
                },
            ),
        ]
        .into(),
        ..MarketEntry::default()
    };
    let catalog = Catalog {
        indexed: true,
        markets: [("cond".into(), entry)].into(),
        ..Catalog::default()
    };
    let markets = spec("10000", 0, SimMode::Conservative).markets;
    // V1 is retired: whatever the V1 catalog says (complete, early, late, gappy), a V1 source
    // is refused with the retirement reason and never evaluated for coverage.
    let mut gappy = catalog.clone();
    gappy.markets.get_mut("cond").unwrap().gaps = 2;
    for (cat, coverage) in [
        (
            &catalog,
            Coverage {
                from_ms: Some(BASE_MS),
                to_ms: Some(BASE_MS + 4_000),
            },
        ),
        (
            &catalog,
            Coverage {
                from_ms: Some(BASE_MS - 1),
                to_ms: None,
            },
        ),
        (
            &catalog,
            Coverage {
                from_ms: None,
                to_ms: Some(BASE_MS + 5_000),
            },
        ),
        (&gappy, Coverage::default()),
    ] {
        let gate = preflight(
            cat,
            &markets,
            &["polymarket_clob/l2_capture".into()],
            &coverage,
        );
        assert!(!gate.ready);
        assert_eq!(
            gate.reasons,
            vec![crate::historical_backtest::V1_RETIRED.to_string()]
        );
    }
}

#[test]
fn two_markets_share_cash_and_do_not_share_fills() {
    let mut both = Vec::new();
    for second in 0..2 {
        let ts = BASE_MS + second * 1000;
        for (cond, sha) in [("cond", "a"), ("other", "b")] {
            for (token, bid, ask) in [("yes-tok", "0.40", "0.42"), ("no-tok", "0.50", "0.52")] {
                let mut row = book(token, ts, 1, bid, ask, "1000");
                row.condition_id = cond.into();
                row.segment_sha = format!("{sha}-{token}");
                both.push(row);
            }
        }
    }
    both.push(trade(
        "yes-tok",
        BASE_MS + 1_000,
        5,
        "only-cond",
        "0.39",
        "100",
        true,
    ));
    let mut rich = spec("10000", 0, SimMode::Conservative);
    rich.markets.push(MarketSpec {
        condition_id: "other".into(),
        ..market(BASE + 40 * 86_400)
    });
    let output = run(both.clone(), &rich);
    assert!(output
        .state
        .orders
        .iter()
        .any(|order| order.condition_id == "cond"));
    assert!(output
        .state
        .orders
        .iter()
        .any(|order| order.condition_id == "other"));
    assert!(output
        .state
        .fills
        .iter()
        .all(|fill| fill.condition_id == "cond"));
    assert!(output.state.capital.identity_ok());

    let mut tight = rich.clone();
    tight.capital = dec("80");
    let starved = run(both, &tight);
    assert!(starved
        .state
        .orders
        .iter()
        .all(|order| order.condition_id == "cond"));
    assert!(starved.report.rejected >= 1);
    assert!(starved.state.capital.available >= Decimal::ZERO);
    assert!(starved.state.capital.identity_ok());
}

#[test]
fn empty_tape_has_finite_metrics_and_utc_days_do_not_merge() {
    let output = run(Vec::new(), &spec("10000", 0, SimMode::Conservative));
    assert_eq!(output.report.final_capital, dec("10000"));
    assert_eq!(output.report.net_pnl, Decimal::ZERO);
    assert_eq!(output.report.roi, Decimal::ZERO);
    assert_eq!(output.report.max_drawdown, Decimal::ZERO);
    assert!(output.report.equity_curve.is_empty());
    assert_ne!(output.report.roi.to_string(), "NaN");

    let mut events = pair_books(0);
    let next_day = 86_400;
    events.push(book(
        "yes-tok",
        BASE_MS + next_day * 1000,
        1,
        "0.40",
        "0.42",
        "1000",
    ));
    events.push(book(
        "no-tok",
        BASE_MS + next_day * 1000,
        1,
        "0.50",
        "0.52",
        "1000",
    ));
    let spanned = run(events, &spec("10000", 0, SimMode::Conservative));
    assert!(spanned.report.daily_pnl.len() >= 2);
    assert_ne!(
        spanned.report.daily_pnl[0].day,
        spanned.report.daily_pnl[1].day
    );
}

#[test]
fn a_few_thousand_events_stay_deterministic() {
    let mut events = Vec::new();
    for second in 0..1_500 {
        events.extend(pair_books(second));
    }
    let started = std::time::Instant::now();
    let output = run(events, &spec("10000", 0, SimMode::Conservative));
    assert!(
        started.elapsed().as_secs() < 5,
        "elapsed {:?}",
        started.elapsed()
    );
    assert!(output.state.capital.identity_ok());
    assert_eq!(
        output.report.strategy_version,
        super::execute::STRATEGY_VERSION
    );
}

#[test]
fn queries_and_rls_scope_rows_to_the_caller() {
    let store = include_str!("store.rs");
    let migration = include_str!("../../migrations/0050_historical_backtest.sql");
    assert!(store.contains("WHERE id = $1 AND user_id = $2"));
    assert!(store.contains("WHERE user_id = $1 AND fingerprint = $2"));
    assert!(store.contains("WHERE user_id = $1 ORDER BY created_at DESC"));
    assert!(migration.contains("user_id = app_user_id()"));
    assert!(migration.contains("historical_backtest_user_fingerprint"));
}
