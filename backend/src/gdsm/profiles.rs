//! The one strategy profile: **GDSM Adaptive Maker Inventory Trading** (2026-12-18).
//!
//! A profile is a function of the bankroll that returns a complete `GdsmConfig`. It is what
//! a strategy created without `config` gets (`paper_strategy_defaults`, at the reference
//! bankroll) and what `GET /api/v1/gdsm/profile?bankroll=…` returns. Nothing here is applied
//! to a stored strategy.
//!
//! The merge-first profiles (Conservative, Balanced Adaptive, Higher Activity, the
//! first-leg variants and the hybrid research arms) were removed with the strategy they
//! configured. Their saved results stay in `reports/validation/`.
//!
//! [`ResearchArm`] lists the ablations the profile is validated against: each switches one
//! component of the profile off, or moves one risk or size parameter. They exist for
//! offline validation; the profile API offers only the profile itself.

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{
    dec, paper_10k, GdsmConfig, SelectionMode, RECOMMENDED_SELECTION_SCAN_INTERVAL_SECS,
};
use super::exposure_limits::ExposureLimitPercentages;
use super::hybrid_exit::HybridExitConfig;
use super::maker_quote::MakerQuotingConfig;

/// Name of the profile in the profile API.
pub const PROFILE_NAME: &str = "adaptive_maker_inventory";
pub const PROFILE_TITLE: &str = "GDSM Adaptive Maker Inventory Trading";
/// Bankroll the creation default is written for.
pub const REFERENCE_BANKROLL_USD: u32 = 10_000;
/// Venue minimum order on the markets traded so far (CLOB `min_order_size`), in shares.
pub const VENUE_MIN_ORDER_SHARES: u32 = 5;
/// Bankrolls the profile table is published for.
pub const REFERENCE_BANKROLLS: [u32; 10] = [
    100, 250, 500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000,
];

/// Share of the bankroll that stays in cash (`reserve_ratio`).
const RESERVE_RATIO: &str = "0.30";
/// One order, percent of the bankroll up to $10,000.
const ORDER_PCT: &str = "0.5";
/// Smallest order notional, dollars: the venue minimum of 5 shares near a mid price.
const MIN_ORDER_USD: &str = "4";
/// Unpaired exposure limits, percent of the bankroll: one market, one event group, all.
const PER_MARKET_PCT: &str = "5";
const EVENT_PCT: &str = "7.5";
const TOTAL_PCT: &str = "21";
/// Most markets that may hold a market slot.
const MARKET_CEILING: u32 = 150;

/// The notional of one order in whole dollars: linear in the bankroll up to $10,000, then
/// growing with the bankroll to the power 0.6 (an order has to follow displayed liquidity,
/// which does not grow with the account), never below the smallest order.
pub fn order_usd(bankroll: Decimal) -> Decimal {
    let pct = dec(ORDER_PCT) / dec("100");
    let knee = Decimal::from(REFERENCE_BANKROLL_USD);
    let raw = if bankroll <= knee {
        bankroll * pct
    } else {
        let ratio = (bankroll / knee).to_f64().unwrap_or(1.0).powf(0.6);
        knee * pct * Decimal::try_from(ratio).unwrap_or(Decimal::ONE)
    };
    raw.round().max(dec(MIN_ORDER_USD) + Decimal::ONE)
}

