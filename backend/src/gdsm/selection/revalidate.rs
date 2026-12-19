//! Apply-time CLOB revalidation (outside DB transactions).

use serde::Serialize;

use crate::polymarket::http::PublicClient;

use super::super::engine::{
    resting_pair_economics, screen_market_checks, screen_meta, EngineState, GdsmConfig, Regime,
};
use super::super::runtime::collect_discovery_snaps;
use super::super::store::ListedMarket;
use super::codes;
use super::execution::assess_execution_suitability;
use super::score::{classify_tape, TapeQuality};

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ApplyRevalidation {
    pub passed: bool,
    pub reason_code: Option<&'static str>,
    pub detail: String,
    pub pair_ok: bool,
    pub tape_quality: Option<String>,
}

pub async fn revalidate_auto_add(
    client: &PublicClient,
    data_api: &str,
    market: &ListedMarket,
    cfg: &GdsmConfig,
    state: &EngineState,
    now: i64,
) -> ApplyRevalidation {
    if let Err(err) = screen_meta(
        &market.condition_id,
        &market.tags,
        market.neg_risk,
        market.closed,
        false,
        true,
        market.end_ts,
        cfg,
        now,
    ) {
        return fail(codes::meta_code_from_err(&err), err);
    }

    let collected = collect_discovery_snaps(
        client,
        data_api,
        &[market.clone()],
        now,
        &state.last_yes_mid,
    )
    .await;

    if let Some(miss) = collected.misses.first() {
        return fail(codes::APPLY_REVALIDATE_CLOB, miss.error.clone());
    }
    let Some(mut snap) = collected.snaps.into_iter().next() else {
        return fail(codes::APPLY_REVALIDATE_CLOB, "no snap".into());
    };
    crate::gdsm::runtime::extend_candidate_tape(client.http_client(), data_api, &mut snap, now)
        .await;
    revalidate_snap(&snap, cfg, state, now)
}

pub fn revalidate_snap(
    snap: &super::super::MarketSnap,
    cfg: &GdsmConfig,
    state: &EngineState,
    now: i64,
) -> ApplyRevalidation {
    let checks = screen_market_checks(snap, cfg, now);
    if checks.iter().any(|c| !c.passed) {
        let detail = checks
            .iter()
            .find(|c| !c.passed)
            .map(|c| format!("{}: {}", c.name, c.explanation))
            .unwrap_or_else(|| "screen_failed".into());
        return fail(codes::SCREEN_FAILED, detail);
    }

    // One leg with a post-only bid is enough to buy; the other leg is needed only by
    // MERGE, and MERGE is not a condition of a purchase.
    let econ = resting_pair_economics(snap, cfg, state, Regime::Quiet);
    if econ.yes_bid.is_none() && econ.no_bid.is_none() {
        return fail(codes::ECON_NO_POST_ONLY, "no post-only bids".into());
    }

    let tape = classify_tape(snap, &econ);
    let tape_label = tape_quality_label(tape);
    if tape != TapeQuality::DualConfirmed {
        return fail(
            codes::APPLY_REVALIDATE_TAPE,
            format!("tape={tape_label} at apply"),
        );
    }
    // The entry decision on the book in hand: the market is added only while the engine
    // would still bid in it. A pair that can be completed is not required.
    let opportunity = crate::gdsm::maker_quote::opportunity(state, cfg, snap, now);
    let suit = assess_execution_suitability(snap, cfg, &opportunity, now);
    if !suit.executable {
        return fail(execution_code(&suit.codes), suit.detail);
    }

    ApplyRevalidation {
        passed: true,
        reason_code: None,
        detail: "ok".into(),
        pair_ok: econ.pair_ok,
        tape_quality: Some(tape_label.into()),
    }
}

fn fail(code: &'static str, detail: String) -> ApplyRevalidation {
    ApplyRevalidation {
        passed: false,
        reason_code: Some(code),
        detail,
        pair_ok: false,
        tape_quality: None,
    }
}

