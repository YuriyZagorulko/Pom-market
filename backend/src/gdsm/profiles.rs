//! Bankroll-scaled configuration profiles (2026-12-16): Conservative, Balanced Adaptive and
//! Higher Activity.
//!
//! A profile is a function of the bankroll that returns a complete `GdsmConfig`. Nothing here
//! is applied to a stored strategy: a profile is only used when a caller asks for it
//! (`GET /api/v1/gdsm/profile?profile=…&bankroll=…`) and passes the result as `config` on
//! create. Strategies created without `config` keep `paper_strategy_defaults`.
//!
//! The numbers are starting values for a paper experiment, not calibrated optima. Sources:
//! the te0n2 wallet study (`reports/te0n2-analysis/recommended_configs.md`, sibling folder
//! `te0n2-research/`) and the local audit of 2026-12-16
//! (`reports/validation/GDSM-LOCAL-STRATEGY-PRELIMINARY-AUDIT.md`). No earlier "Balanced
//! Adaptive" specification exists in the repository; this module is its first definition.

use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::engine::{dec, paper_strategy_defaults, GdsmConfig};
use super::exposure_limits::ExposureLimitPercentages;
use super::pair_entry::{FirstLegQuote, FirstLegSelection, PairSizing, PriceBand};

/// Venue minimum order on the markets traded so far (CLOB `min_order_size`), in shares.
pub const VENUE_MIN_ORDER_SHARES: u32 = 5;
/// Smallest pair budget that still buys the venue minimum at the pair ceiling.
pub const MIN_PAIR_BUDGET_USD: u32 = 5;
/// Bankrolls the profile tables are published for.
pub const REFERENCE_BANKROLLS: [u32; 10] = [
    100, 250, 500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    Conservative,
    BalancedAdaptive,
    HigherActivity,
}

impl Profile {
    pub const ALL: [Profile; 3] = [
        Profile::Conservative,
        Profile::BalancedAdaptive,
        Profile::HigherActivity,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "conservative" => Some(Self::Conservative),
            "balanced_adaptive" | "balanced" => Some(Self::BalancedAdaptive),
            "higher_activity" => Some(Self::HigherActivity),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Conservative => "conservative",
            Self::BalancedAdaptive => "balanced_adaptive",
            Self::HigherActivity => "higher_activity",
        }
    }
}

/// How the first leg is chosen; independent of the bankroll profile so the same profile can
/// run as a control arm and as a test arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstLegVariant {
    /// The cheaper leg, as before 2026-12-16.
    Control,
    /// Both legs scored on pair economics, no preferred price range.
    Balanced,
    /// Both legs scored, soft preference for a first-leg price of 0.35–0.65.
    MidRange,
}

impl FirstLegVariant {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "control" => Some(Self::Control),
            "balanced" => Some(Self::Balanced),
            "mid_range" => Some(Self::MidRange),
            _ => None,
        }
    }
}

struct Shape {
    reserve_ratio: &'static str,
    /// Pair budget as a percent of bankroll up to $10,000.
    pair_budget_pct: &'static str,
    /// Displayed-liquidity share one first-leg order may take.
    liquidity_fraction: &'static str,
    completion_reserve_pct: u32,
    per_market_pct: &'static str,
    event_pct: &'static str,
    total_pct: &'static str,
    max_pair_cost: &'static str,
    /// Ceiling on markets that may carry new first-leg risk at once.
    market_ceiling: u32,
}

fn shape(profile: Profile) -> Shape {
    match profile {
        Profile::Conservative => Shape {
            reserve_ratio: "0.45",
            pair_budget_pct: "0.5",
            liquidity_fraction: "0.10",
            completion_reserve_pct: 100,
            per_market_pct: "3",
            event_pct: "5",
            total_pct: "12",
            max_pair_cost: "0.97",
            market_ceiling: 100,
        },
        Profile::BalancedAdaptive => Shape {
            reserve_ratio: "0.30",
            pair_budget_pct: "0.8",
            liquidity_fraction: "0.20",
            completion_reserve_pct: 50,
            per_market_pct: "5",
            event_pct: "7.5",
            total_pct: "21",
            max_pair_cost: "0.98",
            market_ceiling: 150,
        },
        Profile::HigherActivity => Shape {
            reserve_ratio: "0.20",
            pair_budget_pct: "1.0",
            liquidity_fraction: "0.30",
            completion_reserve_pct: 25,
            per_market_pct: "6",
            event_pct: "10",
            total_pct: "30",
            max_pair_cost: "0.98",
            market_ceiling: 200,
        },
    }
}