/// The complete config of the profile at `bankroll`.
///
/// * **Capital**: 30 % of the bankroll stays in cash; one order is 0.5 % of the bankroll.
/// * **Exposure**: unpaired cost at most 5 % of the bankroll in one market, 7.5 % in one
///   event group and 21 % in total — the limits of the previous PAPER profile, unchanged.
/// * **Entry**: the entry engine with every component on (`MakerQuotingConfig::default`).
/// * **Exit**: profitable maker SELL or profitable MERGE, else HOLD
///   (`HybridExitConfig::default`); no loss exit, no stop, no exit on age.
/// * **MERGE economics**: a pair is merged, and a second leg bid, while the pair costs at
///   most 0.98 and leaves at least 0.01 after fees. It bounds the MERGE route only.
/// * **Market slots**: as many as the total unpaired limit funds at one order each;
///   half as many positions may wait outside the slots.
pub fn adaptive_maker_inventory_config(bankroll: Decimal) -> GdsmConfig {
    let hundred = dec("100");
    let mut cfg = paper_10k();
    cfg.selection_mode = SelectionMode::Automatic;
    cfg.selection_scan_interval_secs = RECOMMENDED_SELECTION_SCAN_INTERVAL_SECS;
    cfg.market_rotation = super::rotation::MarketRotationConfig::recommended();

    cfg.reserve_ratio = dec(RESERVE_RATIO);
    cfg.max_deployed_usd = (bankroll * (Decimal::ONE - cfg.reserve_ratio)).round_dp(2);
    let order = order_usd(bankroll);
    cfg.max_clip_usd = order;
    cfg.min_clip_usd = dec(MIN_ORDER_USD);
    cfg.max_pair_cost = dec("0.98");
    cfg.min_net_edge = dec("0.01");

    // Exposure limits stay percentages of the bankroll. A limit below one order would stop
    // every admission, so small bankrolls get the percent that fits one order.
    let floor_pct = (order / bankroll * hundred).round_dp(4);
    let per_market = dec(PER_MARKET_PCT).max(floor_pct);
    let event = dec(EVENT_PCT).max(per_market);
    let total = dec(TOTAL_PCT).max(event);
    cfg.exposure_limits_pct = Some(ExposureLimitPercentages {
        max_unpaired_per_market_pct: per_market.min(hundred),
        max_event_group_unpaired_pct: event.min(hundred),
        shared_event_exposure_pct: event.min(hundred),
        max_unpaired_total_pct: total.min(hundred),
    });
    // Writes the derived dollars; the percentages above are valid by construction.
    let _ = super::exposure_limits::materialize(&mut cfg, bankroll);

    // Market slots: what the total unpaired limit funds at one order per market, and what
    // `max_deployed_usd` funds when every position is completed into a pair.
    let by_unpaired = (cfg.max_unpaired_total_usd / order).floor();
    let by_capital = (cfg.max_deployed_usd / (order * dec("2"))).floor();
    let markets = by_unpaired
        .min(by_capital)
        .to_u32()
        .unwrap_or(1)
        .clamp(1, MARKET_CEILING);
    cfg.max_concurrent_markets = markets;
    cfg.max_open_orders = 3 * markets;
    let cap = super::event_runtime::DEFAULT_TECHNICAL_MAX_MARKETS as u32;
    cfg.technical_max_markets = Some((2 * markets).max(markets + 10).min(cap));
    cfg.max_daily_loss_usd = (bankroll * dec("0.05")).round_dp(2);

    cfg.hybrid_exit = HybridExitConfig::default();
    // Adaptive size: from $15 (never above one order) to $250, and never above five
    // orders or the market's own unpaired limit. The limits above still bind every order.
    let defaults = MakerQuotingConfig::default();
    let size_min = defaults.size_min_usd.min(order).max(cfg.min_clip_usd);
    let size_max = defaults
        .size_max_usd
        .min(order * dec("5"))
        .min(cfg.max_unpaired_per_market_usd.max(order))
        .max(size_min);
    cfg.maker_quoting = MakerQuotingConfig {
        waiting_max_markets: waiting_markets_for(&cfg),
        size_min_usd: size_min,
        size_max_usd: size_max,
        ..defaults
    };
    // Neg-risk outcomes are traded as binary markets (BUY → SELL, HOLD), never merged or
    // converted; every outcome of one event shares the event-group limit. The "Other"
    // placeholder of an augmented event is excluded at listing.
    cfg.neg_risk_trading = true;
    cfg
}

/// Positions that may wait outside the market slots: half as many as there are slots.
/// They stay inside every exposure limit, so the number bounds the watched markets, not
/// the risk.
pub fn waiting_markets_for(cfg: &GdsmConfig) -> u32 {
    (cfg.max_concurrent_markets / 2).max(1)
}

