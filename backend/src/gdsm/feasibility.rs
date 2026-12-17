//! Second-leg completion feasibility before opening new inventory (first-leg gate).

use serde::Serialize;

use super::engine::{
    buy_on_tick, floor_to_tick, max_second_leg_price, pair_ok, post_only_bid, valid_tick, Book,
    GdsmConfig, Leg, MarketSnap, Regime,
};
use rust_decimal::Decimal;

fn zero() -> Decimal {
    Decimal::ZERO
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SecondLegFeasibility {
    pub feasible: bool,
    pub code: &'static str,
    pub detail: String,
}

impl SecondLegFeasibility {
    fn reject(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            feasible: false,
            code,
            detail: detail.into(),
        }
    }

    fn ok(detail: impl Into<String>) -> Self {
        Self {
            feasible: true,
            code: "ok",
            detail: detail.into(),
        }
    }
}

/// After leg `first` fills near `first_limit`, can the opposite leg be bid post-only within pair economics?
pub fn assess_second_leg_completion(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    first: Leg,
    first_avg: Decimal,
    clip_shares: Decimal,
) -> SecondLegFeasibility {
    if first_avg <= zero() {
        return SecondLegFeasibility::reject("missing_avg", "first leg average unset");
    }
    let Some(max_cap) = max_second_leg_price(cfg, first_avg) else {
        return SecondLegFeasibility::reject(
            "no_second_leg_cap",
            "max_second_leg_price is zero at this average",
        );
    };
    let second = first.other();
    let book = match second {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let Some(ask) = book.best_ask().map(|l| l.price) else {
        return SecondLegFeasibility::reject("missing_opposite_ask", "opposite leg has no ask");
    };
    if ask > max_cap + book.tick_size {
        return SecondLegFeasibility::reject(
            "opposite_ask_above_cap",
            format!("ask={ask} above max_second_leg={max_cap}"),
        );
    }
    let flow = (snap.signed_flow.abs() / Decimal::from(1000)).min(Decimal::new(1, 2));
    let raw = post_only_bid(book, Regime::Quiet, zero(), flow);
    let Some(post_only) = raw.and_then(|px| buy_on_tick(book, px)) else {
        return SecondLegFeasibility::reject(
            "no_post_only_opposite",
            "no valid post-only bid on opposite leg",
        );
    };
    let economic_bid = post_only.min(max_cap);
    let economic_bid = match buy_on_tick(book, economic_bid) {
        Some(px) => px,
        None => {
            return SecondLegFeasibility::reject(
                "economic_bid_not_post_only",
                format!("capped bid {economic_bid} is not post-only (ask={ask} max_cap={max_cap})"),
            );
        }
    };
    let pair_prices = match first {
        Leg::Yes => (first_avg, economic_bid),
        Leg::No => (economic_bid, first_avg),
    };
    if !pair_ok(cfg, pair_prices.0, pair_prices.1) {
        return SecondLegFeasibility::reject(
            "pair_not_ok_at_cap",
            format!("yes={} no={} breaks pair_ok", pair_prices.0, pair_prices.1),
        );
    }
    if opposite_bid_depth_usd(book, economic_bid) < cfg.min_depth_usd {
        return SecondLegFeasibility::reject(
            "insufficient_opposite_depth",
            format!(
                "opposite bid depth below min_depth_usd={}",
                cfg.min_depth_usd
            ),
        );
    }
    // The clip actually opened by the first leg must be completable from offered size
    // that the second leg is allowed to pay. Without this, `min_depth_usd` (a metadata
    // floor) can pass while the executable side of the book cannot absorb the clip at
    // any price inside `max_second_leg_price` — the exact failure mode on heavily
    // skewed geopolitical markets.
    if clip_shares > zero() {
        let offered = executable_ask_depth(book, max_cap);
        if offered < clip_shares {
            return SecondLegFeasibility::reject(
                "insufficient_executable_liquidity",
                format!(
                    "asks at or below max_cap={max_cap} carry {offered} shares; clip needs {clip_shares}"
                ),
            );
        }
    }
    SecondLegFeasibility::ok(format!(
        "economic_bid={economic_bid} ask={ask} max_cap={max_cap}"
    ))
}

/// Shares offered on the ask side at prices the second leg is allowed to pay.
pub fn executable_ask_depth(book: &Book, max_px: Decimal) -> Decimal {
    book.asks
        .iter()
        .filter(|level| level.price <= max_px)
        .map(|level| level.size)
        .sum()
}

/// Hybrid decision codes. Stable machine-readable reasons for the fallback gate.
pub const HYBRID_SIMULTANEOUS_FEASIBLE: &str = "hybrid_simultaneous_feasible";
pub const HYBRID_FALLBACK_FIRST_LEG_ALLOWED: &str = "hybrid_fallback_first_leg_allowed";
pub const HYBRID_FALLBACK_SECOND_LEG_ECONOMICS_FAILED: &str =
    "hybrid_fallback_second_leg_economics_failed";
pub const HYBRID_FALLBACK_LIQUIDITY_FAILED: &str = "hybrid_fallback_liquidity_failed";
pub const HYBRID_FALLBACK_EXPOSURE_LIMIT: &str = "hybrid_fallback_exposure_limit";
pub const HYBRID_FALLBACK_RESIDUAL_RISK_FAILED: &str = "hybrid_fallback_residual_risk_failed";

/// Risk context for a first-leg-only entry. All values are pre-computed by the engine so
/// this module stays a pure function of explicit numbers.
#[derive(Clone, Debug, Default)]
pub struct FallbackRiskInputs {
    /// Unpaired cost already open on this market plus pending reservations plus the clip.
    pub projected_unpaired_market_usd: Decimal,
    /// Unpaired cost across the book plus pending reservations plus the clip.
    pub projected_unpaired_total_usd: Decimal,
    /// `inventory_lifecycle::market_blocks_new_first_leg` for the market phase.
    pub market_blocks_first_leg: bool,
    /// Seconds until the market closes, when known.
    pub seconds_to_close: Option<i64>,
    /// Average cost of unpaired inventory already held on the first leg, when the order would
    /// add to it. The completion path is judged at the worse of this and the new limit.
    pub held_avg: Option<Decimal>,
}

/// Outcome of the Hybrid first-leg-only decision (branch B/C of the Hybrid tree).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FirstLegOnlyAssessment {
    pub allowed: bool,
    pub code: String,
    pub detail: String,
    pub first: String,
    pub second_leg: SecondLegFeasibility,
}

