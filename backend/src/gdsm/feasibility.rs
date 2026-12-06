//! Second-leg completion feasibility before opening new inventory (first-leg gate).

use serde::Serialize;

use super::engine::{
    buy_on_tick, max_second_leg_price, pair_ok, post_only_bid, Book, GdsmConfig, Leg, MarketSnap,
    Regime,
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

fn liquidity_code(code: &str) -> bool {
    matches!(
        code,
        "insufficient_executable_liquidity" | "insufficient_opposite_depth"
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
/// A passive first leg only needs the pair to be *reachable at passive prices*: we must be able to
/// rest a second-leg bid (at or below the opposite best bid, which is where a passive bid can
/// actually sit) whose price still satisfies `max_second_leg_price(first_limit)`. Everything else
/// — depth, pair economics, exposure, residual horizon — is unchanged and still enforced, and the
/// second-leg order itself is still gated by [`assess_second_leg_completion`] at placement time.
pub fn assess_passive_first_leg_entry(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    first: Leg,
    first_limit: Decimal,
    clip_shares: Decimal,
) -> SecondLegFeasibility {
    if first_limit <= zero() {
        return SecondLegFeasibility::reject("missing_first_limit", "first leg limit unset");
    }
    let Some(max_cap) = crate::gdsm::max_second_leg_price(cfg, first_limit) else {
        return SecondLegFeasibility::reject(
            "no_second_leg_cap",
            "max_second_leg_price is zero at this first-leg limit",
        );
    };
    let second = first.other();
    let book = match second {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    // A passive opposite bid can only rest at or below the current best bid.
    let Some(bid) = book.best_bid().map(|l| l.price) else {
        return SecondLegFeasibility::reject(
            "missing_opposite_bid",
            "opposite leg has no bid to rest against",
        );
    };
    if bid > max_cap + book.tick_size {
        return SecondLegFeasibility::reject(
            "opposite_bid_above_cap",
            format!("opposite bid={bid} above max_second_leg={max_cap}"),
        );
    }
    // A passive second leg rests at the opposite best bid (a real level with real depth),
    // not at a synthetic price below it — the cap check above already bounds how far above
    // `max_second_leg_price` that level may sit (one tick).
    let passive_second = bid;
    let pair_prices = match first {
        Leg::Yes => (first_limit, passive_second),
        Leg::No => (passive_second, first_limit),
    };
    if !crate::gdsm::pair_ok(cfg, pair_prices.0, pair_prices.1) {
        return SecondLegFeasibility::reject(
            "pair_not_ok_at_passive_bid",
            format!(
                "yes={} no={} breaks pair_ok at the passive second-leg price",
                pair_prices.0, pair_prices.1
            ),
        );
    }
    if opposite_bid_depth_usd(book, passive_second) < cfg.min_depth_usd {
        return SecondLegFeasibility::reject(
            "insufficient_opposite_depth",
            format!(
                "opposite depth at {passive_second} below min_depth_usd={}",
                cfg.min_depth_usd
            ),
        );
    }
    let _ = clip_shares;
    SecondLegFeasibility {
        feasible: true,
        code: "passive_first_leg_ok".into(),
        detail: format!(
            "first={first_limit} passive second={passive_second} cap={max_cap} pair_ok=true"
        ),
    }
}

/// Deepest first-leg limit that still lets a passive second leg work, bounded to
/// `max_ticks` below the touch so the strategy never quotes absurdly far from the market.
///
/// Returns `None` when even the deepest allowed limit cannot satisfy the pair constraint.
pub fn passive_first_leg_limit(
    snap: &MarketSnap,
    cfg: &GdsmConfig,
    first: Leg,
    touch_limit: Decimal,
    max_ticks: u32,
) -> Option<Decimal> {
    let second = first.other();
    let own = match first {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let opposite = match second {
        Leg::Yes => &snap.yes,
        Leg::No => &snap.no,
    };
    let reference = opposite.best_bid().map(|l| l.price)?;
    let tick = own.tick_size;
    let mut limit = touch_limit;
    for _ in 0..=max_ticks {
        let assessment = assess_passive_first_leg_entry(snap, cfg, first, limit, zero());
        if assessment.feasible {
            return Some(limit);
        }
        if assessment.code != "opposite_bid_above_cap"
            && assessment.code != "pair_not_ok_at_passive_bid"
        {
            return None;
        }
        limit -= tick;
        if limit <= tick {
            return None;
        }
    }
    let _ = reference;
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
        assess_passive_first_leg_entry(snap, cfg, first, first_limit, clip_shares)
    } else {
        assess_second_leg_completion(snap, cfg, first, first_limit, clip_shares)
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
            .is_some_and(|secs| secs <= cfg.second_leg_timeout_secs)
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
            "residual horizon second_leg_timeout_secs={} vs seconds_to_close={:?} blocks_first_leg={}",
            cfg.second_leg_timeout_secs, risk.seconds_to_close, risk.market_blocks_first_leg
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
        assert!(!out.allowed, "skewed market must not open a first leg");
        assert_eq!(out.code, HYBRID_FALLBACK_SECOND_LEG_ECONOMICS_FAILED);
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
        }
    }

    #[test]
    fn passive_entry_allows_first_leg_when_opposite_ask_is_above_cap() {
        // Real archive shape: ask_yes 0.51 + ask_no 0.51 = 1.02, 1-cent spread.
        let cfg = paper_10k();
        let now = 1_000;
        let snap = snap(
            now,
            book("0.48", "200", "0.50", "200"),
            book("0.48", "200", "0.50", "200"),
        );
        // Legacy gate refuses: the opposite *ask* (0.50) cannot satisfy max_second_leg_price
        // (0.97 - 0.49 = 0.48). A passive second leg at the opposite *bid* (0.48) can.
        let strict = assess_second_leg_completion(&snap, &cfg, Leg::Yes, dec("0.49"), dec("20"));
        assert!(!strict.feasible, "legacy entry must still refuse this book");
        assert_eq!(strict.code, "opposite_ask_above_cap");
        // Passive gate admits the same first leg: the opposite *bid* can be bought passively.
        let passive = assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, dec("0.49"), dec("20"));
        assert!(
            passive.feasible,
            "passive entry must admit: {}",
            passive.detail
        );
        assert_eq!(passive.code, "passive_first_leg_ok");
        // And the flag routes the shared entry assessment to the passive path.
        let mut passive_cfg = cfg.clone();
        passive_cfg.first_leg_passive_entry = true;
        let routed = assess_first_leg_only_entry(
            &snap,
            &passive_cfg,
            Leg::Yes,
            dec("0.49"),
            dec("20"),
            &risk_ok(),
        );
        assert!(
            routed.allowed,
            "flag must route to passive entry: {}",
            routed.detail
        );
        let legacy =
            assess_first_leg_only_entry(&snap, &cfg, Leg::Yes, dec("0.49"), dec("20"), &risk_ok());
        assert!(!legacy.allowed, "default config keeps legacy behaviour");
    }

    #[test]
    fn passive_entry_rejects_a_first_leg_that_breaks_the_pair_cap() {
        let cfg = paper_10k();
        let now = 1_000;
        let snap = snap(
            now,
            book("0.48", "200", "0.51", "200"),
            book("0.50", "200", "0.51", "200"),
        );
        // first 0.49 -> max_second_leg_price = 0.48, but the opposite bid is 0.50.
        let out = assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, dec("0.49"), dec("20"));
        assert!(!out.feasible);
        assert_eq!(out.code, "opposite_bid_above_cap");
        // A deeper first leg restores feasibility.
        let deeper = assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, dec("0.45"), dec("20"));
        assert!(deeper.feasible, "{}", deeper.detail);
    }

    #[test]
    fn passive_first_leg_limit_walks_down_until_the_pair_works() {
        let cfg = paper_10k();
        let now = 1_000;
        let snap = snap(
            now,
            book("0.51", "200", "0.53", "200"),
            book("0.48", "200", "0.50", "200"),
        );
        // At the touch 0.51 the pair needs the opposite leg <= 0.46, but its bid is 0.48.
        assert!(
            !assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, dec("0.51"), zero()).feasible
        );
        let limit = passive_first_leg_limit(&snap, &cfg, Leg::Yes, dec("0.51"), 10)
            .expect("a reachable passive limit exists within 10 ticks");
        assert!(
            limit < dec("0.51"),
            "must quote deeper than the touch: {limit}"
        );
        assert!(assess_passive_first_leg_entry(&snap, &cfg, Leg::Yes, limit, zero()).feasible);
        // Never below one tick.
        assert!(limit >= dec("0.01"));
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
        let out = assess_first_leg_only_entry(&snap, &cfg, Leg::Yes, dec("0.49"), dec("20"), &risk);
        assert!(!out.allowed);
        assert_eq!(out.code, HYBRID_FALLBACK_EXPOSURE_LIMIT);
    }
}