/// The values the profile table shows, derived from the config the engine would run.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProfileSummary {
    pub profile: &'static str,
    pub title: &'static str,
    pub bankroll_usd: Decimal,
    /// One order (`max_clip_usd`).
    pub order_usd: Decimal,
    pub min_order_usd: Decimal,
    pub min_order_shares: u32,
    pub max_deployed_usd: Decimal,
    pub cash_reserve_usd: Decimal,
    pub max_unpaired_total_usd: Decimal,
    pub max_unpaired_per_market_usd: Decimal,
    pub max_event_group_unpaired_usd: Decimal,
    pub market_slots: u32,
    pub waiting_positions: u32,
    pub monitored_markets: u32,
    pub max_open_orders: u32,
    pub max_daily_loss_usd: Decimal,
}

pub fn summarize(bankroll: Decimal) -> ProfileSummary {
    let cfg = adaptive_maker_inventory_config(bankroll);
    ProfileSummary {
        profile: PROFILE_NAME,
        title: PROFILE_TITLE,
        bankroll_usd: bankroll,
        order_usd: cfg.max_clip_usd,
        min_order_usd: cfg.min_clip_usd,
        min_order_shares: VENUE_MIN_ORDER_SHARES,
        max_deployed_usd: cfg.max_deployed_usd,
        cash_reserve_usd: bankroll - cfg.max_deployed_usd,
        max_unpaired_total_usd: cfg.max_unpaired_total_usd,
        max_unpaired_per_market_usd: cfg.max_unpaired_per_market_usd,
        max_event_group_unpaired_usd: cfg.max_event_group_unpaired_usd,
        market_slots: cfg.max_concurrent_markets,
        waiting_positions: cfg.maker_quoting.waiting_max_markets,
        monitored_markets: cfg
            .technical_max_markets
            .unwrap_or(cfg.max_concurrent_markets),
        max_open_orders: cfg.max_open_orders,
        max_daily_loss_usd: cfg.max_daily_loss_usd,
    }
}

/// The configurations the profile is validated on. `Full` is the profile; every other arm
/// changes exactly one thing in it. Offline validation only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResearchArm {
    /// The profile.
    Full,
    /// Hybrid Entry off: a first purchase needs a profitable pair at the opposite best
    /// bid (the entry rule of the merge-first strategy).
    NoHybridEntry,
    /// Adaptive Quoting off: the bid joins the best bid, the exit ask the best ask.
    NoAdaptiveQuoting,
    /// Fill Probability off: no bid is refused or moved for its expected value; the
    /// estimator only reports.
    NoFillProbability,
    /// Adverse Selection Protection off.
    NoAdverseSelection,
    /// Inventory Skew off.
    NoInventorySkew,
    /// Market Opportunity Scoring off: discovery ranks without the expected efficiency.
    NoOpportunityScoring,
    /// Hybrid Exit off: an unpaired leg is never sold — MERGE or HOLD.
    NoHybridExit,
    /// Waiting inventory off: every position keeps its market slot.
    NoWaiting,
    /// Completion of the first purchase off.
    NoEntryCompletion,
    /// Orders half the size.
    HalfOrder,
    /// Orders twice the size.
    DoubleOrder,
    /// Exposure limits two thirds of the profile's (14 % total).
    TightExposure,
    /// Exposure limits one and a half times the profile's (31.5 % total).
    WideExposure,
    /// Minimum SELL profit 1 cent / 1 % instead of 2 cents / 2 %.
    LowProfitFloor,
    /// Minimum SELL profit 4 cents / 4 %.
    HighProfitFloor,
    /// Research only, never a profile: a maker SELL below cost is allowed inside two
    /// days of the market's end or at 90 % of the unpaired limit, giving up at most 15 %
    /// of a position's cost and 2 % of the bankroll in total.
    LossSell,
    /// Research only: `LossSell` plus a second leg whose pair costs more than `$1`.
    LossSellMerge,
    /// The reproducible baseline: the closest this engine comes to the removed
    /// merge-first strategy. A first purchase needs a profitable pair at the opposite
    /// best bid, nothing is sold, and the bid joins the best bid with no valuation, skew,
    /// adverse-selection guard, opportunity scoring, waiting inventory or entry
    /// completion. Order size and limits are the profile's, so only the rules differ.
    MergeFirstBaseline,
}