/// Passive completion path for a first leg bought at `first_avg` (2026-12-10).
///
/// A first leg is only worth opening (or adding to) when the missing leg can realistically be
/// bought **passively** inside the pair ceiling. The resting completion bid would sit at
/// `min(opposite best bid, cap)` where `cap = max_second_leg_price(first_avg)` rounded down to
/// the opposite book's tick. A displayed ask is not a passive buy price, so the ask is not used.
///
/// The completion gap is how far the opposite best bid sits above that cap, in the opposite
/// book's ticks: `gap = ceil((opposite_bid - cap) / tick)`, never below 0. The path is realistic
/// when `gap <= allowed_gap_ticks`: with the default 0 a completion bid could already rest at
/// the current opposite touch, so the pair `first_avg + opposite_bid` clears `max_pair_cost`
/// and `min_net_edge` today. A larger gap means the opposite outcome has to fall before any
/// completion is possible, which is the unpaired-accumulation pattern of the 2026-12-10
/// retrospective (NO at 0.05 against YES bid 0.94: cap 0.92, gap 2-3 ticks).
///
/// Requires valid tick metadata and a valid two-sided opposite book; never assumes a tick.
pub fn assess_passive_completion_path(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    first: Leg,
    first_avg: Decimal,
    allowed_gap_ticks: Decimal,
) -> SecondLegFeasibility {
    let book = match first.other() {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let Some(tick) = valid_tick(book.tick_size) else {
        return SecondLegFeasibility::reject(
            "invalid_tick_metadata",
            format!("opposite leg tick {} is missing or invalid", book.tick_size),
        );
    };
    if !book.valid() {
        return SecondLegFeasibility::reject(
            "opposite_book_invalid",
            "opposite leg has no valid two-sided book",
        );
    }
    let (Some(bid), Some(ask)) = (
        book.best_bid().map(|l| l.price),
        book.best_ask().map(|l| l.price),
    ) else {
        return SecondLegFeasibility::reject(
            "opposite_book_invalid",
            "opposite leg has no bid/ask",
        );
    };
    let Some(cap) = max_second_leg_price(cfg, first_avg) else {
        return SecondLegFeasibility::reject(
            "no_second_leg_cap",
            format!("max_second_leg_price is zero at first-leg average {first_avg}"),
        );
    };
    let cap_px = floor_to_tick(cap, tick);
    let gap = ((bid - cap_px) / tick).ceil().max(zero());
    if gap > allowed_gap_ticks {
        return SecondLegFeasibility::reject(
            "completion_path_unrealistic",
            format!(
                "opposite bid {bid} (ask {ask}) is {gap} ticks above the second-leg cap {cap_px} at first-leg average {first_avg}; allowed gap {allowed_gap_ticks}"
            ),
        );
    }
    let rest = cap_px.min(bid);
    if rest <= zero() || rest >= ask {
        return SecondLegFeasibility::reject(
            "no_post_only_completion",
            format!("completion bid {rest} is not a valid post-only bid (ask {ask})"),
        );
    }
    let (yes, no) = match first {
        Leg::Yes => (first_avg, rest),
        Leg::No => (rest, first_avg),
    };
    if !pair_ok(cfg, yes, no) {
        return SecondLegFeasibility::reject(
            "pair_not_ok_at_completion",
            format!("yes={yes} no={no} breaks pair economics"),
        );
    }
    SecondLegFeasibility {
        feasible: true,
        code: "completion_path_ok",
        detail: format!(
            "completion bid {rest} (opposite bid {bid}, ask {ask}, cap {cap_px}); gap {gap} <= {allowed_gap_ticks} ticks"
        ),
    }
}

fn liquidity_code(code: &str) -> bool {
    matches!(
        code,
        "insufficient_executable_liquidity"
            | "insufficient_opposite_depth"
            | "insufficient_own_depth"
    )
}

/// Branch B/C of the Hybrid decision tree: is a first-leg-only entry independently justified?
///
/// A first leg is only opened when the opposite leg can still be completed inside pair
/// economics (same gate the placement path enforces), exposure limits are respected, and the
/// residual horizon fits inside the market's remaining life. Any other outcome rejects with
/// an explicit code instead of silently falling back.
/// Entry feasibility for a **passive** first leg.
///
/// Legacy entry requires the opposite leg's **ask** to already fit `max_second_leg_price`, which
/// makes a two-sided quoting strategy impossible in any market whose asks sum above the pair cap
/// (the normal case: asks sum to ~1.00, so `ask_other + first_limit >= 0.99 > 0.97`).
///
/// A passive first leg does **not** require the opposite outcome to be cheap now. It requires:
/// the limit leaves a positive later `max_second_leg_price`, the limit does not cross our own
/// ask (it is at or below our best bid), and our own bid has `min_depth_usd`. The second-leg
/// order, once the first leg has actually filled, is still capped by
/// `max_second_leg_price(actual average)`.
pub fn assess_passive_first_leg_entry(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    first: Leg,
    first_limit: Decimal,
    clip_shares: Decimal,
    held_avg: Option<Decimal>,
) -> SecondLegFeasibility {
    if first_limit <= zero() {
        return SecondLegFeasibility::reject("missing_first_limit", "first leg limit unset");
    }
    // Adding to inventory already held on this leg: the completion has to cover the whole
    // position, so judge it at the worse (higher) of the held average and the new limit.
    let effective_avg = held_avg.map_or(first_limit, |held| held.max(first_limit));
    let Some(max_cap) = crate::gdsm::max_second_leg_price(cfg, effective_avg) else {
        return SecondLegFeasibility::reject(
            "no_second_leg_cap",
            "max_second_leg_price is zero at this first-leg limit",
        );
    };
    let own = match first {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let Some(bid) = own.best_bid().map(|l| l.price) else {
        return SecondLegFeasibility::reject(
            "missing_own_bid",
            "first leg has no bid to rest against",
        );
    };
    // `bid_plus_one` may lead the touch by one tick; it still has to stay strictly below the
    // ask. Every other quote mode rests at or below the best bid, as before.
    let lead = if cfg.first_leg_quote == crate::gdsm::pair_entry::FirstLegQuote::BidPlusOne {
        valid_tick(own.tick_size).unwrap_or(zero())
    } else {
        zero()
    };
    if first_limit > bid + lead {
        return SecondLegFeasibility::reject(
            "first_limit_crosses",
            format!("first limit {first_limit} is above the best bid {bid}"),
        );
    }
    if lead > zero() && own.best_ask().is_some_and(|ask| first_limit >= ask.price) {
        return SecondLegFeasibility::reject(
            "first_limit_crosses",
            format!("first limit {first_limit} is not strictly below the ask"),
        );
    }
    let depth_floor = first_limit.min(bid);
    let depth = own
        .bids
        .iter()
        .filter(|level| level.price >= depth_floor)
        .map(|level| level.price * level.size)
        .sum::<Decimal>();
    if depth < cfg.min_depth_usd {
        return SecondLegFeasibility::reject(
            "insufficient_own_depth",
            format!(
                "own bid depth {depth} below min_depth_usd={}",
                cfg.min_depth_usd
            ),
        );
    }
    let _ = clip_shares;
    let path = assess_passive_completion_path(
        snap,
        cfg,
        first,
        effective_avg,
        Decimal::from(cfg.first_leg_completion_gap_ticks),
    );
    if !path.feasible {
        return path;
    }
    SecondLegFeasibility {
        feasible: true,
        code: "passive_first_leg_ok",
        detail: format!(
            "first={first_limit} later_second_cap={max_cap}; {}",
            path.detail
        ),
    }
}

/// Deepest first-leg limit that still leaves room for a later second leg, bounded to
/// `max_ticks` below the touch. An expensive opposite bid does not push this price down.
pub fn passive_first_leg_limit(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    first: Leg,
    touch_limit: Decimal,
    max_ticks: u32,
    held_avg: Option<Decimal>,
) -> Option<Decimal> {
    let own = match first {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let tick = valid_tick(own.tick_size)?;
    let mut limit = floor_to_tick(touch_limit, tick);
    for _ in 0..=max_ticks {
        let assessment = assess_passive_first_leg_entry(snap, cfg, first, limit, zero(), held_avg);
        if assessment.feasible {
            return Some(limit);
        }
        // A deeper first leg leaves a higher second-leg cap, so these three can clear further
        // down (still bounded by `max_ticks` below the touch). Anything else cannot.
        if !matches!(
            assessment.code,
            "no_second_leg_cap" | "first_limit_crosses" | "completion_path_unrealistic"
        ) {
            return None;
        }
        limit -= tick;
        if limit <= tick {
            return None;
        }
    }
    None
}

pub fn assess_first_leg_only_entry(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    first: Leg,
    first_limit: Decimal,
    clip_shares: Decimal,
    risk: &FallbackRiskInputs,
) -> FirstLegOnlyAssessment {
    // Passive mode (opt-in): judge the first leg against a *passive* second leg (resting bid),
    // not against the opposite ask. Second-leg placement keeps its strict check.
    let second_leg = if cfg.first_leg_passive_entry {
        assess_passive_first_leg_entry(snap, cfg, first, first_limit, clip_shares, risk.held_avg)
    } else {
        let avg = risk
            .held_avg
            .map_or(first_limit, |held| held.max(first_limit));
        assess_second_leg_completion(snap, cfg, first, avg, clip_shares)
    };
    let code = if !second_leg.feasible {
        if liquidity_code(second_leg.code) {
            HYBRID_FALLBACK_LIQUIDITY_FAILED
        } else {
            HYBRID_FALLBACK_SECOND_LEG_ECONOMICS_FAILED
        }
    } else if risk.projected_unpaired_market_usd > cfg.max_unpaired_per_market_usd
        || risk.projected_unpaired_total_usd > cfg.max_unpaired_total_usd
    {
        HYBRID_FALLBACK_EXPOSURE_LIMIT
    } else if risk.market_blocks_first_leg
        || risk
            .seconds_to_close
            .is_some_and(|secs| secs <= cfg.opening_horizon_secs())
    {
        HYBRID_FALLBACK_RESIDUAL_RISK_FAILED
    } else {
        HYBRID_FALLBACK_FIRST_LEG_ALLOWED
    };
    let allowed = code == HYBRID_FALLBACK_FIRST_LEG_ALLOWED;
    let detail = if !second_leg.feasible {
        second_leg.detail.clone()
    } else if allowed {
        second_leg.detail.clone()
    } else if code == HYBRID_FALLBACK_EXPOSURE_LIMIT {
        format!(
            "projected unpaired market={} total={} vs caps {} / {}",
            risk.projected_unpaired_market_usd,
            risk.projected_unpaired_total_usd,
            cfg.max_unpaired_per_market_usd,
            cfg.max_unpaired_total_usd
        )
    } else {
        format!(
            "opening horizon secs={} vs seconds_to_close={:?} blocks_first_leg={}",
            cfg.opening_horizon_secs(),
            risk.seconds_to_close,
            risk.market_blocks_first_leg
        )
    };
    FirstLegOnlyAssessment {
        allowed,
        code: code.to_string(),
        detail,
        first: format!("{first:?}").to_lowercase(),
        second_leg,
    }
}

/// Simultaneous entry: require both directions feasible if either leg fills first.
pub fn assess_simultaneous_entry(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    yes_limit: Decimal,
    no_limit: Decimal,
    clip_shares: Decimal,
) -> SecondLegFeasibility {
    if !pair_ok(cfg, yes_limit, no_limit) {
        return SecondLegFeasibility::reject(
            "pair_not_ok",
            format!("yes={yes_limit} no={no_limit}"),
        );
    }
    let yes_first = assess_second_leg_completion(snap, cfg, Leg::Yes, yes_limit, clip_shares);
    if !yes_first.feasible {
        return SecondLegFeasibility::reject("yes_first_path", yes_first.detail);
    }
    let no_first = assess_second_leg_completion(snap, cfg, Leg::No, no_limit, clip_shares);
    if !no_first.feasible {
        return SecondLegFeasibility::reject("no_first_path", no_first.detail);
    }
    SecondLegFeasibility::ok("both single-leg completion paths feasible".to_string())
}

fn opposite_bid_depth_usd(book: &Book, at_or_below: Decimal) -> Decimal {
    book.bids
        .iter()
        .filter(|l| l.price <= at_or_below)
        .map(|l| l.price * l.size)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{dec, paper_10k, Book, Level, MarketSnap};

    fn book(bid: &str, bsz: &str, ask: &str, asz: &str) -> Book {
        Book {
            bids: vec![Level {
                price: dec(bid),
                size: dec(bsz),
            }],
            asks: vec![Level {
                price: dec(ask),
                size: dec(asz),
            }],
            tick_size: dec("0.01"),
        }
    }

    fn snap(now: i64, yes: Book, no: Book) -> MarketSnap {
        MarketSnap {
            condition_id: "c1".into(),
            event_group: "eg".into(),
            title: "t".into(),
            yes_token: "y".into(),
            no_token: "n".into(),
            liquidity_usd: dec("5000"),
            yes,
            no,
            trades: vec![],
            data_ok: true,
            book_ts: now,
            venue_confirmed_ts: 0,
            jump: zero(),
            volatility: dec("0.01"),
            neg_risk: false,
            closed: false,
            resolved: false,
            end_ts: now + 30 * 86_400,
            tags: vec!["geopolitics".into()],
            binary: true,
            signed_flow: zero(),
        }
    }

    #[test]
    fn opposite_ask_above_cap_rejects_first_leg_path() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let avg_no = dec("0.3745");
        let max_yes = max_second_leg_price(&cfg, avg_no).unwrap();
        let yes = book("0.58", "500", "0.64", "500");
        assert!(dec("0.64") > max_yes);
        let s = snap(now, yes, book("0.36", "500", "0.39", "500"));
        let out = assess_second_leg_completion(&s, &cfg, Leg::No, avg_no, dec("40"));
        assert!(!out.feasible);
        assert_eq!(out.code, "opposite_ask_above_cap");
    }

    #[test]
    fn completion_gap_ticks_use_exact_tick_rounding_at_cap_boundaries() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        // first_avg 0.40 -> cap 0.58. Opposite bid 0.60 is exactly 2 ticks above the cap
        // (ceil((0.60 - 0.58) / 0.01) = 2), not 1 or 3.
        let s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.60", "800", "0.63", "800"),
        );
        let gap2 = assess_passive_completion_path(&s, &cfg, Leg::Yes, dec("0.40"), dec("2"));
        assert!(gap2.feasible, "{}", gap2.detail);
        assert!(gap2.detail.contains("gap 2"));
        let gap1 = assess_passive_completion_path(&s, &cfg, Leg::Yes, dec("0.40"), dec("1"));
        assert_eq!(gap1.code, "completion_path_unrealistic");
        assert!(!gap1.feasible);

        // A cap between ticks must be floored before measuring the gap: avg 0.405 -> cap 0.575
        // -> tick floor 0.57; bid 0.58 is one tick above 0.57, not zero.
        let s2 = snap(
            now,
            book("0.405", "800", "0.43", "800"),
            book("0.58", "800", "0.61", "800"),
        );
        let floor_gap = assess_passive_completion_path(&s2, &cfg, Leg::Yes, dec("0.405"), dec("1"));
        assert!(floor_gap.feasible, "{}", floor_gap.detail);
        assert!(floor_gap.detail.contains("cap 0.57"));
        assert!(floor_gap.detail.contains("gap 1"));
        let zero = assess_passive_completion_path(&s2, &cfg, Leg::Yes, dec("0.405"), dec("0"));
        assert_eq!(zero.code, "completion_path_unrealistic");
    }

    #[test]
    fn balanced_book_allows_feasible_first_leg() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.52", "800", "0.55", "800"),
        );
        let out = assess_second_leg_completion(&s, &cfg, Leg::Yes, dec("0.40"), dec("30"));
        assert!(out.feasible, "{}", out.detail);
    }

    #[test]
    fn simultaneous_requires_both_directions() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let yes = book("0.40", "800", "0.43", "800");
        let no = book("0.52", "800", "0.55", "800");
        let s = snap(now, yes, no);
        assert!(assess_simultaneous_entry(&s, &cfg, dec("0.40"), dec("0.52"), dec("30")).feasible);
        let trap = snap(
            now,
            book("0.58", "500", "0.64", "500"),
            book("0.36", "500", "0.39", "500"),
        );
        assert!(
            !assess_simultaneous_entry(&trap, &cfg, dec("0.36"), dec("0.58"), dec("30")).feasible
        );
    }

    #[test]
    fn executable_liquidity_must_cover_the_clip_inside_the_cap() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        // NO asks: only 5 shares inside the cap, the rest sits above it.
        let no = Book {
            bids: vec![Level {
                price: dec("0.45"),
                size: dec("800"),
            }],
            asks: vec![
                Level {
                    price: dec("0.50"),
                    size: dec("5"),
                },
                Level {
                    price: dec("0.60"),
                    size: dec("1000"),
                },
            ],
            tick_size: dec("0.01"),
        };
        let s = snap(now, book("0.40", "800", "0.43", "800"), no);
        let cap = max_second_leg_price(&cfg, dec("0.40")).unwrap();
        assert!(
            dec("0.50") <= cap,
            "fixture must keep the ask inside the cap"
        );
        let out = assess_second_leg_completion(&s, &cfg, Leg::Yes, dec("0.40"), dec("30"));
        assert!(!out.feasible);
        assert_eq!(out.code, "insufficient_executable_liquidity");
    }

    #[test]
    fn skewed_market_never_offers_the_second_leg_inside_the_cap() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        // Production shape: 0.02 cheap side, 0.98 expensive side.
        let s = snap(
            now,
            book("0.02", "5000", "0.03", "5000"),
            book("0.97", "5000", "0.98", "5000"),
        );
        let out = assess_first_leg_only_entry(
            &s,
            &cfg,
            Leg::Yes,
            dec("0.02"),
            dec("1000"),
            &FallbackRiskInputs::default(),
        );
        // 2026-12-10: a first leg qualifies only with a realistic passive completion path.
        // The NO bid (0.97) sits above the most NO may cost after a 0.02 YES, so the missing
        // side cannot be bought inside the ceiling without the market moving: skip the entry.
        assert!(
            !out.allowed,
            "a cheap leg whose other side cannot be completed inside the cap is not a first leg: {}",
            out.detail
        );
        assert!(
            out.detail.contains("above the second-leg cap"),
            "{}",
            out.detail
        );
        let mut legacy = cfg.clone();
        legacy.first_leg_passive_entry = false;
        let denied = assess_first_leg_only_entry(
            &s,
            &legacy,
            Leg::Yes,
            dec("0.02"),
            dec("1000"),
            &FallbackRiskInputs::default(),
        );
        assert!(!denied.allowed, "legacy entry still refuses this book");
        assert_eq!(denied.code, HYBRID_FALLBACK_SECOND_LEG_ECONOMICS_FAILED);
    }

    #[test]
    fn first_leg_only_allowed_when_the_second_leg_is_completable() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.52", "800", "0.55", "800"),
        );
        let out = assess_first_leg_only_entry(
            &s,
            &cfg,
            Leg::Yes,
            dec("0.40"),
            dec("30"),
            &FallbackRiskInputs {
                seconds_to_close: Some(cfg.second_leg_timeout_secs * 10),
                ..FallbackRiskInputs::default()
            },
        );
        assert!(out.allowed, "{:?}", out);
        assert_eq!(out.code, HYBRID_FALLBACK_FIRST_LEG_ALLOWED);
    }

    #[test]
    fn first_leg_only_rejects_when_exposure_cap_is_hit() {
        let now = 1_700_000_000i64;
        let mut cfg = paper_10k();
        cfg.max_unpaired_per_market_usd = dec("10");
        let s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.52", "800", "0.55", "800"),
        );
        let out = assess_first_leg_only_entry(
            &s,
            &cfg,
            Leg::Yes,
            dec("0.40"),
            dec("30"),
            &FallbackRiskInputs {
                projected_unpaired_market_usd: dec("40"),
                projected_unpaired_total_usd: dec("40"),
                seconds_to_close: Some(cfg.second_leg_timeout_secs * 10),
                ..FallbackRiskInputs::default()
            },
        );
        assert!(!out.allowed);
        assert_eq!(out.code, HYBRID_FALLBACK_EXPOSURE_LIMIT);
    }

    #[test]
    fn first_leg_only_rejects_when_the_residual_horizon_does_not_fit() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let s = snap(
            now,
            book("0.40", "800", "0.43", "800"),
            book("0.52", "800", "0.55", "800"),
        );
        let out = assess_first_leg_only_entry(
            &s,
            &cfg,
            Leg::Yes,
            dec("0.40"),
            dec("30"),
            &FallbackRiskInputs {
                seconds_to_close: Some(cfg.second_leg_timeout_secs / 2),
                ..FallbackRiskInputs::default()
            },
        );
        assert!(!out.allowed);
        assert_eq!(out.code, HYBRID_FALLBACK_RESIDUAL_RISK_FAILED);
    }

    // ---- passive first-leg entry (architectural split) -------------------------------------

    fn risk_ok() -> FallbackRiskInputs {
        FallbackRiskInputs {
            projected_unpaired_market_usd: dec("40"),
            projected_unpaired_total_usd: dec("40"),
            market_blocks_first_leg: false,
            seconds_to_close: Some(30 * 86_400),
            held_avg: None,
        }
    }

    #[test]
    fn passive_entry_allows_first_leg_when_opposite_ask_is_above_cap() {
        // Real archive shape: ask_yes 0.51 + ask_no 0.51 = 1.02, 1-cent spread.
        let cfg = paper_10k();
        let now = 1_000;
        // Asks at 0.51 (the archive shape). With the corrected cap (0.98 - avg, edge checked
        // separately) a 0.50 ask would already complete a 0.48 first leg, so the opposite ask
        // has to sit at 0.51 for the legacy gate to refuse.
        let snap = snap(
            now,
            book("0.48", "200", "0.51", "200"),
            book("0.48", "200", "0.51", "200"),
        );
        // Legacy gate refuses: the opposite *ask* (0.51) cannot satisfy max_second_leg_price.
        let strict = assess_second_leg_completion(&snap, &cfg, Leg::Yes, dec("0.49"), dec("20"));
        assert!(!strict.feasible, "legacy entry must still refuse this book");
        assert_eq!(strict.code, "opposite_ask_above_cap");
        // Passive gate admits the same first leg even though the opposite ask is not cheap.
        let passive =
            assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, dec("0.48"), dec("20"), None);
        assert!(
            passive.feasible,
            "passive entry must admit: {}",
            passive.detail
        );
        assert_eq!(passive.code, "passive_first_leg_ok");
        let routed =
            assess_first_leg_only_entry(&snap, &cfg, Leg::Yes, dec("0.48"), dec("20"), &risk_ok());
        assert!(
            routed.allowed,
            "paper_10k routes to passive entry: {}",
            routed.detail
        );
        let mut legacy_cfg = cfg.clone();
        legacy_cfg.first_leg_passive_entry = false;
        let legacy = assess_first_leg_only_entry(
            &snap,
            &legacy_cfg,
            Leg::Yes,
            dec("0.48"),
            dec("20"),
            &risk_ok(),
        );
        assert!(!legacy.allowed, "legacy flag keeps the ask-completion gate");
    }

    #[test]
    fn passive_entry_rejects_an_opposite_bid_far_above_the_completion_cap() {
        // 2026-12-10: the opposite bid (0.70) is far above the most NO may cost after a 0.40
        // YES. Nothing short of a large move would complete the pair: no first leg.
        let cfg = paper_10k();
        let now = 1_000;
        let snap = snap(
            now,
            book("0.40", "200", "0.42", "200"),
            book("0.70", "200", "0.73", "200"),
        );
        let out =
            assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, dec("0.40"), dec("20"), None);
        assert!(!out.feasible, "{}", out.detail);
        assert_eq!(out.code, "completion_path_unrealistic");
        // Walking the first-leg price down cannot fix it inside the passive band.
        assert_eq!(
            passive_first_leg_limit(&snap, &cfg, Leg::Yes, dec("0.40"), 10, None),
            None
        );
    }

    #[test]
    fn passive_entry_accepts_an_opposite_bid_at_the_completion_cap() {
        let cfg = paper_10k();
        let now = 1_000;
        let cap = max_second_leg_price(&cfg, dec("0.40")).unwrap();
        let no_bid = floor_to_tick(cap, dec("0.01"));
        let snap = snap(
            now,
            book("0.40", "200", "0.42", "200"),
            book(
                &no_bid.to_string(),
                "200",
                &(no_bid + dec("0.03")).to_string(),
                "200",
            ),
        );
        let out =
            assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, dec("0.40"), dec("20"), None);
        assert!(out.feasible, "{}", out.detail);
        // One tick higher and the path is gone (default gap 0 ticks).
        let snap_up = super::tests::snap(
            now,
            book("0.40", "200", "0.42", "200"),
            book(
                &(no_bid + dec("0.01")).to_string(),
                "200",
                &(no_bid + dec("0.04")).to_string(),
                "200",
            ),
        );
        let up =
            assess_passive_first_leg_entry(&snap_up, &cfg, Leg::Yes, dec("0.40"), dec("20"), None);
        assert!(!up.feasible);
        assert_eq!(up.code, "completion_path_unrealistic");
    }

    #[test]
    fn passive_entry_rejects_a_first_leg_that_leaves_no_second_leg_room() {
        let cfg = paper_10k();
        let now = 1_000;
        // 0.98 leaves nothing under the 0.98 ceiling (at 0.97 the corrected cap is 0.01).
        let snap = snap(
            now,
            book("0.98", "200", "0.99", "200"),
            book("0.02", "200", "0.04", "200"),
        );
        let out =
            assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, dec("0.98"), dec("20"), None);
        assert!(!out.feasible);
        assert_eq!(out.code, "no_second_leg_cap");
        let limit = passive_first_leg_limit(&snap, &cfg, Leg::Yes, dec("0.98"), 10, None)
            .expect("shading the touch restores room for a later second leg");
        assert!(limit < dec("0.98"));
        assert!(
            assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, limit, zero(), None).feasible
        );
    }

    #[test]
    fn passive_entry_still_enforces_unpaired_exposure_caps() {
        let mut cfg = paper_10k();
        cfg.first_leg_passive_entry = true;
        let now = 1_000;
        let snap = snap(
            now,
            book("0.48", "200", "0.50", "200"),
            book("0.48", "200", "0.50", "200"),
        );
        let mut risk = risk_ok();
        risk.projected_unpaired_market_usd = cfg.max_unpaired_per_market_usd + dec("1");
        let out = assess_first_leg_only_entry(&snap, &cfg, Leg::Yes, dec("0.48"), dec("20"), &risk);
        assert!(!out.allowed);
        assert_eq!(out.code, HYBRID_FALLBACK_EXPOSURE_LIMIT);
    }
}