/// Pair budget in whole dollars: linear in the bankroll up to $10,000, then growing with the
/// bankroll to the power 0.6 (order size has to follow displayed liquidity, which does not
/// grow with the account), never below the venue minimum.
pub fn pair_budget_usd(profile: Profile, bankroll: Decimal) -> Decimal {
    let pct = dec(shape(profile).pair_budget_pct) / dec("100");
    let knee = dec("10000");
    let raw = if bankroll <= knee {
        bankroll * pct
    } else {
        let ratio = (bankroll / knee).to_f64().unwrap_or(1.0).powf(0.6);
        knee * pct * Decimal::from_f64(ratio).unwrap_or(Decimal::ONE)
    };
    raw.round().max(Decimal::from(MIN_PAIR_BUDGET_USD))
}

/// The values a profile table shows, derived from the same config the engine would run.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProfileSummary {
    pub profile: Profile,
    pub bankroll_usd: Decimal,
    pub pair_budget_usd: Decimal,
    /// Smallest order: venue minimum shares; its dollar size depends on the price.
    pub min_order_shares: u32,
    /// Largest first-leg order (`max_clip_usd`).
    pub max_order_usd: Decimal,
    pub max_deployed_usd: Decimal,
    pub cash_reserve_usd: Decimal,
    pub completion_reserve_pct: Decimal,
    /// Cash held back when every market with new risk is open at the pair budget and the
    /// first leg is at 0.50: `markets × pair budget / 2 × reserve pct`.
    pub completion_reserve_usd: Decimal,
    pub max_unpaired_total_usd: Decimal,
    pub max_unpaired_per_market_usd: Decimal,
    pub max_event_group_unpaired_usd: Decimal,
    pub monitored_markets: u32,
    pub markets_with_new_risk: u32,
    pub max_open_orders: u32,
    /// `markets with new risk × pair budget`: the most this profile can hold in full pairs.
    pub pair_capital_ceiling_usd: Decimal,
}

/// The complete config of `profile` at `bankroll`, with the `Balanced` first-leg variant.
pub fn profile_config(profile: Profile, bankroll: Decimal) -> GdsmConfig {
    let s = shape(profile);
    let hundred = dec("100");
    let mut cfg = paper_strategy_defaults();
    cfg.reserve_ratio = dec(s.reserve_ratio);
    cfg.max_deployed_usd = (bankroll * (Decimal::ONE - cfg.reserve_ratio)).round_dp(2);
    cfg.max_pair_cost = dec(s.max_pair_cost);

    let budget = pair_budget_usd(profile, bankroll);
    cfg.pair_sizing = Some(PairSizing {
        budget_pct: (budget / bankroll * hundred).min(hundred).round_dp(4),
        min_budget_usd: Decimal::from(MIN_PAIR_BUDGET_USD),
        max_budget_usd: budget,
        liquidity_fraction: dec(s.liquidity_fraction),
    });
    // One first-leg order never costs more than the pair budget; the smallest pair worth
    // opening is the venue minimum at a mid price.
    cfg.max_clip_usd = budget;
    cfg.min_clip_usd = dec("4");
    cfg.second_leg_full_remainder = true;
    cfg.completion_reserve_pct = Decimal::from(s.completion_reserve_pct);
    cfg.first_leg_selection = FirstLegSelection::Economics;
    cfg.first_leg_quote = FirstLegQuote::BestBid;
    cfg.first_leg_preferred = None;

    // Exposure caps stay percentages of the bankroll. A cap below one first-leg order would
    // stop every admission, so small bankrolls get the percent that fits one pair budget.
    let floor_pct = (budget / bankroll * hundred).round_dp(4);
    let per_market = dec(s.per_market_pct).max(floor_pct);
    let event = dec(s.event_pct).max(per_market);
    let total = dec(s.total_pct).max(event);
    cfg.exposure_limits_pct = Some(ExposureLimitPercentages {
        max_unpaired_per_market_pct: per_market.min(hundred),
        max_event_group_unpaired_pct: event.min(hundred),
        shared_event_exposure_pct: event.min(hundred),
        max_unpaired_total_pct: total.min(hundred),
    });
    // Writes the derived dollars; the percentages above are valid by construction.
    let _ = super::exposure_limits::materialize(&mut cfg, bankroll);

    // Markets that may carry new first-leg risk: what the unpaired cap funds at a mid-price
    // first leg (half the pair budget) and what `max_deployed_usd` funds as full pairs.
    let by_unpaired = (cfg.max_unpaired_total_usd / (budget / dec("2"))).floor();
    let by_capital = (cfg.max_deployed_usd / budget).floor();
    let markets = by_unpaired
        .min(by_capital)
        .to_u32()
        .unwrap_or(1)
        .clamp(1, s.market_ceiling);
    cfg.max_concurrent_markets = markets;
    cfg.max_open_orders = 2 * markets;
    let cap = super::event_runtime::DEFAULT_TECHNICAL_MAX_MARKETS as u32;
    cfg.technical_max_markets = Some((2 * markets).max(markets + 10).min(cap));
    cfg.max_daily_loss_usd = (bankroll * dec("0.05")).round_dp(2);
    cfg
}