fn execution_code(codes_found: &[String]) -> &'static str {
    const KNOWN: &[&str] = &[
        codes::EXEC_LIQUIDITY_FAILED,
        codes::EXEC_NO_POST_ONLY_BID,
        codes::EXEC_EXPOSURE_LIMIT,
        codes::EXEC_RESIDUAL_HORIZON,
        codes::EXEC_NOT_EXECUTABLE,
    ];
    for known in KNOWN {
        if codes_found.iter().any(|c| c == known) {
            return known;
        }
    }
    codes::EXEC_NOT_EXECUTABLE
}

fn tape_quality_label(tape: TapeQuality) -> &'static str {
    match tape {
        TapeQuality::Absent => "absent",
        TapeQuality::Partial => "partial",
        TapeQuality::DualConfirmed => "dual_confirmed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::fixtures::rich_snap;

    #[test]
    fn snap_revalidate_rich_fixture_dual_confirmed() {
        let now = 1_700_000_000i64;
        let snap = rich_snap(now);
        let cfg = crate::gdsm::paper_10k();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let out = super::revalidate_snap(&snap, &cfg, &state, now);
        assert!(out.passed, "{}", out.detail);
        assert_eq!(out.tape_quality.as_deref(), Some("dual_confirmed"));
    }

    #[test]
    fn snap_revalidate_rejects_a_stale_book() {
        let now = 1_700_000_000i64;
        let mut snap = rich_snap(now);
        snap.book_ts = now - 60;
        let cfg = crate::gdsm::paper_10k();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let out = super::revalidate_snap(&snap, &cfg, &state, now);
        assert!(!out.passed, "{}", out.detail);
    }

    /// Prints that show only one side of a cycle do not admit a market.
    #[test]
    fn a_tape_without_a_whole_cycle_does_not_revalidate() {
        let now = 1_700_000_000i64;
        let snap = crate::gdsm::selection::fixtures::rich_snap_partial_tape(now);
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let cfg = crate::gdsm::paper_10k();
        let blocked = super::revalidate_snap(&snap, &cfg, &state, now);
        assert!(!blocked.passed, "{}", blocked.detail);
        assert_eq!(blocked.reason_code, Some(codes::APPLY_REVALIDATE_TAPE));
    }

    /// A market whose bids close no pair still revalidates: the pair is not a condition.
    #[test]
    fn a_market_without_pair_economics_revalidates_on_its_entry_decision() {
        let now = 1_700_000_000i64;
        let mut snap = rich_snap(now);
        snap.yes = crate::gdsm::selection::fixtures::book("0.45", "800", "0.50", "800");
        snap.no = crate::gdsm::selection::fixtures::book("0.54", "800", "0.59", "800");
        for p in &mut snap.trades {
            p.price = if p.leg == crate::gdsm::Leg::Yes {
                "0.45".parse().unwrap()
            } else {
                "0.54".parse().unwrap()
            };
        }
        let cfg = crate::gdsm::paper_10k();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let out = super::revalidate_snap(&snap, &cfg, &state, now);
        assert!(out.passed, "{}", out.detail);
        assert!(!out.pair_ok, "0.45 + 0.54 is above the merge ceiling");
    }

    #[test]
    fn horizon_fail_without_network() {
        let now = 1_700_000_000i64;
        let mut m = rich_snap(now);
        m.end_ts = now + 3600;
        let market = ListedMarket {
            condition_id: m.condition_id.clone(),
            event_group: m.event_group.clone(),
            title: m.title.clone(),
            yes_token: m.yes_token.clone(),
            no_token: m.no_token.clone(),
            end_ts: m.end_ts,
            tags: m.tags.clone(),
            neg_risk: m.neg_risk,
            closed: m.closed,
        };
        let cfg = crate::gdsm::paper_10k();
        let state = EngineState::new(rust_decimal::Decimal::from(10_000));
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = PublicClient::new(
            "http://127.0.0.1:9".into(),
            "http://127.0.0.1:9".into(),
            "http://127.0.0.1:9".into(),
        );
        let out = rt.block_on(revalidate_auto_add(
            &client,
            "http://127.0.0.1:9",
            &market,
            &cfg,
            &state,
            now,
        ));
        assert!(!out.passed);
        assert_eq!(out.reason_code, Some(codes::META_HORIZON));
    }
}
