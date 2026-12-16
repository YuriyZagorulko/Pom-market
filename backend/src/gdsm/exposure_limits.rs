//! Dynamic exposure limits: the four unpaired-exposure caps as a share of the strategy's
//! configured bankroll.
//!
//! `limit = bankroll × percentage / 100`, rounded **down** to the cent.
//!
//! | Cap | Config field it sets | `paper_10k` share |
//! |---|---|---:|
//! | Max unpaired per market | `max_unpaired_per_market_usd` | 5 % |
//! | Max unpaired per event (this strategy) | `max_event_group_unpaired_usd` | 5 % |
//! | Owner-wide max unpaired per event | `shared_event_exposure_usd` | 5 % |
//! | Max unpaired total | `max_unpaired_total_usd` | 21 % |
//!
//! **Bankroll source.** The configured bankroll, `EngineState.capital.bankroll`
//! (= `gdsm_strategies.bankroll_usd`; `save_locked` refuses a state where they differ). It is
//! never the free cash balance: a fill, a reservation or realized P&L does not move it, so a
//! purchase cannot shrink the caps and trap the position it opened.
//!
//! **When it is applied.** Every `gdsm::step` and every universe-admission check derives the
//! dollar caps again from the bankroll, so a changed bankroll takes effect on the next step.
//! Create and patch also write the derived dollars into the stored config, so every reader of
//! the stored config sees the same numbers.
//!
//! **No silent fallback.** When `exposure_limits_pct` is set, the stored dollar fields are
//! overwritten, never used as a fallback. A missing, zero or negative bankroll is an error:
//! create and start refuse, and a step fails closed (all four caps at zero, so no new
//! first leg is opened) with an `EXPOSURE_LIMITS_INVALID` note.

use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use super::engine::GdsmConfig;

pub const EXPOSURE_LIMITS_INVALID: &str = "EXPOSURE_LIMITS_INVALID";

/// Percentages of the configured bankroll (5 means 5 %). Each must be in (0, 100].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposureLimitPercentages {
    pub max_unpaired_per_market_pct: Decimal,
    pub max_event_group_unpaired_pct: Decimal,
    pub shared_event_exposure_pct: Decimal,
    pub max_unpaired_total_pct: Decimal,
}

impl ExposureLimitPercentages {
    /// The owner-approved shares: 5 % / 5 % / 5 % / 21 %.
    pub fn standard() -> Self {
        Self {
            max_unpaired_per_market_pct: Decimal::from(5),
            max_event_group_unpaired_pct: Decimal::from(5),
            shared_event_exposure_pct: Decimal::from(5),
            max_unpaired_total_pct: Decimal::from(21),
        }
    }

    fn entries(&self) -> [(&'static str, Decimal); 4] {
        [
            (
                "max_unpaired_per_market_pct",
                self.max_unpaired_per_market_pct,
            ),
            (
                "max_event_group_unpaired_pct",
                self.max_event_group_unpaired_pct,
            ),
            ("shared_event_exposure_pct", self.shared_event_exposure_pct),
            ("max_unpaired_total_pct", self.max_unpaired_total_pct),
        ]
    }
}

/// The dollar caps derived from one bankroll, with the shares that produced them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedExposureLimits {
    pub bankroll_usd: Decimal,
    pub percentages: ExposureLimitPercentages,
    pub max_unpaired_per_market_usd: Decimal,
    pub max_event_group_unpaired_usd: Decimal,
    pub shared_event_exposure_usd: Decimal,
    pub max_unpaired_total_usd: Decimal,
}

/// Shares must be in (0, 100].
pub fn validate_percentages(p: &ExposureLimitPercentages) -> Result<(), String> {
    for (name, v) in p.entries() {
        if v <= Decimal::ZERO || v > Decimal::from(100) {
            return Err(format!(
                "exposure_limits_pct.{name} must be greater than 0 and at most 100 (got {v})"
            ));
        }
    }
    Ok(())
}

/// A bankroll the caps can be derived from: present and strictly positive.
pub fn validate_bankroll(bankroll: Decimal) -> Result<(), String> {
    if bankroll <= Decimal::ZERO {
        return Err(format!(
            "dynamic exposure limits need a positive configured bankroll (got {bankroll}); \
             set the strategy bankroll before starting it"
        ));
    }
    Ok(())
}

fn share(bankroll: Decimal, pct: Decimal) -> Decimal {
    (bankroll * pct / Decimal::from(100)).round_dp_with_strategy(2, RoundingStrategy::ToZero)
}

pub fn resolve(
    p: &ExposureLimitPercentages,
    bankroll: Decimal,
) -> Result<ResolvedExposureLimits, String> {
    validate_percentages(p)?;
    validate_bankroll(bankroll)?;
    Ok(ResolvedExposureLimits {
        bankroll_usd: bankroll,
        percentages: p.clone(),
        max_unpaired_per_market_usd: share(bankroll, p.max_unpaired_per_market_pct),
        max_event_group_unpaired_usd: share(bankroll, p.max_event_group_unpaired_pct),
        shared_event_exposure_usd: share(bankroll, p.shared_event_exposure_pct),
        max_unpaired_total_usd: share(bankroll, p.max_unpaired_total_pct),
    })
}

