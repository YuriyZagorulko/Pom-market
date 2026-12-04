//! Replay-only GDSM config defaults (orchestration, not engine logic).

use rust_decimal::Decimal;

use crate::gdsm::GdsmConfig;

/// Apply historical replay policy on top of parsed `GdsmConfig`.
///
/// - Always sets `all_binary = true` for tape replay.
/// - Applies optional top-level `fee_bps` override from replay JSON.
/// - **Daily loss:** if the caller did not supply `gdsm_config`, force `max_daily_loss_usd = 0`
///   so long tapes are not stopped by calendar day boundaries. If the caller *did* supply
///   `gdsm_config` (Strategy Lab locked snapshot or advanced replay), preserve the user's
///   `max_daily_loss_usd` (including explicit zero to disable).
pub fn apply_replay_gdsm_defaults(
    mut config: GdsmConfig,
    user_supplied_gdsm: bool,
    top_level_fee_bps: Option<i32>,
) -> GdsmConfig {
    config.all_binary = true;
    if let Some(fee) = top_level_fee_bps {
        config.fee_bps = fee;
    }
    if !user_supplied_gdsm {
        config.max_daily_loss_usd = Decimal::ZERO;
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    #[test]
    fn clears_daily_loss_when_gdsm_not_supplied() {
        let mut cfg = crate::gdsm::paper_10k();
        cfg.max_daily_loss_usd = Decimal::from_str("100").unwrap();
        let out = apply_replay_gdsm_defaults(cfg, false, None);
        assert_eq!(out.max_daily_loss_usd, Decimal::ZERO);
    }

    #[test]
    fn preserves_daily_loss_when_gdsm_supplied() {
        let mut cfg = crate::gdsm::paper_10k();
        cfg.max_daily_loss_usd = Decimal::from_str("250").unwrap();
        let out = apply_replay_gdsm_defaults(cfg, true, None);
        assert_eq!(out.max_daily_loss_usd, Decimal::from_str("250").unwrap());
    }
}