/// Switch the first-leg variant of a profile config (the bankroll numbers do not change).
pub fn with_first_leg_variant(mut cfg: GdsmConfig, variant: FirstLegVariant) -> GdsmConfig {
    match variant {
        FirstLegVariant::Control => {
            cfg.first_leg_selection = FirstLegSelection::Cheapest;
            cfg.first_leg_quote = FirstLegQuote::Legacy;
            cfg.first_leg_preferred = None;
        }
        FirstLegVariant::Balanced => {
            cfg.first_leg_selection = FirstLegSelection::Economics;
            cfg.first_leg_preferred = None;
        }
        FirstLegVariant::MidRange => {
            cfg.first_leg_selection = FirstLegSelection::Economics;
            cfg.first_leg_preferred = Some(PriceBand {
                min: dec("0.35"),
                max: dec("0.65"),
                penalty_per_10c: dec("0.005"),
            });
        }
    }
    cfg
}

pub fn summarize(profile: Profile, bankroll: Decimal) -> ProfileSummary {
    let cfg = profile_config(profile, bankroll);
    let budget = pair_budget_usd(profile, bankroll);
    let markets = cfg.max_concurrent_markets;
    ProfileSummary {
        profile,
        bankroll_usd: bankroll,
        pair_budget_usd: budget,
        min_order_shares: VENUE_MIN_ORDER_SHARES,
        max_order_usd: cfg.max_clip_usd,
        max_deployed_usd: cfg.max_deployed_usd,
        cash_reserve_usd: bankroll - cfg.max_deployed_usd,
        completion_reserve_pct: cfg.completion_reserve_pct,
        completion_reserve_usd: (Decimal::from(markets) * budget / dec("2")
            * cfg.completion_reserve_pct
            / dec("100"))
        .round_dp(2),
        max_unpaired_total_usd: cfg.max_unpaired_total_usd,
        max_unpaired_per_market_usd: cfg.max_unpaired_per_market_usd,
        max_event_group_unpaired_usd: cfg.max_event_group_unpaired_usd,
        monitored_markets: cfg.technical_max_markets.unwrap_or(markets),
        markets_with_new_risk: markets,
        max_open_orders: cfg.max_open_orders,
        pair_capital_ceiling_usd: Decimal::from(markets) * budget,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::engine::validate_settings;

    fn bankrolls() -> Vec<Decimal> {
        REFERENCE_BANKROLLS
            .iter()
            .map(|b| Decimal::from(*b))
            .collect()
    }

    #[test]
    fn every_profile_is_a_valid_config_at_every_reference_bankroll() {
        for profile in Profile::ALL {
            for bankroll in bankrolls() {
                let cfg = profile_config(profile, bankroll);
                validate_settings(&cfg)
                    .unwrap_or_else(|e| panic!("{profile:?} at {bankroll}: {e}"));
                crate::gdsm::exposure_limits::validate_for_start(&cfg, bankroll)
                    .unwrap_or_else(|e| panic!("{profile:?} at {bankroll}: {e}"));
                for variant in [
                    FirstLegVariant::Control,
                    FirstLegVariant::Balanced,
                    FirstLegVariant::MidRange,
                ] {
                    validate_settings(&with_first_leg_variant(cfg.clone(), variant))
                        .unwrap_or_else(|e| panic!("{profile:?} {variant:?} at {bankroll}: {e}"));
                }
            }
        }
    }

    /// A small bankroll must still be able to open one pair: the venue minimum fits the pair
    /// budget, and one first-leg order fits every unpaired cap the universe admission and the
    /// engine check (`selection/universe.rs`, `hold_first::check_unpaired_limits`).
    #[test]
    fn one_pair_fits_every_limit_at_every_bankroll() {
        for profile in Profile::ALL {
            for bankroll in bankrolls() {
                let cfg = profile_config(profile, bankroll);
                let budget = pair_budget_usd(profile, bankroll);
                let pair_cost = crate::gdsm::pair_entry::max_pair_cost_per_share(&cfg).unwrap();
                let shares = (budget / pair_cost).floor();
                let tag = format!("{profile:?} at {bankroll}");
                assert!(
                    shares >= Decimal::from(VENUE_MIN_ORDER_SHARES),
                    "{tag}: {shares}"
                );
                assert!(
                    shares * pair_cost >= cfg.min_clip_usd,
                    "{tag}: pair notional"
                );
                assert!(
                    cfg.max_clip_usd <= cfg.max_unpaired_per_market_usd,
                    "{tag}: market"
                );
                assert!(
                    cfg.max_clip_usd <= cfg.max_event_group_unpaired_usd,
                    "{tag}: event"
                );
                assert!(
                    cfg.max_clip_usd <= cfg.max_unpaired_total_usd,
                    "{tag}: total"
                );
                assert!(
                    cfg.min_clip_usd <= cfg.max_deployed_usd,
                    "{tag}: deploy room"
                );
                assert!(budget <= cfg.max_deployed_usd, "{tag}: one pair deployable");
            }
        }
    }

    #[test]
    fn limits_are_ordered_and_scale_with_the_bankroll() {
        for profile in Profile::ALL {
            let mut last: Option<ProfileSummary> = None;
            for bankroll in bankrolls() {
                let s = summarize(profile, bankroll);
                let tag = format!("{profile:?} at {bankroll}");
                assert!(
                    s.max_unpaired_per_market_usd <= s.max_event_group_unpaired_usd,
                    "{tag}"
                );
                assert!(
                    s.max_event_group_unpaired_usd <= s.max_unpaired_total_usd,
                    "{tag}"
                );
                assert!(s.max_unpaired_total_usd <= s.max_deployed_usd, "{tag}");
                assert_eq!(s.max_deployed_usd + s.cash_reserve_usd, bankroll, "{tag}");
                assert!((1..=200).contains(&s.markets_with_new_risk), "{tag}");
                assert!(s.monitored_markets >= s.markets_with_new_risk, "{tag}");
                assert!(s.monitored_markets <= 200, "{tag}");
                assert_eq!(s.max_open_orders, 2 * s.markets_with_new_risk, "{tag}");
                assert!(s.pair_capital_ceiling_usd <= s.max_deployed_usd, "{tag}");
                if let Some(prev) = &last {
                    assert!(
                        s.pair_budget_usd >= prev.pair_budget_usd,
                        "{tag}: pair budget"
                    );
                    assert!(
                        s.max_deployed_usd > prev.max_deployed_usd,
                        "{tag}: deployed"
                    );
                    assert!(
                        s.pair_capital_ceiling_usd >= prev.pair_capital_ceiling_usd,
                        "{tag}: usable capital"
                    );
                }
                last = Some(s);
            }
        }
    }

    /// The per-market cap never strands a large bankroll: it is far above one pair budget,
    /// so what bounds usable capital is the pair budget and the market count, not that cap.
    #[test]
    fn large_bankroll_per_market_cap_is_not_the_binding_limit() {
        for profile in Profile::ALL {
            for bankroll in [dec("25000"), dec("50000"), dec("100000")] {
                let s = summarize(profile, bankroll);
                assert!(s.max_unpaired_per_market_usd >= s.pair_budget_usd * dec("5"));
            }
        }
    }

    #[test]
    fn no_profile_uses_the_fixed_twenty_or_forces_two_hundred() {
        let counts: Vec<u32> = bankrolls()
            .into_iter()
            .map(|b| summarize(Profile::BalancedAdaptive, b).markets_with_new_risk)
            .collect();
        assert!(counts.iter().any(|n| *n != 20));
        assert!(counts.iter().any(|n| *n < 200));
        assert!(counts.windows(2).all(|w| w[1] >= w[0]), "{counts:?}");
    }

    #[test]
    fn defaults_and_stored_configs_are_untouched_by_profiles() {
        let defaults = paper_strategy_defaults();
        assert!(defaults.pair_sizing.is_none());
        assert!(!defaults.second_leg_full_remainder);
        assert!(defaults.completion_reserve_pct.is_zero());
        assert!(defaults.first_leg_selection.is_cheapest());
        assert!(defaults.first_leg_quote.is_legacy());
        // A stored config serialises without the new keys and reads back unchanged.
        let json = serde_json::to_value(&defaults).unwrap();
        for key in [
            "pair_sizing",
            "second_leg_full_remainder",
            "completion_reserve_pct",
            "first_leg_selection",
            "first_leg_quote",
            "first_leg_preferred",
        ] {
            assert!(
                json.get(key).is_none(),
                "{key} must not be written by default"
            );
        }
        let back: GdsmConfig = serde_json::from_value(json).unwrap();
        assert_eq!(back, defaults);
    }

    #[test]
    fn profile_round_trips_through_json() {
        let cfg = with_first_leg_variant(
            profile_config(Profile::BalancedAdaptive, dec("10000")),
            FirstLegVariant::MidRange,
        );
        let back: GdsmConfig = serde_json::from_value(serde_json::to_value(&cfg).unwrap()).unwrap();
        assert_eq!(back, cfg);
    }
    /// Prints the three profile tables (`cargo test --lib print_profile_tables -- --ignored
    /// --nocapture`). Not a check: it regenerates the tables of the implementation report.
    #[test]
    #[ignore]
    fn print_profile_tables() {
        for profile in Profile::ALL {
            println!("TABLE {}", profile.label());
            for bankroll in bankrolls() {
                let s = summarize(profile, bankroll);
                let pct = profile_config(profile, bankroll)
                    .exposure_limits_pct
                    .map(|p| {
                        format!(
                            "{}/{}/{}",
                            p.max_unpaired_per_market_pct.normalize(),
                            p.max_event_group_unpaired_pct.normalize(),
                            p.max_unpaired_total_pct.normalize()
                        )
                    })
                    .unwrap_or_default();
                println!(
                    "ROW|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                    bankroll,
                    s.pair_budget_usd,
                    s.min_order_shares,
                    s.max_order_usd,
                    s.max_deployed_usd.round(),
                    s.cash_reserve_usd.round(),
                    s.completion_reserve_pct,
                    s.completion_reserve_usd.round(),
                    s.max_unpaired_total_usd.round_dp(2).normalize(),
                    s.max_unpaired_per_market_usd.round_dp(2).normalize(),
                    s.max_event_group_unpaired_usd.round_dp(2).normalize(),
                    s.monitored_markets,
                    s.markets_with_new_risk,
                    s.max_open_orders,
                    s.pair_capital_ceiling_usd.round(),
                    pct
                );
            }
        }
    }
}
