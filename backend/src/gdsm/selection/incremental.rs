//! Admit a qualifying market as soon as it is discovered.
//! The three-market count is a milestone. It does not delay the first entry.

use std::collections::BTreeSet;

use super::super::engine::{book_state, screen_market_checks, BookState, GdsmConfig, MarketSnap};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreEntry {
    Ready,
    Stale,
    MissingTimestamp,
    IncompleteBook,
    InvalidBook,
    ThinDepth,
    NoEdge,
    Halted,
    Screen,
    InUniverse,
    LiveOrder,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionAction {
    Enter,
    Reject(&'static str),
    Skip(&'static str),
}

#[derive(Clone, Debug)]
pub struct AdmissionState {
    pub adds_done: u32,
    /// Universe entries (drives the three-market milestone only).
    pub universe_len: usize,
    /// Slots taken as discovery counts them (`gdsm::slots::SlotUsage::used`): markets that
    /// occupy a slot plus empty entries still inside their idle grace. Compared with
    /// `max_concurrent`.
    pub slots_used: usize,
    pub max_adds: u32,
    pub max_concurrent: u32,
    pub claimed: BTreeSet<String>,
}

impl AdmissionState {
    /// Every universe entry counted as a slot (callers without engine state, and tests).
    pub fn new(universe_len: usize, max_adds: u32, max_concurrent: u32) -> Self {
        Self::with_slots(universe_len, universe_len, max_adds, max_concurrent)
    }

    pub fn with_slots(
        universe_len: usize,
        slots_used: usize,
        max_adds: u32,
        max_concurrent: u32,
    ) -> Self {
        Self {
            adds_done: 0,
            universe_len,
            slots_used,
            max_adds,
            max_concurrent,
            claimed: BTreeSet::new(),
        }
    }
}

pub fn snap_pre_entry(snap: &MarketSnap, cfg: &GdsmConfig, now: i64) -> PreEntry {
    match book_state(snap, cfg, now) {
        BookState::Active | BookState::QuietConfirmed => {}
        BookState::MissingTimestamp => return PreEntry::MissingTimestamp,
        BookState::Incomplete => return PreEntry::IncompleteBook,
        BookState::InvalidTick | BookState::InvalidBook => return PreEntry::InvalidBook,
        BookState::StaleUnconfirmed | BookState::VenueEvidenceExpired => {
            return PreEntry::Stale;
        }
    }
    let checks = screen_market_checks(snap, cfg, now);
    if checks
        .iter()
        .any(|c| !c.passed && c.name.ends_with("min_depth_usd"))
    {
        return PreEntry::ThinDepth;
    }
    if checks.iter().any(|c| !c.passed) {
        return PreEntry::Screen;
    }
    PreEntry::Ready
}

/// Stable machine-readable reason for a pre-entry book rejection (metrics and journals).
pub fn pre_entry_reason(gate: PreEntry) -> Option<&'static str> {
    match gate {
        PreEntry::Stale => Some("stale_book"),
        PreEntry::MissingTimestamp => Some("missing_timestamp"),
        PreEntry::IncompleteBook => Some("book_incomplete"),
        PreEntry::InvalidBook => Some("book_invalid"),
        PreEntry::ThinDepth => Some("insufficient_depth"),
        PreEntry::NoEdge => Some("insufficient_edge"),
        PreEntry::Halted => Some("strategy_halted"),
        PreEntry::Screen => Some("screen_failed"),
        PreEntry::Ready | PreEntry::InUniverse | PreEntry::LiveOrder => None,
    }
}

pub fn admission_action(id: &str, gate: PreEntry, state: &AdmissionState) -> AdmissionAction {
    if state.claimed.contains(id) || matches!(gate, PreEntry::InUniverse | PreEntry::LiveOrder) {
        return AdmissionAction::Skip("duplicate");
    }
    if matches!(
        gate,
        PreEntry::Stale
            | PreEntry::MissingTimestamp
            | PreEntry::IncompleteBook
            | PreEntry::InvalidBook
            | PreEntry::ThinDepth
            | PreEntry::NoEdge
            | PreEntry::Halted
            | PreEntry::Screen
    ) {
        return AdmissionAction::Reject(pre_entry_reason(gate).unwrap_or("screen_failed"));
    }
    if state.adds_done >= state.max_adds {
        AdmissionAction::Skip("max_adds_per_scan")
    } else if state.max_concurrent > 0 && state.slots_used >= state.max_concurrent as usize {
        AdmissionAction::Skip("max_concurrent_markets")
    } else {
        AdmissionAction::Enter
    }
}

/// Records the admission. A second claim for the same id returns false.
pub fn claim_admission(state: &mut AdmissionState, id: &str) -> bool {
    if !state.claimed.insert(id.to_string()) {
        return false;
    }
    state.adds_done = state.adds_done.saturating_add(1);
    state.universe_len = state.universe_len.saturating_add(1);
    // A just-admitted market is reserved: it takes a slot before its first order exists.
    state.slots_used = state.slots_used.saturating_add(1);
    true
}

pub fn release_claim(state: &mut AdmissionState, id: &str) {
    if state.claimed.remove(id) {
        state.adds_done = state.adds_done.saturating_sub(1);
        state.universe_len = state.universe_len.saturating_sub(1);
        state.slots_used = state.slots_used.saturating_sub(1);
    }
}

#[derive(Clone, Debug)]
pub struct DiscoveryItem {
    pub condition_id: String,
    pub gate: PreEntry,
}

#[derive(Clone, Debug)]
pub struct DiscoveryWalk {
    pub entered: Vec<String>,
    pub rejected: Vec<(String, &'static str)>,
    pub skipped: Vec<(String, &'static str)>,
    /// How many discovered items had been seen when the first entry was decided.
    pub seen_at_first_entry: Option<usize>,
    pub milestone_complete: bool,
    pub entered_after_milestone: bool,
}

pub fn walk_discovery(items: &[DiscoveryItem], mut state: AdmissionState) -> DiscoveryWalk {
    let mut out = DiscoveryWalk {
        entered: Vec::new(),
        rejected: Vec::new(),
        skipped: Vec::new(),
        seen_at_first_entry: None,
        milestone_complete: false,
        entered_after_milestone: false,
    };
    for (index, item) in items.iter().enumerate() {
        match admission_action(&item.condition_id, item.gate, &state) {
            AdmissionAction::Enter => {
                if !claim_admission(&mut state, &item.condition_id) {
                    out.skipped
                        .push((item.condition_id.clone(), "duplicate"));
                    continue;
                }
                if out.seen_at_first_entry.is_none() {
                    out.seen_at_first_entry = Some(index + 1);
                }
                if state.universe_len >= 3 {
                    if out.milestone_complete {
                        out.entered_after_milestone = true;
                    }
                    out.milestone_complete = true;
                }
                out.entered.push(item.condition_id.clone());
            }
            AdmissionAction::Reject(reason) => {
                out.rejected.push((item.condition_id.clone(), reason));
            }
            AdmissionAction::Skip(reason) => {
                out.skipped.push((item.condition_id.clone(), reason));
            }
        }
    }
    out
}

pub fn milestone_complete(admitted: usize) -> bool {
    admitted >= 3
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::selection::fixtures::rich_snap;
    use crate::gdsm::{
        max_second_leg_price, normalize_engine_after_load, pair_ok, paper_10k, step, EngineState,
        OrderSide, OrderStatus, QuoteMode, SimMode, StepInput,
    };
    use std::str::FromStr;
    use rust_decimal::Decimal;

    fn ready(id: &str) -> DiscoveryItem {
        DiscoveryItem {
            condition_id: id.into(),
            gate: PreEntry::Ready,
        }
    }

    fn limits(max_adds: u32) -> AdmissionState {
        AdmissionState::new(0, max_adds, 20)
    }

    #[test]
    fn first_market_is_entered_before_three_exist() {
        let items = vec![ready("m1"), ready("m2"), ready("m3")];
        let walk = walk_discovery(&items, limits(3));
        assert_eq!(walk.entered, vec!["m1", "m2", "m3"]);
        assert_eq!(walk.seen_at_first_entry, Some(1));
        assert!(walk.milestone_complete);
    }

    #[test]
    fn second_market_is_admitted_while_the_first_is_unfilled() {
        let mut state = limits(3);
        assert_eq!(
            admission_action("m1", PreEntry::Ready, &state),
            AdmissionAction::Enter
        );
        assert!(claim_admission(&mut state, "m1"));
        let second = admission_action("m2", PreEntry::Ready, &state);
        assert_eq!(second, AdmissionAction::Enter);
        let blocked = admission_action("m1", PreEntry::LiveOrder, &state);
        assert_eq!(blocked, AdmissionAction::Skip("duplicate"));
    }

    #[test]
    fn third_market_completes_the_milestone_and_discovery_continues() {
        let items = vec![ready("m1"), ready("m2"), ready("m3"), ready("m4")];
        let walk = walk_discovery(&items, limits(4));
        assert!(walk.milestone_complete);
        assert!(walk.entered_after_milestone);
        assert_eq!(walk.entered.len(), 4);
        assert!(milestone_complete(3));
        assert!(!milestone_complete(2));
    }

    #[test]
    fn fourth_market_waits_when_the_scan_cap_is_three() {
        let items = vec![ready("m1"), ready("m2"), ready("m3"), ready("m4")];
        let walk = walk_discovery(&items, limits(3));
        assert_eq!(walk.entered, vec!["m1", "m2", "m3"]);
        assert!(walk
            .skipped
            .iter()
            .any(|(id, reason)| id == "m4" && *reason == "max_adds_per_scan"));
    }

    #[test]
    fn fourth_market_is_admitted_when_the_cap_allows_it() {
        let walk = walk_discovery(
            &[ready("m1"), ready("m2"), ready("m3"), ready("m4")],
            limits(4),
        );
        assert_eq!(walk.entered.len(), 4);
    }

    #[test]
    fn full_catalog_is_not_required_before_the_first_entry() {
        let mut items = vec![ready("m1")];
        items.extend((2..30).map(|n| ready(&format!("later-{n}"))));
        let walk = walk_discovery(&items, limits(1));
        assert_eq!(walk.seen_at_first_entry, Some(1));
        assert!(walk.seen_at_first_entry.unwrap() < items.len());
        assert_eq!(walk.entered, vec!["m1"]);
    }

    #[test]
    fn stale_missing_depth_and_edge_do_not_enter() {
        let items = vec![
            DiscoveryItem {
                condition_id: "stale".into(),
                gate: PreEntry::Stale,
            },
            DiscoveryItem {
                condition_id: "clock".into(),
                gate: PreEntry::MissingTimestamp,
            },
            DiscoveryItem {
                condition_id: "depth".into(),
                gate: PreEntry::ThinDepth,
            },
            DiscoveryItem {
                condition_id: "edge".into(),
                gate: PreEntry::NoEdge,
            },
            ready("ok"),
        ];
        let walk = walk_discovery(&items, limits(3));
        assert_eq!(walk.entered, vec!["ok"]);
        assert!(walk.rejected.iter().any(|(_, r)| *r == "stale_book"));
        assert!(walk
            .rejected
            .iter()
            .any(|(_, r)| *r == "missing_timestamp"));
        assert!(walk
            .rejected
            .iter()
            .any(|(_, r)| *r == "insufficient_depth"));
        assert!(walk
            .rejected
            .iter()
            .any(|(_, r)| *r == "insufficient_edge"));
    }

    #[test]
    fn duplicate_claim_does_not_create_a_second_admission() {
        let mut state = limits(3);
        assert!(claim_admission(&mut state, "m1"));
        assert!(!claim_admission(&mut state, "m1"));
        assert_eq!(state.adds_done, 1);
        assert_eq!(
            admission_action("m1", PreEntry::Ready, &state),
            AdmissionAction::Skip("duplicate")
        );
    }

    #[test]
    fn overlapping_claims_admit_once() {
        let mut shared = limits(3);
        assert_eq!(
            admission_action("m1", PreEntry::Ready, &shared),
            AdmissionAction::Enter
        );
        assert!(claim_admission(&mut shared, "m1"));
        assert_eq!(
            admission_action("m1", PreEntry::Ready, &shared),
            AdmissionAction::Skip("duplicate")
        );
    }

    #[test]
    fn snap_clock_rules_reject_stale_and_missing_books() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        assert_eq!(cfg.max_pair_cost.to_string(), "0.98");
        assert_eq!(cfg.min_net_edge.to_string(), "0.01");
        assert_eq!(cfg.book_stale_secs, 15);
        assert_eq!(cfg.min_depth_usd.to_string(), "50");
        let fresh = rich_snap(now);
        assert_eq!(snap_pre_entry(&fresh, &cfg, now), PreEntry::Ready);
        let mut stale = fresh.clone();
        stale.book_ts = now - 60;
        assert_eq!(snap_pre_entry(&stale, &cfg, now), PreEntry::Stale);
        let mut missing = fresh.clone();
        missing.data_ok = false;
        missing.book_ts = 0;
        assert_eq!(
            snap_pre_entry(&missing, &cfg, now),
            PreEntry::MissingTimestamp
        );
    }

    #[test]
    fn first_leg_is_attempted_on_one_market_and_restart_does_not_duplicate() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let snap = rich_snap(now);
        let mut state = EngineState::new(Decimal::from(10_000));
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap.clone()],
            },
        );
        assert!(
            !report.placed.is_empty(),
            "one fresh market must attempt a first-leg paper bid"
        );
        assert!(state.capital.identity_ok());
        let live = live_buys(&state, &snap.condition_id);
        assert!(live >= 1);
        let again = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap.clone()],
            },
        );
        assert!(again.placed.is_empty(), "a second tick must not stack the bid");
        assert_eq!(live_buys(&state, &snap.condition_id), live);
        assert!(state.capital.identity_ok());

        let saved = serde_json::to_value(&state).unwrap();
        let mut restored: EngineState = serde_json::from_value(saved).unwrap();
        normalize_engine_after_load(&mut restored);
        let after = step(
            &mut restored,
            StepInput {
                now: now + 2,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap.clone()],
            },
        );
        assert!(after.placed.is_empty());
        assert_eq!(live_buys(&restored, &snap.condition_id), live);
        assert!(restored.capital.identity_ok());
    }

    #[test]
    fn second_leg_cap_and_merge_gate_stay_on_the_pair_ceiling() {
        let cfg = paper_10k();
        let avg = Decimal::from_str("0.40").unwrap();
        let cap = max_second_leg_price(&cfg, avg).expect("second-leg cap");
        // 0.98 - 0.40 = 0.58: ceiling and edge are independent (edge at the cap is 0.02).
        assert!(cap <= Decimal::from_str("0.58").unwrap());
        assert!(pair_ok(&cfg, avg, cap));
        assert!(!pair_ok(
            &cfg,
            avg,
            Decimal::from_str("0.60").unwrap()
        ));
        let now = 1_700_000_000i64;
        let snap = rich_snap(now);
        let mut state = EngineState::new(Decimal::from(10_000));
        let report = step(
            &mut state,
            StepInput {
                now,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap.clone()],
            },
        );
        assert!(report.new_merges.is_empty());
        assert!(state.orders.iter().all(|o| o.side == OrderSide::Buy));
        assert!(state.capital.identity_ok());
        let held = step(
            &mut state,
            StepInput {
                now: now + 1,
                mode: QuoteMode::Hybrid,
                sim: SimMode::Conservative,
                config: &cfg,
                snaps: &[snap],
            },
        );
        assert!(held.new_merges.is_empty());
        assert!(held.placed.is_empty());
        assert!(state.capital.identity_ok());
    }

    fn live_buys(state: &EngineState, condition: &str) -> usize {
        state
            .orders
            .iter()
            .filter(|o| {
                o.condition_id == condition
                    && o.side == OrderSide::Buy
                    && matches!(
                        o.status,
                        OrderStatus::Open | OrderStatus::Partial | OrderStatus::CancelPending
                    )
            })
            .count()
    }

    // --- GDSM qualification regressions (2026-12-14: venue book clock vs data freshness) ---

    use crate::gdsm::engine::{book_unusable, screen_market_checks};

    fn book_freshness(snap: &crate::gdsm::MarketSnap, cfg: &crate::gdsm::GdsmConfig, now: i64) -> bool {
        screen_market_checks(snap, cfg, now)
            .iter()
            .find(|check| check.name == "book_freshness")
            .map(|check| check.passed)
            .expect("book_freshness check")
    }

    #[test]
    fn a_fresh_but_long_unchanged_book_is_not_rejected() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let mut snap = rich_snap(now);
        // The venue last changed the book 5 minutes ago, but served this exact book
        // uncached just now: quiet, not stale.
        snap.book_ts = now - 300;
        snap.venue_confirmed_ts = now;
        assert_eq!(snap_pre_entry(&snap, &cfg, now), PreEntry::Ready);
        assert!(book_freshness(&snap, &cfg, now));
        assert!(!book_unusable(&snap, &cfg, now));
    }

    #[test]
    fn a_truly_stale_book_is_rejected() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let mut snap = rich_snap(now);
        snap.book_ts = now - 300;
        snap.venue_confirmed_ts = 0; // no venue evidence: the unchanged book is stale
        assert_eq!(snap_pre_entry(&snap, &cfg, now), PreEntry::Stale);
        assert!(!book_freshness(&snap, &cfg, now));
        assert!(book_unusable(&snap, &cfg, now));
    }

    #[test]
    fn an_unknown_book_state_is_handled_safely() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let mut snap = rich_snap(now);
        snap.data_ok = false;
        snap.book_ts = 0;
        snap.venue_confirmed_ts = 0;
        assert_eq!(snap_pre_entry(&snap, &cfg, now), PreEntry::MissingTimestamp);
        assert!(!book_freshness(&snap, &cfg, now));
        assert!(book_unusable(&snap, &cfg, now));
    }

    #[test]
    fn a_confirmed_quiet_book_passes_the_existing_screen() {
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let mut snap = rich_snap(now);
        snap.book_ts = now - 98; // the production stale_book detail
        snap.venue_confirmed_ts = now;
        assert_eq!(snap_pre_entry(&snap, &cfg, now), PreEntry::Ready);
        assert!(book_freshness(&snap, &cfg, now));
        assert!(book_unusable(&snap, &cfg, now) == false);
    }

    #[test]
    fn a_qualified_market_enters_without_waiting_for_the_rest_of_discovery() {
        let items = vec![
            DiscoveryItem {
                condition_id: "stale".into(),
                gate: PreEntry::Stale,
            },
            ready("newly-qualified"),
            ready("later-1"),
            ready("later-2"),
        ];
        let walk = walk_discovery(&items, limits(3));
        assert_eq!(walk.entered[0], "newly-qualified");
        assert_eq!(walk.seen_at_first_entry, Some(2));
        assert!(walk.entered.len() <= 3);
    }

    #[test]
    fn the_same_market_is_never_admitted_twice_in_one_scan() {
        let items = vec![ready("m1"), ready("m1"), ready("m2")];
        let walk = walk_discovery(&items, limits(3));
        assert_eq!(walk.entered, vec!["m1", "m2"]);
        assert!(walk
            .skipped
            .iter()
            .any(|(id, reason)| id == "m1" && *reason == "duplicate"));
    }

    #[test]
    fn book_state_classification_separates_stale_incomplete_and_invalid_books() {
        use crate::gdsm::engine::{book_state, BookState};
        let now = 1_700_000_000i64;
        let cfg = paper_10k();
        let fresh = rich_snap(now);
        assert_eq!(book_state(&fresh, &cfg, now), BookState::Active);

        let mut quiet = fresh.clone();
        quiet.book_ts = now - 300;
        quiet.venue_confirmed_ts = now - 5;
        assert_eq!(book_state(&quiet, &cfg, now), BookState::QuietConfirmed);

        let mut stale = fresh.clone();
        stale.book_ts = now - 300;
        assert_eq!(
            book_state(&stale, &cfg, now),
            BookState::StaleUnconfirmed
        );
        assert_eq!(snap_pre_entry(&stale, &cfg, now), PreEntry::Stale);
        assert_eq!(
            admission_action("m", PreEntry::Stale, &limits(1)),
            AdmissionAction::Reject("stale_book")
        );

        let mut expired = fresh.clone();
        expired.book_ts = now - 300;
        expired.venue_confirmed_ts = now - 100;
        assert_eq!(
            book_state(&expired, &cfg, now),
            BookState::VenueEvidenceExpired
        );

        let mut missing = fresh.clone();
        missing.data_ok = false;
        missing.book_ts = 0;
        assert_eq!(
            book_state(&missing, &cfg, now),
            BookState::MissingTimestamp
        );

        let mut incomplete = fresh.clone();
        incomplete.yes.bids.clear();
        assert_eq!(book_state(&incomplete, &cfg, now), BookState::Incomplete);
        assert_eq!(
            snap_pre_entry(&incomplete, &cfg, now),
            PreEntry::IncompleteBook
        );
        assert_eq!(
            admission_action("m", PreEntry::IncompleteBook, &limits(1)),
            AdmissionAction::Reject("book_incomplete")
        );

        let mut invalid_tick = fresh.clone();
        invalid_tick.yes.tick_size = rust_decimal::Decimal::ZERO;
        assert_eq!(
            book_state(&invalid_tick, &cfg, now),
            BookState::InvalidTick
        );
        assert_eq!(
            snap_pre_entry(&invalid_tick, &cfg, now),
            PreEntry::InvalidBook
        );
        assert_eq!(
            admission_action("m", PreEntry::InvalidBook, &limits(1)),
            AdmissionAction::Reject("book_invalid")
        );
    }
}