/// The caps in force for `cfg` at `bankroll`. `None` when the strategy uses fixed dollars.
pub fn resolved_for(
    cfg: &GdsmConfig,
    bankroll: Decimal,
) -> Option<Result<ResolvedExposureLimits, String>> {
    cfg.exposure_limits_pct
        .as_ref()
        .map(|p| resolve(p, bankroll))
}

fn write(cfg: &mut GdsmConfig, r: &ResolvedExposureLimits) {
    cfg.max_unpaired_per_market_usd = r.max_unpaired_per_market_usd;
    cfg.max_event_group_unpaired_usd = r.max_event_group_unpaired_usd;
    cfg.shared_event_exposure_usd = Some(r.shared_event_exposure_usd);
    cfg.max_unpaired_total_usd = r.max_unpaired_total_usd;
}

/// Closed caps: every new first leg is refused until the bankroll is fixed.
fn write_closed(cfg: &mut GdsmConfig) {
    cfg.max_unpaired_per_market_usd = Decimal::ZERO;
    cfg.max_event_group_unpaired_usd = Decimal::ZERO;
    cfg.shared_event_exposure_usd = Some(Decimal::ZERO);
    cfg.max_unpaired_total_usd = Decimal::ZERO;
}

/// Create / patch: write the derived dollars into the config that will be stored. Errors on a
/// bad share or bankroll, so the strategy is never saved with caps it cannot honour.
pub fn materialize(cfg: &mut GdsmConfig, bankroll: Decimal) -> Result<(), String> {
    if let Some(r) = resolved_for(cfg, bankroll) {
        write(cfg, &r?);
    }
    Ok(())
}

/// Step and admission: the config with the caps derived from `bankroll`. `Ok(None)` means the
/// strategy uses fixed dollars and `cfg` is used as is. On an invalid bankroll or share the
/// returned config has every cap at zero (fail closed) and the error explains why.
pub fn effective_config(
    cfg: &GdsmConfig,
    bankroll: Decimal,
) -> Option<(GdsmConfig, Result<ResolvedExposureLimits, String>)> {
    let resolved = resolved_for(cfg, bankroll)?;
    let mut out = cfg.clone();
    match &resolved {
        Ok(r) => write(&mut out, r),
        Err(_) => write_closed(&mut out),
    }
    Some((out, resolved))
}

/// Start guard: a strategy with dynamic caps cannot run without a valid bankroll.
pub fn validate_for_start(cfg: &GdsmConfig, bankroll: Decimal) -> Result<(), String> {
    match resolved_for(cfg, bankroll) {
        Some(Err(e)) => Err(e),
        _ => Ok(()),
    }
}

/// One line for logs and journal notes.
pub fn describe(r: &ResolvedExposureLimits) -> String {
    format!(
        "bankroll ${}: market ${} ({}%), event ${} ({}%), owner-wide event ${} ({}%), total ${} ({}%)",
        r.bankroll_usd.normalize(),
        r.max_unpaired_per_market_usd.normalize(),
        r.percentages.max_unpaired_per_market_pct.normalize(),
        r.max_event_group_unpaired_usd.normalize(),
        r.percentages.max_event_group_unpaired_pct.normalize(),
        r.shared_event_exposure_usd.normalize(),
        r.percentages.shared_event_exposure_pct.normalize(),
        r.max_unpaired_total_usd.normalize(),
        r.percentages.max_unpaired_total_pct.normalize(),
    )
}

/// What the API and UI show: the caps in force, in dollars and (when dynamic) as shares.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposureLimitsView {
    /// `dynamic` (derived from the bankroll) or `fixed` (stored dollars).
    pub mode: String,
    pub bankroll_usd: Decimal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percentages: Option<ExposureLimitPercentages>,
    pub max_unpaired_per_market_usd: Decimal,
    pub max_event_group_unpaired_usd: Decimal,
    /// Owner-wide per-event cap; `None` when unset on a fixed-dollar strategy (it then falls
    /// back to `max_event_group_unpaired_usd`).
    pub shared_event_exposure_usd: Option<Decimal>,
    pub max_unpaired_total_usd: Decimal,
    /// Set when the dynamic caps cannot be derived; the caps shown are then all zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn view(cfg: &GdsmConfig, bankroll: Decimal) -> ExposureLimitsView {
    match effective_config(cfg, bankroll) {
        Some((eff, res)) => ExposureLimitsView {
            mode: "dynamic".into(),
            bankroll_usd: bankroll,
            percentages: cfg.exposure_limits_pct.clone(),
            max_unpaired_per_market_usd: eff.max_unpaired_per_market_usd,
            max_event_group_unpaired_usd: eff.max_event_group_unpaired_usd,
            shared_event_exposure_usd: eff.shared_event_exposure_usd,
            max_unpaired_total_usd: eff.max_unpaired_total_usd,
            error: res.err(),
        },
        None => ExposureLimitsView {
            mode: "fixed".into(),
            bankroll_usd: bankroll,
            percentages: None,
            max_unpaired_per_market_usd: cfg.max_unpaired_per_market_usd,
            max_event_group_unpaired_usd: cfg.max_event_group_unpaired_usd,
            shared_event_exposure_usd: cfg.shared_event_exposure_usd,
            max_unpaired_total_usd: cfg.max_unpaired_total_usd,
            error: None,
        },
    }
}