impl ResearchArm {
    /// The component ablations the task names.
    pub const COMPONENTS: [ResearchArm; 9] = [
        Self::Full,
        Self::NoHybridEntry,
        Self::NoAdaptiveQuoting,
        Self::NoFillProbability,
        Self::NoAdverseSelection,
        Self::NoInventorySkew,
        Self::NoOpportunityScoring,
        Self::NoHybridExit,
        Self::MergeFirstBaseline,
    ];
    /// Secondary components, risk parameters and order sizes.
    pub const PARAMETERS: [ResearchArm; 8] = [
        Self::NoWaiting,
        Self::NoEntryCompletion,
        Self::HalfOrder,
        Self::DoubleOrder,
        Self::TightExposure,
        Self::WideExposure,
        Self::LowProfitFloor,
        Self::HighProfitFloor,
    ];

    /// Loss exits, measured separately. No profile carries them and a stored strategy
    /// with one is refused outside research (`hybrid_exit::check_research_gate`).
    pub const LOSS_EXITS: [ResearchArm; 2] = [Self::LossSell, Self::LossSellMerge];

    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::NoHybridEntry => "no_hybrid_entry",
            Self::NoAdaptiveQuoting => "no_adaptive_quoting",
            Self::NoFillProbability => "no_fill_probability",
            Self::NoAdverseSelection => "no_adverse_selection",
            Self::NoInventorySkew => "no_inventory_skew",
            Self::NoOpportunityScoring => "no_opportunity_scoring",
            Self::NoHybridExit => "no_hybrid_exit",
            Self::NoWaiting => "no_waiting",
            Self::NoEntryCompletion => "no_entry_completion",
            Self::HalfOrder => "half_order",
            Self::DoubleOrder => "double_order",
            Self::TightExposure => "tight_exposure",
            Self::WideExposure => "wide_exposure",
            Self::LowProfitFloor => "low_profit_floor",
            Self::HighProfitFloor => "high_profit_floor",
            Self::LossSell => "loss_sell",
            Self::LossSellMerge => "loss_sell_merge",
            Self::MergeFirstBaseline => "merge_first_baseline",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::COMPONENTS
            .into_iter()
            .chain(Self::PARAMETERS)
            .find(|arm| arm.label() == name)
    }
}

fn scale_exposure(cfg: &mut GdsmConfig, bankroll: Decimal, factor: Decimal) {
    if let Some(pct) = cfg.exposure_limits_pct.as_mut() {
        let hundred = dec("100");
        pct.max_unpaired_per_market_pct = (pct.max_unpaired_per_market_pct * factor).min(hundred);
        pct.max_event_group_unpaired_pct = (pct.max_event_group_unpaired_pct * factor).min(hundred);
        pct.shared_event_exposure_pct = (pct.shared_event_exposure_pct * factor).min(hundred);
        pct.max_unpaired_total_pct = (pct.max_unpaired_total_pct * factor).min(hundred);
    }
    let _ = super::exposure_limits::materialize(cfg, bankroll);
}

