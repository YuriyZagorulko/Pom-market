//! The event writer's in-memory strategy state (2026-12-17).
//!
//! Market events are processed in memory. A step opens a persistence transaction only
//! when it changed something that has to be durable; a step that decided nothing leaves
//! PostgreSQL alone. See `docs/GDSM-STATE-PERSISTENCE.md`.
//!
//! The state held here is trusted only while `gdsm_strategies.state_rev` still equals
//! the revision it was read or saved at. Every other writer of the strategy (API, the
//! selection worker, operator actions) advances that revision, and the writer then reads
//! the row again under its lock.
//!
//! Two classes of state:
//! - **durable**: everything a restart must find exactly as the last step left it: cash,
//!   reservations, inventory, orders and their timers, idempotency keys, restrictions,
//!   the universe. A change here is saved in the transaction of the step that made it,
//!   exactly as before.
//! - **reconstructible**: values every step recomputes from the next book (marks, book
//!   clocks, the last mid, per-market report rows, counters, the equity sample). They
//!   are saved with the next durable change, or after [`flush_interval`] at the latest.
//!   A crash loses at most that interval of them, and nothing else.
//!
//! [`durable_change`] names every `EngineState` field. A new field does not compile
//! until it is classified there, and it is durable unless it is listed otherwise.

use super::engine::{EngineState, GdsmConfig, Inventory, QuoteMode, SimMode};
use super::exposure::SharedExposure;
use super::store::Persisted;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use uuid::Uuid;

/// Longest time a reconstructible change, or a step note, stays only in memory.
const DEFAULT_FLUSH_SECS: u64 = 5;
/// Step notes kept in memory for one strategy before a flush is forced.
pub(super) const MAX_DEFERRED_NOTES: usize = 256;

fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => default,
    }
}

/// `GDSM_STEP_CACHE=off` makes every event batch run its own transaction again.
pub(super) fn cache_enabled() -> bool {
    env_flag("GDSM_STEP_CACHE", true)
}

/// `GDSM_STATE_PARTS=off` stops new strategies from being split into per-market rows.
/// A strategy that is already split stays split: the row decides, not this switch.
pub(super) fn parts_enabled() -> bool {
    env_flag("GDSM_STATE_PARTS", true)
}