/// The config of a research arm at `bankroll`.
pub fn research_config(arm: ResearchArm, bankroll: Decimal) -> GdsmConfig {
    let mut cfg = adaptive_maker_inventory_config(bankroll);
    match arm {
        ResearchArm::Full => {}
        ResearchArm::NoHybridEntry => cfg.maker_quoting.require_merge_path = true,
        ResearchArm::NoAdaptiveQuoting => cfg.maker_quoting.adaptive_price = false,
        ResearchArm::NoFillProbability => {
            cfg.maker_quoting.adaptive_price = false;
            cfg.maker_quoting.refuse_negative_ev = false;
        }
        ResearchArm::NoAdverseSelection => cfg.maker_quoting.adverse_selection = false,
        ResearchArm::NoInventorySkew => cfg.maker_quoting.inventory_skew = false,
        ResearchArm::NoOpportunityScoring => cfg.maker_quoting.opportunity_scoring = false,
        ResearchArm::NoHybridExit => cfg.hybrid_exit.allow_sell = false,
        ResearchArm::MergeFirstBaseline => {
            cfg.hybrid_exit.allow_sell = false;
            cfg.maker_quoting = MakerQuotingConfig {
                require_merge_path: true,
                ..MakerQuotingConfig::mechanics()
            };
        }
        ResearchArm::NoWaiting => cfg.maker_quoting.waiting_max_markets = 0,
        ResearchArm::NoEntryCompletion => cfg.maker_quoting.complete_initial_entry = false,
        ResearchArm::HalfOrder => {
            cfg.max_clip_usd = (cfg.max_clip_usd / dec("2")).max(cfg.min_clip_usd + Decimal::ONE)
        }
        ResearchArm::DoubleOrder => cfg.max_clip_usd *= dec("2"),
        ResearchArm::TightExposure => scale_exposure(&mut cfg, bankroll, dec("0.6667")),
        ResearchArm::WideExposure => scale_exposure(&mut cfg, bankroll, dec("1.5")),
        ResearchArm::LowProfitFloor => {
            cfg.hybrid_exit.min_profit_per_share = dec("0.01");
            cfg.hybrid_exit.min_profit_roi = dec("0.01");
        }
        ResearchArm::HighProfitFloor => {
            cfg.hybrid_exit.min_profit_per_share = dec("0.04");
            cfg.hybrid_exit.min_profit_roi = dec("0.04");
        }
        ResearchArm::LossSell | ResearchArm::LossSellMerge => {
            cfg.hybrid_exit.loss_exit = Some(super::hybrid_exit::LossExitConfig {
                allow_sell: true,
                allow_merge: arm == ResearchArm::LossSellMerge,
                max_loss_pct: dec("0.15"),
                loss_budget_usd: (bankroll * dec("0.02")).round_dp(2),
                near_resolution_secs: Some(2 * 86_400),
                exposure_pressure_pct: Some(dec("90")),
            });
        }
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::{paper_strategy_defaults, validate_settings};

    fn bankrolls() -> Vec<Decimal> {
        REFERENCE_BANKROLLS
            .iter()
            .map(|b| Decimal::from(*b))
            .collect()
    }

    #[test]
    fn the_profile_is_a_valid_config_at_every_reference_bankroll() {
        for bankroll in bankrolls() {
            let cfg = adaptive_maker_inventory_config(bankroll);
            validate_settings(&cfg).unwrap_or_else(|e| panic!("at {bankroll}: {e}"));
            crate::gdsm::exposure_limits::validate_for_start(&cfg, bankroll)
                .unwrap_or_else(|e| panic!("at {bankroll}: {e}"));
            crate::gdsm::hybrid_exit::check_research_gate(&cfg)
                .unwrap_or_else(|e| panic!("at {bankroll}: {e}"));
        }
    }

    /// The PAPER launch of 2026-12-19: the table the owner agreed, value by value.
    /// `GDSM_PRINT_PROFILE=1` prints the whole effective config.
    #[test]
    fn the_profile_at_10k_is_the_agreed_launch_table() {
        let c = adaptive_maker_inventory_config(dec("10000"));
        if std::env::var_os("GDSM_PRINT_PROFILE").is_some() {
            println!("{}", serde_json::to_string_pretty(&c).unwrap());
        }
        assert_eq!(c.max_clip_usd, dec("50"), "base order");
        assert_eq!(c.min_clip_usd, dec("4"));
        assert_eq!(c.max_concurrent_markets, 42, "active trading slots");
        assert_eq!(c.max_unpaired_per_market_usd, dec("500"));
        assert_eq!(c.max_event_group_unpaired_usd, dec("750"));
        assert_eq!(c.max_unpaired_total_usd, dec("2100"));
        assert_eq!(c.reserve_ratio, dec("0.30"));
        assert_eq!(c.max_deployed_usd, dec("7000"));
        let mq = &c.maker_quoting;
        assert!(mq.adaptive_price, "adaptive quoting");
        assert!(
            mq.refuse_negative_ev,
            "fill probability and EV decide the entry"
        );
        assert!(mq.adverse_selection, "adverse selection protection");
        assert!(mq.inventory_skew, "inventory skew");
        assert!(mq.opportunity_scoring, "market opportunity scoring");
        assert!(!mq.require_merge_path, "no merge-first entry rule");
        let h = &c.hybrid_exit;
        assert!(h.allow_sell, "profitable SELL");
        assert!(
            h.loss_exit.is_none(),
            "no loss exit, no stop-loss, no forced exit"
        );
        assert!(h.min_profit_per_share > dec("0") && h.min_profit_roi > dec("0"));
    }

    #[test]
    fn every_research_arm_is_a_valid_config() {
        let bankroll = dec("10000");
        for arm in ResearchArm::COMPONENTS
            .into_iter()
            .chain(ResearchArm::PARAMETERS)
        {
            let cfg = research_config(arm, bankroll);
            validate_settings(&cfg).unwrap_or_else(|e| panic!("{arm:?}: {e}"));
            assert_eq!(ResearchArm::parse(arm.label()), Some(arm));
            assert_eq!(
                cfg == adaptive_maker_inventory_config(bankroll),
                arm == ResearchArm::Full,
                "{arm:?} changes the profile exactly when it is not the profile"
            );
        }
    }

    /// The numbers the owner is shown for the $10,000 PAPER profile.
    #[test]
    fn the_reference_profile_at_ten_thousand_dollars() {
        let s = summarize(dec("10000"));
        assert_eq!(s.order_usd, dec("50"));
        assert_eq!(s.min_order_usd, dec("4"));
        assert_eq!(s.max_deployed_usd, dec("7000"));
        assert_eq!(s.cash_reserve_usd, dec("3000"));
        assert_eq!(s.max_unpaired_per_market_usd, dec("500"));
        assert_eq!(s.max_event_group_unpaired_usd, dec("750"));
        assert_eq!(s.max_unpaired_total_usd, dec("2100"));
        assert_eq!(s.market_slots, 42);
        assert_eq!(s.waiting_positions, 21);
        assert_eq!(s.max_daily_loss_usd, dec("500"));
    }

    /// No loss exit, no merge-first entry rule and every component on.
    #[test]
    fn the_profile_has_every_component_on_and_no_loss_mechanism() {
        let cfg = adaptive_maker_inventory_config(dec("10000"));
        let mq = &cfg.maker_quoting;
        assert!(mq.adaptive_price && mq.inventory_skew && mq.adverse_selection);
        assert!(mq.opportunity_scoring && mq.complete_initial_entry && mq.refuse_negative_ev);
        assert!(!mq.require_merge_path);
        assert!(cfg.hybrid_exit.allow_sell);
        assert!(cfg.hybrid_exit.loss_exit.is_none());
        assert_eq!(cfg.order_expiry_secs, 0, "orders are not cancelled on age");
    }

    #[test]
    fn the_creation_default_is_the_profile_at_the_reference_bankroll() {
        assert_eq!(
            paper_strategy_defaults(),
            adaptive_maker_inventory_config(Decimal::from(REFERENCE_BANKROLL_USD))
        );
    }

    #[test]
    fn exposure_limits_scale_with_the_bankroll_and_slots_stay_inside_them() {
        for bankroll in bankrolls() {
            let cfg = adaptive_maker_inventory_config(bankroll);
            assert!(cfg.max_unpaired_per_market_usd <= cfg.max_event_group_unpaired_usd);
            assert!(cfg.max_event_group_unpaired_usd <= cfg.max_unpaired_total_usd);
            assert!(
                cfg.max_unpaired_total_usd <= cfg.max_deployed_usd,
                "{bankroll}"
            );
            assert!(cfg.max_clip_usd >= cfg.min_clip_usd, "{bankroll}");
            assert!(
                Decimal::from(cfg.max_concurrent_markets) * cfg.max_clip_usd
                    <= cfg.max_unpaired_total_usd + cfg.max_clip_usd,
                "{bankroll}: the slots are funded by the total unpaired limit"
            );
            assert!(cfg.max_concurrent_markets >= 1);
        }
    }

    #[test]
    fn an_order_grows_slower_than_the_bankroll_above_ten_thousand_dollars() {
        assert_eq!(order_usd(dec("10000")), dec("50"));
        assert_eq!(order_usd(dec("1000")), dec("5"));
        assert_eq!(
            order_usd(dec("100")),
            dec("5"),
            "never below the smallest order"
        );
        let big = order_usd(dec("100000"));
        assert!(big > dec("150") && big < dec("250"), "{big}");
    }
}