/// `GDSM_STATE_FLUSH_SECS` (1..=60, default 5).
pub(super) fn flush_interval() -> Duration {
    let secs = std::env::var("GDSM_STATE_FLUSH_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_FLUSH_SECS)
        .clamp(1, 60);
    Duration::from_secs(secs)
}

/// A step note whose journal row waits for the next transaction of its strategy.
#[derive(Clone, Debug)]
pub(super) struct DeferredNote {
    pub(super) key: String,
    pub(super) payload: Value,
    pub(super) created_at: DateTime<Utc>,
}

/// One strategy's state as the event writer holds it between transactions.
pub(super) struct CachedStrategy {
    /// `gdsm_strategies.state_rev` this state belongs to.
    pub(super) rev: i64,
    pub(super) owner: Uuid,
    pub(super) quote_mode: QuoteMode,
    pub(super) sim_mode: SimMode,
    pub(super) cfg: GdsmConfig,
    /// The hot state as a read at `rev` returns it, plus the reconstructible changes
    /// made in memory since.
    pub(super) persisted: Persisted,
    /// The part rows stored at `rev`; `None` for a strategy that is not split.
    pub(super) parts: Option<BTreeMap<String, String>>,
    /// When the oldest unsaved reconstructible change was made.
    pub(super) dirty_since: Option<DateTime<Utc>>,
    /// Account state and control last recorded in `account_trading_runtime`.
    pub(super) observed: (String, &'static str),
    /// Revisions of the owner's other running strategies, and their exposure.
    pub(super) siblings: Option<(String, SharedExposure)>,
}

/// How long something has waited since `since`, on the clock the steps run on. A clock
/// that was set back counts as waited long enough: nothing is held back for it.
pub(super) fn waited(since: DateTime<Utc>) -> Duration {
    (super::store::step_clock() - since)
        .to_std()
        .unwrap_or(Duration::MAX)
}

/// The event writer's cache. One writer task owns it; nothing else reads it.
#[derive(Default)]
pub(super) struct StepCache {
    pub(super) strategies: BTreeMap<Uuid, CachedStrategy>,
    /// Step notes waiting for a transaction. Kept apart from the state: a failed
    /// transaction drops the state, not the notes.
    pub(super) notes: BTreeMap<Uuid, Vec<DeferredNote>>,
    /// The newest book clock of each market that a step of the strategy has seen. Kept
    /// apart from the state like the notes: when the state is dropped (another writer
    /// changed the row, a transaction failed) the row read again may hold older clocks,
    /// and a book older than one already seen must stay rejected.
    pub(super) book_clocks: BTreeMap<Uuid, BTreeMap<String, i64>>,
}

impl StepCache {
    /// Remember the book clocks of a state the writer now holds.
    pub(super) fn note_clocks(&mut self, id: Uuid, engine: &EngineState) {
        self.book_clocks.insert(id, engine.last_book_ts.clone());
    }

    /// Put the newest clocks this writer has seen back into a state read from the row:
    /// for every market the row still tracks, the later of the two.
    pub(super) fn restore_clocks(&self, id: Uuid, engine: &mut EngineState) {
        let Some(seen) = self.book_clocks.get(&id) else {
            return;
        };
        for (market, clock) in engine.last_book_ts.iter_mut() {
            if let Some(newer) = seen.get(market).filter(|newer| **newer > *clock) {
                *clock = *newer;
            }
        }
    }
}

impl StepCache {
    /// Strategies with something that has waited for a flush long enough.
    pub(super) fn due(&self, interval: Duration) -> Vec<Uuid> {
        self.strategies
            .iter()
            .filter(|(_, cached)| {
                cached
                    .dirty_since
                    .is_some_and(|since| waited(since) >= interval)
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// How long until something held only in memory has waited `interval`, if anything
    /// is held: unsaved reconstructible state, or a step note.
    pub(super) fn next_flush_in(&self, interval: Duration) -> Option<Duration> {
        let state = self
            .strategies
            .values()
            .filter_map(|cached| cached.dirty_since)
            .map(|since| interval.saturating_sub(waited(since)));
        let notes = self
            .notes
            .values()
            .filter_map(|notes| notes.first())
            .map(|note| interval.saturating_sub(waited(note.created_at)));
        // A short floor: a failed flush is retried, not spun on.
        state
            .chain(notes)
            .min()
            .map(|wait| wait.max(Duration::from_millis(200)))
    }

    pub(super) fn push_note(&mut self, strategy: Uuid, note: DeferredNote) {
        let notes = self.notes.entry(strategy).or_default();
        // One journal row per key, as `ON CONFLICT DO NOTHING` keeps the first.
        if notes.iter().any(|waiting| waiting.key == note.key) {
            return;
        }
        if notes.len() >= MAX_DEFERRED_NOTES {
            notes.remove(0);
            METRICS.notes_dropped.fetch_add(1, Ordering::Relaxed);
        }
        notes.push(note);
    }
}

fn same_keys<K: Ord, A, B>(left: &BTreeMap<K, A>, right: &BTreeMap<K, B>) -> bool {
    left.len() == right.len() && left.keys().eq(right.keys())
}

/// Equality that treats the numbers of an unchanged hybrid exit decision as recomputed:
/// its action, mode, the last exit and the loss grant are durable (`HybridMarket::durable_eq`).
fn inventory_hybrid_eq(before: &Inventory, after: &Inventory) -> bool {
    match (&before.hybrid, &after.hybrid) {
        (Some(old), Some(new)) if old != new => {
            if !old.durable_eq(new) {
                return false;
            }
            let mut masked = before.clone();
            masked.hybrid = Some(new.clone());
            masked == *after
        }
        _ => before == after,
    }
}

fn inventory_durable_eq(before: &Inventory, after: &Inventory) -> bool {
    match (&before.last_residual, &after.last_residual) {
        // The latest evaluation of a held position is recomputed every step. A change of
        // its decision is durable through `residual_log`.
        (Some(_), Some(latest)) => {
            let mut masked = before.clone();
            masked.last_residual = Some(latest.clone());
            inventory_hybrid_eq(&masked, after)
        }
        _ => inventory_hybrid_eq(before, after),
    }
}

/// The first field of the engine state whose durable content `after` changed, if any.
///
/// Reconstructible content, not compared here:
/// - `marks`, `quote_blocks`, `stats`, `equity`, `hold_first.stats`: recomputed or only
///   counted every step;
/// - the values (not the keys) of `last_book_ts`, `unpaired_report` and
///   `hold_first.records`;
/// - `Inventory::last_residual` of a market that already had one;
/// - the numbers of an unchanged `Inventory::hybrid` decision, and `hybrid.stats`.
///
/// `last_yes_mid` is durable: the next step of a market measures its jump and volatility
/// from it, and those set the regime, the volatility screen and the first-leg score. A
/// writer that lost its memory must measure from the mid the twin that kept it would use.
/// The book clocks (`last_book_ts`) are carried across a reload by [`StepCache`] itself
/// and saved at least every [`flush_interval`] and on shutdown.
pub(super) fn durable_change(before: &EngineState, after: &EngineState) -> Option<&'static str> {
    // Every field is named: a new one fails to compile until it is classified.
    let EngineState {
        capital: _,
        markets: _,
        orders: _,
        fills: _,
        merges: _,
        fill_keys: _,
        merge_keys: _,
        settle_keys: _,
        regime: _,
        peak_equity: _,
        max_drawdown: _,
        stats: _,
        seq: _,
        last_yes_mid: _,
        day_stamp: _,
        day_realized_base: _,
        pending_replaces: _,
        reprice_trackers: _,
        recovery_events: _,
        cancel_meta: _,
        quote_blocks: _,
        marks: _,
        residual_log: _,
        last_book_ts: _,
        replacement_candidates: _,
        liquidation_keys: _,
        account_control: _,
        no_target_since: _,
        rotation_draining: _,
        closed_markets: _,
        venue_min_order: _,
        resolved_markets: _,
        unpaired_report: _,
        equity: _,
        shared_exposure: _,
        technical_reduce_only: _,
        scoped_execution: _,
        obligation_routes: _,
        event_group_markets: _,
        event_group_holds: _,
        hold_first: _,
        hybrid: _,
        // Observations and counters of adaptive maker quoting: saved with the next write.
        maker_markets: _,
        maker_stats: _,
    } = before;
    macro_rules! durable {
        ($($field:ident),* $(,)?) => {
            $(if before.$field != after.$field {
                return Some(stringify!($field));
            })*
        };
    }
    durable!(
        capital,
        orders,
        fills,
        merges,
        fill_keys,
        merge_keys,
        settle_keys,
        regime,
        last_yes_mid,
        peak_equity,
        max_drawdown,
        seq,
        day_stamp,
        day_realized_base,
        pending_replaces,
        reprice_trackers,
        recovery_events,
        cancel_meta,
        residual_log,
        replacement_candidates,
        liquidation_keys,
        no_target_since,
        rotation_draining,
        closed_markets,
        venue_min_order,
        resolved_markets,
        obligation_routes,
        event_group_holds,
    );
    if !same_keys(&before.markets, &after.markets)
        || before
            .markets
            .values()
            .zip(after.markets.values())
            .any(|(old, new)| !inventory_durable_eq(old, new))
    {
        return Some("markets");
    }
    if !same_keys(&before.last_book_ts, &after.last_book_ts) {
        return Some("last_book_ts");
    }
    if !same_keys(&before.unpaired_report, &after.unpaired_report) {
        return Some("unpaired_report");
    }
    if !same_keys(&before.hold_first.records, &after.hold_first.records) {
        return Some("hold_first.records");
    }
    if before.hold_first.log != after.hold_first.log {
        return Some("hold_first.log");
    }
    // The loss budget spent is durable; the hybrid counters are saved with the next write.
    if before.hybrid.loss_spent_usd != after.hybrid.loss_spent_usd {
        return Some("hybrid.loss_spent_usd");
    }
    None
}

/// Process-wide persistence counters. Read by the periodic worker log and the capacity
/// probe; never written to PostgreSQL.
#[derive(Default)]
pub struct PersistenceMetrics {
    /// Market observations handed to the engine.
    pub events: AtomicU64,
    /// Engine steps run to a decision (a step repeated under the row lock counts once).
    pub steps: AtomicU64,
    /// Steps that placed, cancelled, filled or merged.
    pub trading_decisions: AtomicU64,
    /// Steps that changed no durable state.
    pub noop_steps: AtomicU64,
    /// Steps that needed no transaction.
    pub transactions_skipped: AtomicU64,
    /// Steps that changed durable state.
    pub durable_changes: AtomicU64,
    /// Transactions opened only because reconstructible state had waited long enough.
    pub flushes: AtomicU64,
    pub transactions_committed: AtomicU64,
    pub transactions_failed: AtomicU64,
    /// The row changed under the cache: the state was read again from PostgreSQL.
    pub reloads: AtomicU64,
    pub parts_written: AtomicU64,
    pub parts_unchanged: AtomicU64,
    pub parts_removed: AtomicU64,
    pub notes_deferred: AtomicU64,
    pub notes_written: AtomicU64,
    pub notes_dropped: AtomicU64,
}

pub static METRICS: PersistenceMetrics = PersistenceMetrics {
    events: AtomicU64::new(0),
    steps: AtomicU64::new(0),
    trading_decisions: AtomicU64::new(0),
    noop_steps: AtomicU64::new(0),
    transactions_skipped: AtomicU64::new(0),
    durable_changes: AtomicU64::new(0),
    flushes: AtomicU64::new(0),
    transactions_committed: AtomicU64::new(0),
    transactions_failed: AtomicU64::new(0),
    reloads: AtomicU64::new(0),
    parts_written: AtomicU64::new(0),
    parts_unchanged: AtomicU64::new(0),
    parts_removed: AtomicU64::new(0),
    notes_deferred: AtomicU64::new(0),
    notes_written: AtomicU64::new(0),
    notes_dropped: AtomicU64::new(0),
};

static DURABLE_REASONS: std::sync::Mutex<BTreeMap<&'static str, u64>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Why a step needed its transaction (the first durable field it changed, or the cause).
pub(super) fn note_reason(reason: &'static str) {
    if let Ok(mut reasons) = DURABLE_REASONS.lock() {
        *reasons.entry(reason).or_default() += 1;
    }
}

pub(super) fn add(counter: &AtomicU64, value: usize) {
    counter.fetch_add(value as u64, Ordering::Relaxed);
}

/// A snapshot of the counters, for logs and the capacity probe.
pub fn metrics_snapshot() -> Value {
    let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    let reasons = DURABLE_REASONS
        .lock()
        .map(|reasons| reasons.clone())
        .unwrap_or_default();
    serde_json::json!({
        "events": read(&METRICS.events),
        "steps": read(&METRICS.steps),
        "trading_decisions": read(&METRICS.trading_decisions),
        "noop_steps": read(&METRICS.noop_steps),
        "transactions_skipped": read(&METRICS.transactions_skipped),
        "durable_changes": read(&METRICS.durable_changes),
        "flushes": read(&METRICS.flushes),
        "transactions_committed": read(&METRICS.transactions_committed),
        "transactions_failed": read(&METRICS.transactions_failed),
        "reloads": read(&METRICS.reloads),
        "parts_written": read(&METRICS.parts_written),
        "parts_unchanged": read(&METRICS.parts_unchanged),
        "parts_removed": read(&METRICS.parts_removed),
        "notes_deferred": read(&METRICS.notes_deferred),
        "notes_written": read(&METRICS.notes_written),
        "notes_dropped": read(&METRICS.notes_dropped),
        "transaction_reasons": reasons,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdsm::analytics::MarketMark;
    use rust_decimal::Decimal;

    fn state() -> EngineState {
        let mut state = EngineState::new(Decimal::from(10_000));
        state
            .markets
            .insert("0xa".into(), Inventory::new("0xa", "A", "group"));
        state.last_book_ts.insert("0xa".into(), 100);
        state.last_yes_mid.insert("0xa".into(), Decimal::new(40, 2));
        state
    }

    #[test]
    fn recomputed_values_are_not_a_durable_change() {
        let before = state();
        let mut after = before.clone();
        after.last_book_ts.insert("0xa".into(), 101);
        after.marks.insert(
            "0xa".into(),
            MarketMark {
                ts: 101,
                ..Default::default()
            },
        );
        *after
            .stats
            .refusals
            .entry("pair_economics".into())
            .or_default() += 1;
        after.equity.samples += 1;
        after.hold_first.stats = Default::default();
        assert_eq!(durable_change(&before, &after), None);
    }

    #[test]
    fn maker_observations_wait_for_the_next_save_and_position_flags_are_durable() {
        use crate::gdsm::maker_quote::{EntryPlan, MakerMarket, Waiting};
        let before = state();
        let mut after = before.clone();
        after.maker_markets.insert(
            "0xa".into(),
            MakerMarket {
                mid_yes: 0.41,
                mid_ts: 101,
                pause_until: Some(500),
                ..Default::default()
            },
        );
        after.maker_stats.buy_standard += 1;
        after.maker_stats.adverse_pauses += 1;
        assert_eq!(durable_change(&before, &after), None);
        // The plan of the first purchase decides what may be bought: durable.
        let mut planned = before.clone();
        planned.markets.get_mut("0xa").unwrap().entry = Some(EntryPlan {
            leg: crate::gdsm::Leg::Yes,
            shares: Decimal::from(100),
            limit: Decimal::new(40, 2),
            ts: 5,
        });
        assert!(durable_change(&before, &planned).is_some());
        // Whether a position holds a market slot decides what may be opened: durable.
        let mut waiting = before.clone();
        waiting.markets.get_mut("0xa").unwrap().waiting = Some(Waiting {
            hold_since: Some(5),
            since: Some(9),
        });
        assert!(durable_change(&before, &waiting).is_some());
    }

    #[test]
    fn money_orders_and_timers_are_durable() {
        let before = state();
        let cases: Vec<(&str, Box<dyn Fn(&mut EngineState)>)> = vec![
            ("capital", Box::new(|s| s.capital.available -= Decimal::ONE)),
            ("seq", Box::new(|s| s.seq += 1)),
            ("peak_equity", Box::new(|s| s.peak_equity += Decimal::ONE)),
            ("max_drawdown", Box::new(|s| s.max_drawdown += Decimal::ONE)),
            (
                "fill_keys",
                Box::new(|s| drop(s.fill_keys.insert("k".into()))),
            ),
            (
                "no_target_since",
                Box::new(|s| drop(s.no_target_since.insert("ord-1".into(), 5))),
            ),
            (
                "closed_markets",
                Box::new(|s| drop(s.closed_markets.insert("0xa".into(), 5))),
            ),
            (
                "rotation_draining",
                Box::new(|s| drop(s.rotation_draining.insert("0xa".into(), 5))),
            ),
            (
                "event_group_holds",
                Box::new(|s| drop(s.event_group_holds.insert("group".into(), 5))),
            ),
            (
                "recovery_events",
                Box::new(|s| s.recovery_events.push("x".into())),
            ),
            (
                "markets",
                Box::new(|s| s.markets.get_mut("0xa").unwrap().yes_shares += Decimal::ONE),
            ),
            ("markets", Box::new(|s| drop(s.markets.remove("0xa")))),
            (
                "last_book_ts",
                Box::new(|s| drop(s.last_book_ts.insert("0xb".into(), 1))),
            ),
            (
                "last_yes_mid",
                Box::new(|s| drop(s.last_yes_mid.remove("0xa"))),
            ),
            // The next jump and volatility are measured from it.
            (
                "last_yes_mid",
                Box::new(|s| drop(s.last_yes_mid.insert("0xa".into(), Decimal::new(41, 2)))),
            ),
        ];
        for (field, change) in cases {
            let mut after = before.clone();
            change(&mut after);
            assert_eq!(durable_change(&before, &after), Some(field), "{field}");
        }
    }

    #[test]
    fn a_reload_keeps_the_newest_book_clock_of_every_tracked_market() {
        let id = Uuid::nil();
        let mut cache = StepCache::default();
        let mut held = state();
        held.last_book_ts.insert("0xa".into(), 130);
        held.last_book_ts.insert("0xgone".into(), 125);
        cache.note_clocks(id, &held);
        // The row read again: an older clock, a newer one, and no entry for a market the
        // other writer removed.
        let mut row = state();
        row.last_book_ts.insert("0xa".into(), 110);
        row.last_book_ts.insert("0xb".into(), 140);
        cache.restore_clocks(id, &mut row);
        assert_eq!(row.last_book_ts["0xa"], 130);
        assert_eq!(row.last_book_ts["0xb"], 140);
        assert!(!row.last_book_ts.contains_key("0xgone"));
        // Another strategy is not touched.
        let mut other = state();
        cache.restore_clocks(Uuid::from_u128(1), &mut other);
        assert_eq!(other.last_book_ts["0xa"], 100);
    }

    #[test]
    fn flush_interval_is_bounded() {
        assert!(flush_interval() >= Duration::from_secs(1));
        assert!(flush_interval() <= Duration::from_secs(60));
    }
}
