//! Database tests of the event writer's persistence (2026-12-17): the in-memory step
//! cache, per-market state rows, crash recovery, and the 0081 migration and its rollback.
//!
//! They need a disposable, passwordless PostgreSQL on 127.0.0.1:5558 and run one at a
//! time (`--ignored --test-threads=1`): the step clock and two environment switches are
//! process-wide.

use super::*;
use crate::gdsm::event_books::SharedBooks;
use crate::gdsm::fixtures::{book, rich_snap};
use crate::gdsm::{Aggressor, CreateGdsm, Leg, Print};
use chrono::TimeZone;
use std::str::FromStr;

const DB: &str = "postgres://pommarket@127.0.0.1:5558/pommarket_test";
const FOLD: &str = "SELECT gdsm_fold_state_parts($1)";

/// Deterministic generator (SplitMix64): the same seed gives the same scenario.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

fn cents(value: i64) -> String {
    format!("{}.{:02}", value / 100, value % 100)
}

fn listed(snap: &MarketSnap) -> ListedMarket {
    ListedMarket {
        condition_id: snap.condition_id.clone(),
        event_group: snap.event_group.clone(),
        title: snap.title.clone(),
        yes_token: snap.yes_token.clone(),
        no_token: snap.no_token.clone(),
        end_ts: snap.end_ts,
        tags: snap.tags.clone(),
        neg_risk: false,
        closed: false,
    }
}

/// One market of the scripted venue: a YES bid in cents; NO mirrors it.
#[derive(Clone)]
struct Venue {
    id: String,
    group: String,
    yes_bid: i64,
    end_ts: i64,
}

impl Venue {
    fn snap(&self, now: i64) -> MarketSnap {
        let mut snap = rich_snap(now);
        snap.condition_id.clone_from(&self.id);
        snap.event_group.clone_from(&self.group);
        snap.title = format!("Market {}", self.id);
        snap.yes_token = format!("{}-yes", self.id);
        snap.no_token = format!("{}-no", self.id);
        snap.yes = book(&cents(self.yes_bid), "800", &cents(self.yes_bid + 3), "800");
        let no_bid = 92 - self.yes_bid;
        snap.no = book(&cents(no_bid), "800", &cents(no_bid + 3), "800");
        snap.jump = Decimal::ZERO;
        snap.volatility = Decimal::ZERO;
        snap.trades.clear();
        snap.end_ts = self.end_ts;
        snap.book_ts = now;
        snap
    }
}

/// One step of a scenario: the observations handed to the writer at `now`.
#[derive(Clone)]
struct Step {
    now: i64,
    snaps: Vec<MarketSnap>,
}

/// A scripted session with real trading: moving books, sells that fill resting bids on
/// both legs (so pairs complete and merge), jumps that cancel, stale and out-of-order
/// books, and prints delivered twice.
fn scenario(seed: u64, markets: usize, steps: usize, start: i64) -> (Vec<Venue>, Vec<Step>) {
    let mut rng = Rng(seed);
    let mut venues: Vec<Venue> = (0..markets)
        .map(|index| Venue {
            id: format!("0x{:064x}", 0xA000 + index as u64),
            group: format!("group-{}", index / 2),
            yes_bid: 38 + (index as i64 % 5),
            end_ts: start + 30 * 86_400,
        })
        .collect();
    let mut now = start;
    let mut script = Vec::with_capacity(steps);
    let mut earlier_prints: Vec<(usize, Print)> = Vec::new();
    // The first step shows every market, so every market gets its first quote.
    script.push(Step {
        now,
        snaps: venues.iter().map(|venue| venue.snap(now)).collect(),
    });
    for index in 1..steps {
        now += 1 + rng.below(3) as i64;
        let mut snaps = Vec::new();
        let batch = 1 + rng.below(3) as usize;
        let mut chosen = BTreeSet::new();
        while chosen.len() < batch.min(markets) {
            chosen.insert(rng.below(markets as u64) as usize);
        }
        for market in chosen {
            let venue = &mut venues[market];
            if index % 37 == 0 {
                // An event jump: far more than `event_jump`.
                venue.yes_bid = (venue.yes_bid + 7).min(60);
            } else if rng.chance(35) {
                venue.yes_bid = (venue.yes_bid + rng.below(3) as i64 - 1).clamp(30, 60);
            }
            let mut snap = venue.snap(now);
            if rng.chance(45) {
                let leg = if rng.chance(50) { Leg::Yes } else { Leg::No };
                let bid = match leg {
                    Leg::Yes => venue.yes_bid,
                    Leg::No => 92 - venue.yes_bid,
                };
                // At or through the resting bid of a few seconds ago.
                let price = bid - rng.below(3) as i64;
                let print = Print {
                    id: format!("print-{index}-{market}"),
                    leg,
                    price: Decimal::from_str(&cents(price)).unwrap(),
                    size: Decimal::from(5 + rng.below(60)),
                    ts: now - 1,
                    aggressor: Aggressor::Sell,
                };
                earlier_prints.push((market, print.clone()));
                snap.trades.push(print);
            }
            if rng.chance(6) {
                // The tape delivers an old print again.
                if let Some((_, print)) = earlier_prints
                    .iter()
                    .rev()
                    .find(|(owner, _)| *owner == market)
                {
                    if !snap.trades.iter().any(|known| known.id == print.id) {
                        snap.trades.insert(0, print.clone());
                    }
                }
            }
            if rng.chance(4) {
                // A stale book: older than `book_stale_secs`, not confirmed.
                snap.book_ts = now - 600;
            } else if rng.chance(4) {
                // An out-of-order response: an older book than the one acted on.
                snap.book_ts = now - 30;
            }
            snaps.push(snap);
        }
        script.push(Step { now, snaps });
    }
    (venues, script)
}

struct Fixture {
    owner: Uuid,
    id: Uuid,
}

async fn fixture(pool: &PgPool, name: &str, venues: &[Venue], start: i64) -> Fixture {
    fixture_with(pool, name, venues, start, crate::gdsm::paper_10k()).await
}

async fn fixture_with(
    pool: &PgPool,
    name: &str,
    venues: &[Venue],
    start: i64,
    config: GdsmConfig,
) -> Fixture {
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
         VALUES ($1, $2, 'x', 'user', 'active', now()) RETURNING id",
    )
    .bind(format!("{}@example.invalid", Uuid::new_v4()))
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap();
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1, $2, 'paper_trading', 'paper', 'connected') RETURNING id",
    )
    .bind(owner)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap();
    let id = create_strategy(
        pool,
        owner,
        CreateGdsm {
            trading_account_id: account,
            name: name.into(),
            quote_mode: QuoteMode::Hybrid,
            sim_mode: SimMode::Conservative,
            bankroll_usd: Decimal::from(10_000),
            config: Some(config),
        },
    )
    .await
    .unwrap();
    for venue in venues {
        add_market(pool, owner, id, listed(&venue.snap(start)))
            .await
            .unwrap();
    }
    set_status(pool, owner, id, true).await.unwrap();
    Fixture { owner, id }
}

fn pin(now: i64) {
    test_clock::set(Some(Utc.timestamp_opt(now, 0).unwrap()));
}

/// One writer call, as the event runtime makes it. Every observation is a safety one,
/// so a stale book cancels at once.
async fn deliver(
    pool: &PgPool,
    id: Uuid,
    step: &Step,
    cache: &mut StepCache,
) -> Result<AppliedEvents, String> {
    pin(step.now);
    let tapes = step
        .snaps
        .iter()
        .map(|snap| (snap.condition_id.clone(), step.now))
        .collect();
    apply_live_market_events(
        pool,
        id,
        &step.snaps,
        &tapes,
        &SharedBooks::default(),
        &BTreeSet::new(),
        &step
            .snaps
            .iter()
            .map(|snap| snap.condition_id.clone())
            .collect(),
        false,
        cache,
    )
    .await
}

/// The writer as it was before the cache: one transaction per call, one whole document.
async fn deliver_per_event(pool: &PgPool, id: Uuid, step: &Step) -> Result<AppliedEvents, String> {
    std::env::set_var("GDSM_STATE_PARTS", "off");
    let result = deliver(pool, id, step, &mut StepCache::default()).await;
    std::env::remove_var("GDSM_STATE_PARTS");
    result
}

/// The whole state as any reader gets it: archived history and per-market rows included.
async fn whole(pool: &PgPool, id: Uuid) -> Persisted {
    sqlx::query_scalar::<_, sqlx::types::Json<Persisted>>(
        "SELECT gdsm_read_engine(id, gdsm_state_doc(id, engine_state)) FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
    .0
}

type Money = (Decimal, Decimal, Decimal, Decimal, Decimal, Decimal);

async fn money(pool: &PgPool, id: Uuid) -> Money {
    sqlx::query_as(
        "SELECT available_cash_usd, reserved_cash_usd, invested_capital_usd, realized_pnl_usd,
                peak_equity_usd, max_drawdown_usd FROM gdsm_strategies WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn revision(pool: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT state_rev FROM gdsm_strategies WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Journal and history of a strategy with its id taken out of the keys.
async fn ledger(
    pool: &PgPool,
    id: Uuid,
) -> (Vec<(String, String, Value)>, Vec<(String, String, Value)>) {
    let strip = |rows: Vec<(String, String, Value)>| {
        rows.into_iter()
            .map(|(kind, key, payload)| (kind, key.replace(&id.to_string(), "<id>"), payload))
            .collect::<Vec<_>>()
    };
    let journal = sqlx::query_as(
        "SELECT kind, idempotency_key, payload FROM gdsm_journal WHERE strategy_id = $1
         ORDER BY kind, idempotency_key",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let history = sqlx::query_as(
        "SELECT kind, key, payload FROM gdsm_engine_history WHERE strategy_id = $1 ORDER BY kind, key",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    (strip(journal), strip(history))
}

fn same_report(left: &StepReport, right: &StepReport, at: usize) {
    assert_eq!(left.placed, right.placed, "placed at step {at}");
    assert_eq!(left.cancelled, right.cancelled, "cancelled at step {at}");
    assert_eq!(left.new_fills, right.new_fills, "fills at step {at}");
    assert_eq!(left.new_merges, right.new_merges, "merges at step {at}");
    assert_eq!(
        left.order_events, right.order_events,
        "order events at step {at}"
    );
    assert_eq!(left.notes, right.notes, "notes at step {at}");
    assert_eq!(left.regime, right.regime, "regime at step {at}");
}

/// [`same_report`] for a writer that lost its memory: the book clock it read back from
/// PostgreSQL may be the one of the last flush, and a note that quotes it differs in
/// that number only.
fn same_decisions(left: &StepReport, right: &StepReport, at: usize) {
    fn without_clock(notes: &[String]) -> Vec<String> {
        notes
            .iter()
            .map(|note| match note.split_once("last_book_ts=") {
                Some((head, tail)) => {
                    format!(
                        "{head}last_book_ts={}",
                        tail.trim_start_matches(|c: char| c.is_ascii_digit())
                    )
                }
                None => note.clone(),
            })
            .collect()
    }
    let (mut left, mut right) = (left.clone(), right.clone());
    left.notes = without_clock(&left.notes);
    right.notes = without_clock(&right.notes);
    same_report(&left, &right, at);
}

/// Both strategies hold the same state, money and ledger. `flushed` saves what the
/// cached writer still holds only in memory first.
async fn assert_same_strategy(pool: &PgPool, reference: Uuid, candidate: Uuid, at: &str) {
    let left = whole(pool, reference).await;
    let right = whole(pool, candidate).await;
    assert!(
        left.engine.capital.identity_ok(),
        "cash identity of the reference {at}"
    );
    assert!(
        right.engine.capital.identity_ok(),
        "cash identity of the candidate {at}"
    );
    assert_eq!(left.universe, right.universe, "universe {at}");
    if left.engine != right.engine {
        let (a, b) = (json!(left.engine), json!(right.engine));
        let differing = a
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, value)| b.get(key.as_str()) != Some(value))
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        panic!("engine state differs {at} in {differing:?}");
    }
    assert_eq!(
        money(pool, reference).await,
        money(pool, candidate).await,
        "money {at}"
    );
    assert_eq!(
        ledger(pool, reference).await,
        ledger(pool, candidate).await,
        "ledger {at}"
    );
}

async fn part_versions(pool: &PgPool, id: Uuid) -> BTreeMap<String, String> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT part_key, xmin::text || ':' || ctid::text FROM gdsm_strategy_state_parts
         WHERE strategy_id = $1",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

async fn next_xid(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT pg_snapshot_xmax(pg_current_snapshot())::text::bigint")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn connect() -> PgPool {
    crate::db::migrate(DB).await.unwrap();
    crate::db::connect(DB).await.unwrap()
}

/// The same scripted session through the writer as it was (one transaction and one whole
/// document per call) and through the cached writer with per-market rows. Every report
/// and, at every checkpoint, the whole state, the money and the ledger must be equal.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn cached_writer_trades_exactly_like_one_transaction_per_event() {
    let pool = connect().await;
    let start = Utc::now().timestamp();
    let (venues, script) = scenario(20_261_217, 8, 420, start);
    pin(start);
    let reference = fixture(&pool, "Per-event reference", &venues, start).await;
    let candidate = fixture(&pool, "Cached writer", &venues, start).await;
    let mut cache = StepCache::default();
    let mut totals = (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut in_memory = 0usize;
    for (at, step) in script.iter().enumerate() {
        let expected = deliver_per_event(&pool, reference.id, step).await.unwrap();
        let before = revision(&pool, candidate.id).await;
        let actual = deliver(&pool, candidate.id, step, &mut cache)
            .await
            .unwrap();
        if revision(&pool, candidate.id).await == before {
            in_memory += 1;
        }
        same_report(&expected.report, &actual.report, at);
        assert_eq!(expected.deferred, actual.deferred, "deferred at step {at}");
        totals.0 += expected.report.placed.len();
        totals.1 += expected.report.cancelled.len();
        totals.2 += expected.report.new_fills.len();
        totals.3 += expected.report.new_merges.len();
        totals.4 += usize::from(!expected.deferred.is_empty());
        if at % 60 == 59 || at + 1 == script.len() {
            assert!(flush_step_cache(&pool, &mut cache, true).await);
            assert_same_strategy(
                &pool,
                reference.id,
                candidate.id,
                &format!("after step {at}"),
            )
            .await;
        }
    }
    let (placed, cancelled, fills, merges, deferred) = totals;
    eprintln!(
        "scenario: {} steps, placed {placed}, cancelled {cancelled}, fills {fills}, merges {merges}, \
         held back {deferred}; {in_memory} steps without a transaction; revisions {} vs {}",
        script.len(),
        revision(&pool, reference.id).await,
        revision(&pool, candidate.id).await,
    );
    // The session has to exercise real trading, or the comparison proves nothing.
    assert!(
        placed > 20 && cancelled > 5 && fills > 20 && merges > 2,
        "scenario too quiet"
    );
    assert!(deferred > 0, "no observation was held back");
    assert!(in_memory > 0, "no step was kept in memory");
    // The reference wrote one whole document per call; the candidate is split.
    let (reference_split, candidate_split): (bool, bool) = sqlx::query_as(
        "SELECT (SELECT engine_state ? 'parts_version' FROM gdsm_strategies WHERE id = $1),
                (SELECT engine_state ? 'parts_version' FROM gdsm_strategies WHERE id = $2)",
    )
    .bind(reference.id)
    .bind(candidate.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!reference_split && candidate_split);
    test_clock::set(None);
}

/// The hybrid exit through the real writer: exit asks, second legs on the remaining
/// shares, sales and merges. The cached writer with per-market rows must trade exactly
/// like one transaction per event, which reloads the whole state from the row before
/// every step, so every decision, grant-free ask and fill also survives a reload.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn the_hybrid_exit_trades_the_same_through_the_cached_writer() {
    let pool = connect().await;
    let start = Utc::now().timestamp();
    let (venues, mut script) = scenario(20_261_218, 8, 420, start);
    // Buyers lift the asks from time to time, so exit asks fill.
    let mut rng = Rng(77);
    for (index, step) in script.iter_mut().enumerate() {
        for snap in step.snaps.iter_mut() {
            if !rng.chance(40) {
                continue;
            }
            let leg = if rng.chance(50) { Leg::Yes } else { Leg::No };
            let ask = match leg {
                Leg::Yes => snap.yes.best_ask().unwrap().price,
                Leg::No => snap.no.best_ask().unwrap().price,
            };
            snap.trades.push(Print {
                id: format!("lift-{index}-{}", snap.condition_id),
                leg,
                price: ask + Decimal::new(rng.below(3) as i64, 2),
                size: Decimal::from(5 + rng.below(60)),
                ts: step.now - 1,
                aggressor: Aggressor::Buy,
            });
        }
    }
    let mut config = crate::gdsm::paper_10k();
    // The session lasts minutes: without the late-print grace a withdrawn order frees
    // its shares in time for the other route to use them.
    config.late_print_grace_secs = 0;
    config.hybrid_exit = (crate::gdsm::hybrid_exit::HybridExitConfig {
        sell_fraction: Decimal::new(5, 1),
        // The scripted books make the second leg much cheaper than an ask; the edge
        // sends half of every position to the ask so both routes are exercised.
        merge_preference_edge: Decimal::new(20, 2),
        ..Default::default()
    });
    pin(start);
    let reference = fixture_with(&pool, "Hybrid per-event", &venues, start, config.clone()).await;
    let candidate = fixture_with(&pool, "Hybrid cached", &venues, start, config).await;
    let mut cache = StepCache::default();
    let mut in_memory = 0usize;
    let (mut placed, mut fills, mut merges) = (0usize, 0usize, 0usize);
    for (at, step) in script.iter().enumerate() {
        let expected = deliver_per_event(&pool, reference.id, step).await.unwrap();
        let before = revision(&pool, candidate.id).await;
        let actual = deliver(&pool, candidate.id, step, &mut cache)
            .await
            .unwrap();
        if revision(&pool, candidate.id).await == before {
            in_memory += 1;
        }
        same_report(&expected.report, &actual.report, at);
        placed += expected.report.placed.len();
        fills += expected.report.new_fills.len();
        merges += expected.report.new_merges.len();
        if at == 200 {
            // A restart of the writer: its memory is gone, the rows are the state.
            assert!(flush_step_cache(&pool, &mut cache, true).await);
            cache = StepCache::default();
        }
        if at % 60 == 59 || at + 1 == script.len() {
            assert!(flush_step_cache(&pool, &mut cache, true).await);
            assert_same_strategy(
                &pool,
                reference.id,
                candidate.id,
                &format!("hybrid, after step {at}"),
            )
            .await;
        }
    }
    let state = whole(&pool, candidate.id).await.engine;
    let stats = &state.hybrid.stats;
    eprintln!(
        "hybrid scenario: placed {placed}, fills {fills}, merges {merges}, exit asks {}, \
         exit sales {} ({} shares, pnl {}), {in_memory} steps without a transaction",
        stats.asks_placed, stats.profit_sell_fills, stats.profit_sell_shares, stats.profit_sell_pnl,
    );
    assert!(stats.asks_placed > 5, "no exit ask was placed");
    assert!(stats.profit_sell_fills > 3, "no exit ask was filled");
    assert!(stats.profit_sell_pnl > Decimal::ZERO);
    assert!(merges > 2, "no pair was merged");
    assert!(in_memory > 0, "no step was kept in memory");
    assert_eq!(state.hybrid.loss_spent_usd, Decimal::ZERO);
    assert!(state.capital.identity_ok());
    // No ask and bid claim the same share, and no market holds both legs in excess.
    for (id, inv) in &state.markets {
        for leg in [Leg::Yes, Leg::No] {
            let asks = crate::gdsm::hybrid_exit::sell_claims(&state, id, leg);
            let bids = crate::gdsm::hybrid_exit::buy_claims(&state, id, leg.other());
            assert!(
                asks <= Decimal::ZERO || asks + bids <= inv.unpaired(leg),
                "{id} {leg:?}: asks {asks} + bids {bids} over unpaired {}",
                inv.unpaired(leg)
            );
        }
    }
    test_clock::set(None);
}

async fn wal_position(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT (pg_current_wal_lsn() - '0/0'::pg_lsn)::bigint")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Adaptive maker quoting through the real writer, every component on. The cached writer
/// with per-market rows must trade exactly like one transaction per event; the flow
/// observations, pricing decisions, pauses, waiting flags and first-purchase plans must
/// survive a save, a reload and a restart of the writer, and a quiet step must still open
/// no transaction. Also measures what the block adds to the stored rows.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn adaptive_maker_quoting_trades_the_same_through_the_cached_writer() {
    let pool = connect().await;
    let start = Utc::now().timestamp();
    let (venues, mut script) = scenario(20_261_219, 8, 420, start);
    // Two-sided flow at the touch so the fill estimator has prints on both sides.
    let mut rng = Rng(91);
    for (index, step) in script.iter_mut().enumerate() {
        for snap in step.snaps.iter_mut() {
            for leg in [Leg::Yes, Leg::No] {
                if !rng.chance(35) {
                    continue;
                }
                let book = match leg {
                    Leg::Yes => &snap.yes,
                    Leg::No => &snap.no,
                };
                let buy = rng.chance(50);
                let price = if buy {
                    book.best_ask().unwrap().price + Decimal::new(rng.below(2) as i64, 2)
                } else {
                    book.best_bid().unwrap().price
                };
                snap.trades.push(Print {
                    id: format!("flow-{index}-{}-{leg:?}", snap.condition_id),
                    leg,
                    price,
                    size: Decimal::from(5 + rng.below(60)),
                    ts: step.now - 1,
                    aggressor: if buy { Aggressor::Buy } else { Aggressor::Sell },
                });
            }
        }
    }
    let mut config = crate::gdsm::paper_10k();
    config.late_print_grace_secs = 0;
    config.hybrid_exit = (crate::gdsm::hybrid_exit::HybridExitConfig {
        sell_fraction: Decimal::new(5, 1),
        merge_preference_edge: Decimal::new(20, 2),
        ..Default::default()
    });
    config.maker_quoting = (crate::gdsm::maker_quote::MakerQuotingConfig {
        adaptive_price: true,
        inventory_skew: true,
        adverse_selection: true,
        opportunity_scoring: true,
        complete_initial_entry: true,
        waiting_max_markets: 4,
        // The session lasts minutes.
        waiting_after_secs: 60,
        flow_half_life_secs: 600,
        min_flow_samples: Decimal::from(2),
        reprice_min_age_secs: 0,
        ..Default::default()
    });
    crate::gdsm::maker_quote::validate(&config).unwrap();
    pin(start);
    let plain = {
        let mut c = config.clone();
        c.maker_quoting = crate::gdsm::maker_quote::MakerQuotingConfig::mechanics();
        c
    };
    let reference = fixture_with(&pool, "Maker per-event", &venues, start, config.clone()).await;
    let candidate = fixture_with(&pool, "Maker cached", &venues, start, config).await;
    let baseline = fixture_with(&pool, "Maker off cached", &venues, start, plain).await;
    let mut cache = StepCache::default();
    let mut baseline_cache = StepCache::default();
    let (mut in_memory, mut baseline_in_memory) = (0usize, 0usize);
    // Write-ahead log written while each strategy's steps were delivered (the server is
    // disposable and serves only this test, so the difference is the step's own writes).
    let (mut wal_with, mut wal_without) = (0i64, 0i64);
    let (mut placed, mut fills, mut merges) = (0usize, 0usize, 0usize);
    for (at, step) in script.iter().enumerate() {
        let expected = deliver_per_event(&pool, reference.id, step).await.unwrap();
        let before = revision(&pool, candidate.id).await;
        let lsn = wal_position(&pool).await;
        let actual = deliver(&pool, candidate.id, step, &mut cache)
            .await
            .unwrap();
        wal_with += wal_position(&pool).await - lsn;
        if revision(&pool, candidate.id).await == before {
            in_memory += 1;
        }
        let before = revision(&pool, baseline.id).await;
        let lsn = wal_position(&pool).await;
        deliver(&pool, baseline.id, step, &mut baseline_cache)
            .await
            .unwrap();
        wal_without += wal_position(&pool).await - lsn;
        if revision(&pool, baseline.id).await == before {
            baseline_in_memory += 1;
        }
        same_report(&expected.report, &actual.report, at);
        placed += expected.report.placed.len();
        fills += expected.report.new_fills.len();
        merges += expected.report.new_merges.len();
        if at == 200 {
            // A restart of the writer: its memory is gone, the rows are the state.
            assert!(flush_step_cache(&pool, &mut cache, true).await);
            cache = StepCache::default();
        }
        if at % 60 == 59 || at + 1 == script.len() {
            assert!(flush_step_cache(&pool, &mut cache, true).await);
            flush_step_cache(&pool, &mut baseline_cache, true).await;
            assert_same_strategy(
                &pool,
                reference.id,
                candidate.id,
                &format!("maker quoting, after step {at}"),
            )
            .await;
        }
    }
    let state = whole(&pool, candidate.id).await.engine;
    let off = whole(&pool, baseline.id).await.engine;
    let stats = &state.maker_stats;
    // What the block costs in stored bytes: the observed rows of the two strategies.
    let observed_bytes = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(SUM(octet_length(payload::text)), 0)::bigint
                 FROM gdsm_strategy_state_parts WHERE strategy_id = $1 AND part_key LIKE 'o:%'",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (with_block, without_block) = (
        observed_bytes(candidate.id).await,
        observed_bytes(baseline.id).await,
    );
    eprintln!(
        "maker scenario: placed {placed}, fills {fills}, merges {merges}; bids standard {} \
         adaptive {} uncertain {}; asks standard {} adaptive {}; pauses {} cancels {} smaller {} \
         completions {} waiting {}; steps without a transaction {in_memory} of {} \
         (same session without the block: {baseline_in_memory}); observed rows {with_block} \
         bytes against {without_block} bytes for {} markets; WAL {wal_with} bytes against \
         {wal_without} bytes",
        stats.buy_standard,
        stats.buy_adaptive,
        stats.buy_uncertain,
        stats.sell_standard,
        stats.sell_adaptive,
        stats.adverse_pauses,
        stats.adverse_cancels,
        stats.size_reductions,
        stats.entry_completions,
        stats.waiting_moves,
        script.len(),
        venues.len(),
    );
    assert!(fills > 3, "the session must trade");
    assert!(!state.maker_markets.is_empty(), "no market was observed");
    // With every component off the market is still observed; nothing acts on it.
    assert_eq!(
        off.maker_stats.adverse_pauses
            + off.maker_stats.size_reductions
            + off.maker_stats.buy_adaptive,
        0,
        "a strategy with every component off acted on its observations"
    );
    assert!(
        stats.buy_standard
            + stats.buy_adaptive
            + stats.buy_uncertain
            + stats.sell_standard
            + stats.sell_adaptive
            > 0,
        "no pricing decision was recorded"
    );
    assert!(
        stats.adverse_pauses + stats.size_reductions + stats.entry_completions > 0,
        "the block never acted"
    );
    assert!(stats.fills_at_limit + stats.fills_through > 0);
    assert!(in_memory > 0, "no step was kept in memory");
    assert!(state.capital.identity_ok());
    for o in state.orders.iter().filter(|o| o.live()) {
        assert!(o.post_only, "{} is not post-only", o.id);
    }
    for (id, inv) in &state.markets {
        for leg in [Leg::Yes, Leg::No] {
            let asks = crate::gdsm::hybrid_exit::sell_claims(&state, id, leg);
            let bids = crate::gdsm::hybrid_exit::buy_claims(&state, id, leg.other());
            assert!(
                asks <= Decimal::ZERO || asks + bids <= inv.unpaired(leg),
                "{id} {leg:?}: asks {asks} + bids {bids} over unpaired {}",
                inv.unpaired(leg)
            );
        }
    }
    test_clock::set(None);
}

/// Readers that take no lock (the API, the router of the event runtime, the selection
/// worker) run while the writer saves. Every read must be the core and the market rows
/// of one committed save: never an error, never a mix of two saves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn readers_without_a_lock_always_see_one_committed_save() {
    let pool = connect().await;
    let start = Utc::now().timestamp();
    let (venues, script) = scenario(909, 8, 300, start);
    pin(start);
    let strategy = fixture(&pool, "Read while written", &venues, start).await;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (pool, stop, id) = (pool.clone(), stop.clone(), strategy.id);
            tokio::spawn(async move {
                let mut reads = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let state = sqlx::query_scalar::<_, sqlx::types::Json<Persisted>>(
                        "SELECT gdsm_state_doc(id, engine_state) FROM gdsm_strategies WHERE id = $1",
                    )
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .map_err(|error| error.to_string())?
                    .0;
                    if !state.engine.capital.identity_ok() {
                        return Err("cash identity broken in a read".to_string());
                    }
                    // Money reserved by the core equals what the orders of the market
                    // rows reserve: the two halves belong to the same save.
                    let reserved: Decimal = state
                        .engine
                        .orders
                        .iter()
                        .map(|order| order.reserved_usd)
                        .sum();
                    if reserved != state.engine.capital.reserved {
                        return Err(format!(
                            "orders reserve {reserved}, capital says {}",
                            state.engine.capital.reserved
                        ));
                    }
                    reads += 1;
                }
                Ok(reads)
            })
        })
        .collect();
    let mut cache = StepCache::default();
    for step in &script {
        deliver(&pool, strategy.id, step, &mut cache).await.unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut reads = 0;
    for reader in readers {
        reads += reader.await.unwrap().expect("a reader saw a torn state");
    }
    eprintln!(
        "{reads} reads beside {} saves",
        revision(&pool, strategy.id).await
    );
    assert!(reads > 300, "the readers hardly ran: {reads}");
    test_clock::set(None);
}

/// A quiet stream: books arrive, nothing durable changes, and PostgreSQL sees no writing
/// transaction at all. The first durable change is saved in its own step.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn a_step_that_changes_nothing_durable_opens_no_transaction() {
    let pool = connect().await;
    let start = Utc::now().timestamp();
    let (venues, _) = scenario(1, 4, 1, start);
    pin(start);
    // The 40 quiet seconds below stay inside one flush interval.
    std::env::set_var("GDSM_STATE_FLUSH_SECS", "60");
    let strategy = fixture(&pool, "Quiet stream", &venues, start).await;
    let mut cache = StepCache::default();
    let all = |now: i64| Step {
        now,
        snaps: venues.iter().map(|venue| venue.snap(now)).collect(),
    };
    // The first call reads the row and places the first quotes.
    let first = deliver(&pool, strategy.id, &all(start - 3), &mut cache)
        .await
        .unwrap();
    assert!(first.report.placed.len() >= venues.len());
    // The steps right after a placement still settle durable per-market fields.
    for settle in [2, 1, 0] {
        deliver(&pool, strategy.id, &all(start - settle), &mut cache)
            .await
            .unwrap();
    }
    let saved_rev = revision(&pool, strategy.id).await;
    let saved = whole(&pool, strategy.id).await;
    let xid = next_xid(&pool).await;
    for tick in 1..=40 {
        let outcome = deliver(&pool, strategy.id, &all(start + tick), &mut cache)
            .await
            .unwrap();
        assert!(outcome.report.placed.is_empty() && outcome.report.cancelled.is_empty());
        assert_eq!(
            revision(&pool, strategy.id).await,
            saved_rev,
            "tick {tick} saved: {} {:?}",
            step_cache::metrics_snapshot(),
            outcome.report.notes
        );
    }
    assert_eq!(
        next_xid(&pool).await,
        xid,
        "a quiet step wrote to PostgreSQL"
    );
    assert_eq!(revision(&pool, strategy.id).await, saved_rev);
    // The durable state in PostgreSQL is the state of the last durable change; the
    // book clocks moved only in memory.
    let stored = whole(&pool, strategy.id).await;
    assert_eq!(stored.engine.orders, saved.engine.orders);
    assert_eq!(stored.engine.capital, saved.engine.capital);
    assert_eq!(stored.engine.last_book_ts, saved.engine.last_book_ts);
    let held = &cache.strategies[&strategy.id];
    assert_eq!(
        held.persisted.engine.last_book_ts[&venues[0].id],
        start + 40
    );
    assert!(held.dirty_since.is_some());

    // A sell through the resting YES bid of one market: a fill, saved at once.
    let mut filled = all(start + 41);
    filled.snaps.truncate(1);
    filled.snaps[0].trades = vec![Print {
        id: "quiet-fill".into(),
        leg: Leg::Yes,
        price: Decimal::from_str("0.30").unwrap(),
        size: Decimal::from(10),
        ts: start + 40,
        aggressor: Aggressor::Sell,
    }];
    let before = part_versions(&pool, strategy.id).await;
    let outcome = deliver(&pool, strategy.id, &filled, &mut cache)
        .await
        .unwrap();
    assert_eq!(outcome.report.new_fills.len(), 1);
    assert_eq!(revision(&pool, strategy.id).await, saved_rev + 1);
    let stored = whole(&pool, strategy.id).await;
    assert_eq!(stored.engine.fills.len(), 1);
    assert!(stored.engine.capital.identity_ok());
    // Two rows per market: its state and, apart, what the engine observed of it. The
    // fill rewrote the state row of its own market and of no other; the small observed
    // rows carry the book clocks that had moved in memory since the last save.
    assert_eq!(before.len(), venues.len() * 2);
    let after = part_versions(&pool, strategy.id).await;
    let changed: Vec<&str> = after
        .iter()
        .filter(|(key, version)| before.get(*key) != Some(version))
        .map(|(key, _)| key.as_str())
        .collect();
    let own = state_parts::part_key(&venues[0].id);
    let own_seen = state_parts::observed_key(&venues[0].id);
    let market_rows = |changed: &[&str]| -> Vec<String> {
        changed
            .iter()
            .filter(|key| key.starts_with("m:"))
            .map(|key| key.to_string())
            .collect()
    };
    assert_eq!(market_rows(&changed), vec![own.clone()]);
    assert_eq!(changed.len(), 1 + venues.len());
    assert_eq!(stored.engine.last_book_ts[&venues[3].id], start + 40);
    assert!(cache.strategies[&strategy.id].dirty_since.is_none());

    // More quiet books of every market, in memory only.
    for tick in 42..=45 {
        deliver(&pool, strategy.id, &all(start + tick), &mut cache)
            .await
            .unwrap();
    }
    assert_eq!(revision(&pool, strategy.id).await, saved_rev + 1);

    // A change in one market rewrites that market's state row and no other; the book
    // clocks of the other markets, moved in memory meanwhile, go to their small rows.
    let before = part_versions(&pool, strategy.id).await;
    let mut second = all(start + 46);
    second.snaps.truncate(1);
    second.snaps[0].trades = vec![Print {
        id: "quiet-fill-2".into(),
        leg: Leg::Yes,
        price: Decimal::from_str("0.30").unwrap(),
        size: Decimal::from(5),
        ts: start + 45,
        aggressor: Aggressor::Sell,
    }];
    let outcome = deliver(&pool, strategy.id, &second, &mut cache)
        .await
        .unwrap();
    assert_eq!(outcome.report.new_fills.len(), 1);
    let after = part_versions(&pool, strategy.id).await;
    let changed: Vec<&str> = after
        .iter()
        .filter(|(key, version)| before.get(*key) != Some(version))
        .map(|(key, _)| key.as_str())
        .collect();
    assert_eq!(market_rows(&changed), vec![own.clone()]);
    let stored = whole(&pool, strategy.id).await;
    assert_eq!(stored.engine.fills.len(), 2);
    assert!(stored.engine.capital.identity_ok());
    assert_eq!(stored.engine.last_book_ts[&venues[3].id], start + 45);
    assert!(cache.strategies[&strategy.id].dirty_since.is_none());

    // With nothing else pending, a change in one market writes the two rows of that
    // market and nothing of the other markets.
    let mut third = all(start + 47);
    third.snaps.truncate(1);
    third.snaps[0].trades = vec![Print {
        id: "quiet-fill-3".into(),
        leg: Leg::Yes,
        price: Decimal::from_str("0.30").unwrap(),
        size: Decimal::from(5),
        ts: start + 46,
        aggressor: Aggressor::Sell,
    }];
    let outcome = deliver(&pool, strategy.id, &third, &mut cache)
        .await
        .unwrap();
    assert_eq!(outcome.report.new_fills.len(), 1);
    let last = part_versions(&pool, strategy.id).await;
    let changed: Vec<&str> = last
        .iter()
        .filter(|(key, version)| after.get(*key) != Some(version))
        .map(|(key, _)| key.as_str())
        .collect();
    assert_eq!(changed, vec![own.as_str(), own_seen.as_str()]);
    assert!(whole(&pool, strategy.id).await.engine.capital.identity_ok());
    std::env::remove_var("GDSM_STATE_FLUSH_SECS");
    test_clock::set(None);
}

/// The first durable field in which two states differ, apart from the peak and the
/// drawdown of the marked equity curve. Those two are reporting figures computed from
/// the marks, and a writer that lost its memory values the markets it has not heard from
/// yet with marks up to one flush interval old.
fn durable_difference(left: &EngineState, right: &EngineState) -> Option<&'static str> {
    let mut right = right.clone();
    right.peak_equity = left.peak_equity;
    right.max_drawdown = left.max_drawdown;
    step_cache::durable_change(left, &right)
}

async fn inject_failure(pool: &PgPool, table: &str, id: Uuid) {
    sqlx::query(
        "CREATE OR REPLACE FUNCTION persistence_test_fail() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'injected persistence failure'; END $$",
    )
    .execute(pool)
    .await
    .unwrap();
    let column = if table == "gdsm_strategies" {
        "id"
    } else {
        "strategy_id"
    };
    sqlx::query(&format!(
        "CREATE TRIGGER persistence_test_fail BEFORE INSERT OR UPDATE ON {table}
         FOR EACH ROW WHEN (NEW.{column} = '{id}') EXECUTE FUNCTION persistence_test_fail()"
    ))
    .execute(pool)
    .await
    .unwrap();
}

async fn clear_failure(pool: &PgPool, table: &str) {
    sqlx::query(&format!(
        "DROP TRIGGER IF EXISTS persistence_test_fail ON {table}"
    ))
    .execute(pool)
    .await
    .unwrap();
}

/// The session of the first test with a failure at every kind of step, in every place a
/// save can fail, and with the writer killed between steps. After every recovery the
/// strategy must be where an undisturbed twin is: nothing lost, nothing applied twice.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn failures_and_restarts_lose_nothing_and_apply_nothing_twice() {
    let pool = connect().await;
    let unreachable = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(300))
        .connect_lazy("postgres://pommarket@127.0.0.1:1/pommarket_test")
        .unwrap();
    let start = Utc::now().timestamp();
    let (venues, mut script) = scenario(77, 6, 260, start);
    // A writer that lost its memory reads back book clocks that may be one flush interval
    // old, so for that long it cannot tell that a book is older than one it had seen.
    // After a real restart no response from before the restart is still on its way; here
    // the script goes on, so it must not hold such a response. Late books without a
    // restart are covered by the first test.
    for step in &mut script {
        for snap in &mut step.snaps {
            if snap.book_ts == step.now - 30 {
                snap.book_ts = step.now;
            }
        }
    }
    pin(start);
    let twin = fixture(&pool, "Undisturbed twin", &venues, start).await;
    let victim = fixture(&pool, "Disturbed writer", &venues, start).await;
    let mut twin_cache = StepCache::default();
    let mut cache = StepCache::default();
    // Where a save is made to fail, in turn: while the part rows are written, at the
    // journal, at the strategy row (the last statement before COMMIT), and with
    // PostgreSQL unreachable.
    let faults = [
        "gdsm_strategy_state_parts",
        "gdsm_journal",
        "gdsm_strategies",
        "unreachable",
    ];
    let mut injected = BTreeMap::<&str, usize>::new();
    let mut kinds = BTreeMap::<&str, usize>::new();
    let mut restarts = 0usize;
    let mut replays = 0usize;
    for (at, step) in script.iter().enumerate() {
        let expected = deliver(&pool, twin.id, step, &mut twin_cache)
            .await
            .unwrap();
        let report = &expected.report;
        let kind = if !report.new_merges.is_empty() {
            "merge"
        } else if !report.new_fills.is_empty() {
            "fill"
        } else if !report.cancelled.is_empty() {
            "cancel"
        } else if !report.placed.is_empty() {
            "place"
        } else {
            "quiet"
        };
        // Every trading step, and every fifth quiet one, fails once before it succeeds.
        if kind != "quiet" || at % 5 == 0 {
            let fault = faults[(at + kinds.get(kind).copied().unwrap_or(0)) % faults.len()];
            *kinds.entry(kind).or_default() += 1;
            let stored = (whole(&pool, victim.id).await, money(&pool, victim.id).await);
            let failed = if fault == "unreachable" {
                deliver(&unreachable, victim.id, step, &mut cache).await
            } else {
                inject_failure(&pool, fault, victim.id).await;
                let failed = deliver(&pool, victim.id, step, &mut cache).await;
                clear_failure(&pool, fault).await;
                failed
            };
            match failed {
                // A step that needed no transaction does not notice the fault.
                Ok(outcome) => same_decisions(report, &outcome.report, at),
                Err(error) => {
                    *injected.entry(fault).or_default() += 1;
                    assert!(
                        error.contains("injected") || fault == "unreachable",
                        "unexpected error at step {at}: {error}"
                    );
                    // Nothing of the failed step is stored, and the state in memory
                    // is gone: the writer reads the row again.
                    let after = (whole(&pool, victim.id).await, money(&pool, victim.id).await);
                    assert_eq!(
                        stored.0.engine, after.0.engine,
                        "failed step {at} left state"
                    );
                    assert_eq!(stored.1, after.1, "failed step {at} moved money");
                    assert!(!cache.strategies.contains_key(&victim.id));
                    // The runtime delivers the batch again.
                    let retried = deliver(&pool, victim.id, step, &mut cache).await.unwrap();
                    same_decisions(report, &retried.report, at);
                }
            }
        } else {
            let outcome = deliver(&pool, victim.id, step, &mut cache).await.unwrap();
            same_decisions(report, &outcome.report, at);
        }
        if kind != "quiet" && at % 3 == 0 {
            // The commit succeeded but the process died before it knew: on restart the
            // runtime delivers the same batch again. Prints already decided fill nothing.
            cache = StepCache::default();
            let fills_before = whole(&pool, victim.id).await.engine.fills.len();
            let replay = deliver(&pool, victim.id, step, &mut cache).await.unwrap();
            assert!(
                replay.report.new_fills.is_empty(),
                "print applied twice at step {at}"
            );
            assert!(
                replay.report.new_merges.is_empty(),
                "merge applied twice at step {at}"
            );
            assert_eq!(
                whole(&pool, victim.id).await.engine.fills.len(),
                fills_before
            );
            // The twin sees the same redelivery, so the two stay comparable.
            twin_cache = StepCache::default();
            deliver(&pool, twin.id, step, &mut twin_cache)
                .await
                .unwrap();
            replays += 1;
        } else if at % 11 == 10 {
            // Killed between steps: whatever was only in memory is lost.
            cache = StepCache::default();
            restarts += 1;
        }
        if at % 40 == 39 || at + 1 == script.len() {
            // Durable state is equal at any moment, without any flush.
            let (left, right) = (whole(&pool, twin.id).await, whole(&pool, victim.id).await);
            assert_eq!(
                left.engine.capital, right.engine.capital,
                "capital after step {at}"
            );
            assert_eq!(
                left.engine.orders, right.engine.orders,
                "orders after step {at}"
            );
            assert_eq!(
                left.engine.fills, right.engine.fills,
                "fills after step {at}"
            );
            assert_eq!(
                left.engine.merges, right.engine.merges,
                "merges after step {at}"
            );
            assert_eq!(
                left.engine.fill_keys, right.engine.fill_keys,
                "fill keys after step {at}"
            );
            assert_eq!(left.engine.merge_keys, right.engine.merge_keys);
            assert_eq!(left.engine.pending_replaces, right.engine.pending_replaces);
            assert_eq!(left.engine.cancel_meta, right.engine.cancel_meta);
            assert_eq!(
                durable_difference(&left.engine, &right.engine),
                None,
                "durable state after step {at}"
            );
            assert!(right.engine.capital.identity_ok());
            let (journal, _) = ledger(&pool, victim.id).await;
            let trades: Vec<_> = journal
                .iter()
                .filter(|(kind, _, _)| kind == "fill" || kind == "merge")
                .collect();
            let unique: BTreeSet<_> = trades.iter().map(|(_, key, _)| key).collect();
            assert_eq!(
                trades.len(),
                unique.len(),
                "a fill or merge is journalled twice"
            );
        }
    }
    eprintln!("faults {injected:?} by step kind {kinds:?}; {restarts} kills, {replays} replays after commit");
    for fault in faults {
        assert!(
            injected.get(fault).copied().unwrap_or(0) > 0,
            "{fault} never failed a step"
        );
    }
    for kind in ["place", "cancel", "fill", "merge"] {
        assert!(
            kinds.get(kind).copied().unwrap_or(0) > 0,
            "no {kind} step was disturbed"
        );
    }
    assert!(restarts > 5 && replays > 5);
    // With everything flushed the two strategies are equal in every field.
    assert!(flush_step_cache(&pool, &mut twin_cache, true).await);
    assert!(flush_step_cache(&pool, &mut cache, true).await);
    let (left, right) = (whole(&pool, twin.id).await, whole(&pool, victim.id).await);
    assert_eq!(durable_difference(&left.engine, &right.engine), None);
    // Cash, reserve, invested capital and realised result (the first four columns).
    let (twin_money, victim_money) = (money(&pool, twin.id).await, money(&pool, victim.id).await);
    assert_eq!(
        (twin_money.0, twin_money.1, twin_money.2, twin_money.3),
        (
            victim_money.0,
            victim_money.1,
            victim_money.2,
            victim_money.3
        )
    );
    test_clock::set(None);
}

/// Another writer of the strategy (the API, the selection worker) commits between two
/// steps. The cached writer notices the new revision, reads the row again and keeps both
/// changes. A reader that waited for the row lock sees the writer's part rows.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn another_writer_between_steps_is_never_overwritten() {
    let pool = connect().await;
    let start = Utc::now().timestamp();
    let (venues, _) = scenario(5, 5, 1, start);
    pin(start);
    let strategy = fixture(&pool, "Concurrent writers", &venues[..4], start).await;
    let mut cache = StepCache::default();
    let all = |now: i64, venues: &[Venue]| Step {
        now,
        snaps: venues.iter().map(|venue| venue.snap(now)).collect(),
    };
    deliver(&pool, strategy.id, &all(start, &venues[..4]), &mut cache)
        .await
        .unwrap();
    for tick in 1..=5 {
        deliver(
            &pool,
            strategy.id,
            &all(start + tick, &venues[..4]),
            &mut cache,
        )
        .await
        .unwrap();
    }
    assert!(cache.strategies[&strategy.id].dirty_since.is_some());
    let rev = revision(&pool, strategy.id).await;

    // The owner adds a market through the API path while the writer holds unsaved state.
    add_market(
        &pool,
        strategy.owner,
        strategy.id,
        listed(&venues[4].snap(start)),
    )
    .await
    .unwrap();
    assert!(revision(&pool, strategy.id).await > rev);
    let outcome = deliver(&pool, strategy.id, &all(start + 6, &venues), &mut cache)
        .await
        .unwrap();
    // The new market is quoted: the step ran on the row the API wrote.
    assert!(!outcome.report.placed.is_empty());
    let stored = whole(&pool, strategy.id).await;
    assert_eq!(stored.universe.len(), 5);
    let quoted: BTreeSet<&str> = stored
        .engine
        .orders
        .iter()
        .filter(|order| order.live())
        .map(|order| order.condition_id.as_str())
        .collect();
    assert_eq!(quoted.len(), 5);
    assert!(outcome.report.placed.iter().all(|id| stored
        .engine
        .orders
        .iter()
        .any(|order| &order.id == id && order.condition_id == venues[4].id)));
    assert!(stored.engine.capital.identity_ok());

    // The owner's config change is used by the next step, not the cached config.
    let mut patched = crate::gdsm::paper_10k();
    patched.max_clip_usd = Decimal::from(25);
    sqlx::query("UPDATE gdsm_strategies SET config = $2 WHERE id = $1")
        .bind(strategy.id)
        .bind(json!(patched))
        .execute(&pool)
        .await
        .unwrap();
    deliver(&pool, strategy.id, &all(start + 7, &venues), &mut cache)
        .await
        .unwrap();
    assert_eq!(
        cache.strategies[&strategy.id].cfg.max_clip_usd,
        Decimal::from(25)
    );

    // A stop is seen at once, also by a step that would have changed nothing.
    set_status(&pool, strategy.owner, strategy.id, false)
        .await
        .unwrap();
    let stopped = deliver(&pool, strategy.id, &all(start + 8, &venues), &mut cache).await;
    assert_eq!(stopped.err().as_deref(), Some(NOT_RUNNING));
    assert!(!cache.strategies.contains_key(&strategy.id));
    let stored = whole(&pool, strategy.id).await;
    assert_eq!(
        stored
            .engine
            .orders
            .iter()
            .filter(|order| order.live())
            .count(),
        0
    );
    assert!(stored.engine.capital.identity_ok());

    // A removal that waits for the writer's row lock must see the fill it just saved.
    set_status(&pool, strategy.owner, strategy.id, true)
        .await
        .unwrap();
    deliver(&pool, strategy.id, &all(start + 9, &venues), &mut cache)
        .await
        .unwrap();
    let mut fill = all(start + 12, &venues[..1]);
    fill.snaps[0].trades = vec![Print {
        id: "waited-for".into(),
        leg: Leg::Yes,
        price: Decimal::from_str("0.30").unwrap(),
        size: Decimal::from(10),
        ts: start + 11,
        aggressor: Aggressor::Sell,
    }];
    let (filled, removal) = tokio::join!(
        deliver(&pool, strategy.id, &fill, &mut cache),
        remove_market(&pool, strategy.owner, strategy.id, &venues[0].id),
    );
    assert_eq!(filled.unwrap().report.new_fills.len(), 1);
    assert!(removal.unwrap_err().contains("market not safe to remove"));
    let stored = whole(&pool, strategy.id).await;
    assert!(stored.engine.markets[&venues[0].id].yes_shares > Decimal::ZERO);
    assert_eq!(stored.universe.len(), 5);
    test_clock::set(None);
}

/// An existing strategy in the format before migration 0081 (one hot document with
/// archived history) is taken over without losing a field, the old format cannot be
/// written over the new one, and the rollback script gives the old format back.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn an_existing_strategy_is_split_fenced_and_rolled_back() {
    let pool = connect().await;
    let start = Utc::now().timestamp();
    let (venues, script) = scenario(4242, 6, 160, start);
    pin(start);
    let strategy = fixture(&pool, "Existing PAPER strategy", &venues, start).await;
    // The strategy lives through a session written by the previous release's writer.
    for step in &script[..120] {
        deliver_per_event(&pool, strategy.id, step).await.unwrap();
    }
    let old_row: Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(strategy.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(old_row.get("history_version").is_some() && old_row.get("parts_version").is_none());
    let before = whole(&pool, strategy.id).await;
    let before_money = money(&pool, strategy.id).await;
    let before_ledger = ledger(&pool, strategy.id).await;
    assert!(!before.engine.fills.is_empty() && !before.engine.orders.is_empty());
    assert!(before
        .engine
        .markets
        .values()
        .any(|inv| inv.yes_shares + inv.no_shares > Decimal::ZERO));

    // Interrupted take-over: the transaction that splits the strategy does not commit.
    {
        let mut tx = begin_as(&pool, None, "worker").await.unwrap();
        let owner = lock_owner(&mut tx, strategy.id).await.unwrap();
        let (status, _, _, _, persisted) = lock_parts_for_step(&mut tx, strategy.id, true)
            .await
            .unwrap();
        save_locked_state(&mut tx, owner, strategy.id, &persisted, &status, true)
            .await
            .unwrap();
        let parts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM gdsm_strategy_state_parts WHERE strategy_id = $1",
        )
        .bind(strategy.id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(parts > 0);
        drop(tx);
    }
    let row: Value = sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
        .bind(strategy.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row, old_row, "an interrupted take-over changed the row");
    assert!(part_versions(&pool, strategy.id).await.is_empty());

    // The take-over itself: the first save by the new writer, here without a step.
    for round in 0..2 {
        let mut tx = begin_as(&pool, None, "worker").await.unwrap();
        let owner = lock_owner(&mut tx, strategy.id).await.unwrap();
        let (status, _, _, _, persisted) = lock_parts_for_step(&mut tx, strategy.id, true)
            .await
            .unwrap();
        save_locked_state(&mut tx, owner, strategy.id, &persisted, &status, true)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        // Running it again changes nothing: no part row gets a new version.
        if round == 0 {
            continue;
        }
        let versions = part_versions(&pool, strategy.id).await;
        let mut tx = begin_as(&pool, None, "worker").await.unwrap();
        let owner = lock_owner(&mut tx, strategy.id).await.unwrap();
        let (status, _, _, _, persisted) = lock_parts_for_step(&mut tx, strategy.id, true)
            .await
            .unwrap();
        save_locked_state(&mut tx, owner, strategy.id, &persisted, &status, true)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(versions, part_versions(&pool, strategy.id).await);
    }
    let split_row: Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(strategy.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(split_row["parts_version"], json!(1));
    // One state row per market, and next to it the row of what was observed of it.
    let keys = part_versions(&pool, strategy.id).await;
    assert_eq!(
        keys.keys().filter(|key| key.starts_with("m:")).count(),
        before.engine.markets.len()
    );
    assert!(keys.keys().any(|key| key.starts_with("o:")));
    assert!(keys.len() <= before.engine.markets.len() * 2);
    assert_eq!(
        whole(&pool, strategy.id).await,
        before,
        "the take-over changed the state"
    );
    assert_eq!(money(&pool, strategy.id).await, before_money);
    assert_eq!(ledger(&pool, strategy.id).await, before_ledger);

    // A binary from before the migration can neither read the split row as a state...
    assert!(serde_json::from_value::<Persisted>(split_row.clone()).is_err());
    // ...nor write its whole document over it.
    let refused = sqlx::query("UPDATE gdsm_strategies SET engine_state = gdsm_archive_engine(id, user_id, $2, true) WHERE id = $1")
        .bind(strategy.id)
        .bind(&old_row)
        .execute(&pool)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("keeps its state in parts"), "{refused}");
    assert_eq!(whole(&pool, strategy.id).await, before);

    // The strategy trades on in the new format, next to a twin that never changed format.
    let twin = fixture(&pool, "Format twin", &venues, start).await;
    for step in &script[..120] {
        deliver_per_event(&pool, twin.id, step).await.unwrap();
    }
    let mut cache = StepCache::default();
    for (at, step) in script[120..150].iter().enumerate() {
        let expected = deliver_per_event(&pool, twin.id, step).await.unwrap();
        let actual = deliver(&pool, strategy.id, step, &mut cache).await.unwrap();
        same_report(&expected.report, &actual.report, 120 + at);
    }
    assert!(flush_step_cache(&pool, &mut cache, true).await);
    assert_same_strategy(&pool, twin.id, strategy.id, "after the take-over").await;
    drop(cache);

    // GDSM_STATE_PARTS=off after the split: the strategy keeps its parts and trades on.
    for (at, step) in script[150..].iter().enumerate() {
        let expected = deliver_per_event(&pool, twin.id, step).await.unwrap();
        let actual = deliver_per_event(&pool, strategy.id, step).await.unwrap();
        same_report(&expected.report, &actual.report, 150 + at);
    }
    let still_split: bool = sqlx::query_scalar(
        "SELECT engine_state ? 'parts_version' FROM gdsm_strategies WHERE id = $1",
    )
    .bind(strategy.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        still_split,
        "GDSM_STATE_PARTS=off must not unsplit a strategy"
    );
    assert_eq!(
        part_versions(&pool, strategy.id)
            .await
            .keys()
            .filter(|key| key.starts_with("m:"))
            .count(),
        before.engine.markets.len()
    );
    assert_same_strategy(&pool, twin.id, strategy.id, "with GDSM_STATE_PARTS=off").await;

    // Rollback, as documented: stop the writers, run the script, start the old image.
    let after = whole(&pool, strategy.id).await;
    let after_money = money(&pool, strategy.id).await;
    let after_ledger = ledger(&pool, strategy.id).await;
    let script_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../docs/deployment/0081_gdsm_state_parts_rollback.sql"
    );
    let rollback = std::fs::read_to_string(script_path).unwrap();
    sqlx::raw_sql(&rollback).execute(&pool).await.unwrap();
    let (table, column, ledger_row): (bool, bool, bool) = sqlx::query_as(
        "SELECT to_regclass('gdsm_strategy_state_parts') IS NOT NULL,
                EXISTS (SELECT 1 FROM information_schema.columns
                        WHERE table_name = 'gdsm_strategies' AND column_name = 'state_rev'),
                EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 81)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !table && !column && !ledger_row,
        "the rollback left 0081 objects"
    );
    // What the previous release reads: the hot row as a state, and the hydrated state.
    let rolled_back: Value =
        sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
            .bind(strategy.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(rolled_back.get("parts_version").is_none());
    assert_eq!(rolled_back["history_version"], json!(1));
    let hot: Persisted = serde_json::from_value(rolled_back).unwrap();
    assert_eq!(hot.engine.markets, after.engine.markets);
    assert_eq!(hot.engine.capital, after.engine.capital);
    assert_eq!(hot.universe, after.universe);
    let hydrated: Persisted = sqlx::query_scalar::<_, sqlx::types::Json<Persisted>>(
        "SELECT gdsm_read_engine(id, engine_state) FROM gdsm_strategies WHERE id = $1",
    )
    .bind(strategy.id)
    .fetch_one(&pool)
    .await
    .unwrap()
    .0;
    assert_eq!(hydrated, after, "the rollback changed the state");
    assert_eq!(
        after_money,
        sqlx::query_as::<_, Money>(
            "SELECT available_cash_usd, reserved_cash_usd, invested_capital_usd, realized_pnl_usd,
                peak_equity_usd, max_drawdown_usd FROM gdsm_strategies WHERE id = $1",
        )
        .bind(strategy.id)
        .fetch_one(&pool)
        .await
        .unwrap()
    );
    // The previous release's own save statement works on the rolled-back row.
    sqlx::query(
        "UPDATE gdsm_strategies SET engine_state = gdsm_archive_engine(id, user_id, engine_state, true)
         WHERE id = $1",
    )
    .bind(strategy.id)
    .execute(&pool)
    .await
    .unwrap();

    // Forward again: the migration applies a second time and the strategy is intact.
    crate::db::migrate(DB).await.unwrap();
    assert_eq!(whole(&pool, strategy.id).await, after);
    assert_eq!(ledger(&pool, strategy.id).await, after_ledger);
    let mut cache = StepCache::default();
    let mut step = script[159].clone();
    step.now += 5;
    for snap in &mut step.snaps {
        snap.book_ts = step.now;
        snap.trades.clear();
    }
    deliver(&pool, strategy.id, &step, &mut cache)
        .await
        .unwrap();
    assert!(whole(&pool, strategy.id).await.engine.capital.identity_ok());
    assert!(!part_versions(&pool, strategy.id).await.is_empty());
    test_clock::set(None);
}

/// What a step reads back from the previous one and decides on must be what a writer
/// that never lost its memory would read: the YES mid (its jump and volatility set the
/// regime, the volatility screen and the first-leg score) and the book clock (a book
/// older than one already seen is not used). The mid moves here only by the sizes at
/// the touch, so the drift itself places, cancels and fills nothing.
#[tokio::test]
#[ignore = "requires a disposable, passwordless PostgreSQL on 127.0.0.1:5558"]
async fn decisions_after_a_reload_use_the_mid_and_book_clock_last_seen() {
    let pool = connect().await;
    let start = Utc::now().timestamp();
    let (venues, _) = scenario(9, 3, 1, start);
    pin(start);
    std::env::set_var("GDSM_STATE_FLUSH_SECS", "60");
    let twin = fixture(&pool, "Kept its memory", &venues, start).await;
    let victim = fixture(&pool, "Lost its memory", &venues, start).await;
    let mut twin_cache = StepCache::default();
    let mut cache = StepCache::default();
    // Market 0: YES 0.40 / 0.50 with 1,000 shares at the touch; `bid_size` of them on the
    // bid. The microprice is 0.41 at 100 and 0.45 at 500.
    let at = |now: i64, bid_size: i64| {
        let mut snaps: Vec<MarketSnap> = venues.iter().map(|venue| venue.snap(now)).collect();
        snaps[0].yes = book(
            "0.40",
            &bid_size.to_string(),
            "0.50",
            &(1000 - bid_size).to_string(),
        );
        Step { now, snaps }
    };
    for settle in [3, 2, 1, 0] {
        let step = at(start - settle, 100);
        let left = deliver(&pool, twin.id, &step, &mut twin_cache)
            .await
            .unwrap();
        let right = deliver(&pool, victim.id, &step, &mut cache).await.unwrap();
        same_report(&left.report, &right.report, 0);
    }
    // The mid drifts a cent per step: each jump is a quarter of `trend_volatility`, the
    // drift is all of it.
    for tick in 1..=4 {
        let step = at(start + tick, 100 + 100 * tick);
        let left = deliver(&pool, twin.id, &step, &mut twin_cache)
            .await
            .unwrap();
        let right = deliver(&pool, victim.id, &step, &mut cache).await.unwrap();
        same_report(&left.report, &right.report, tick as usize);
        assert_eq!(left.report.regime, super::super::engine::Regime::Quiet);
        assert!(left.report.placed.is_empty() && left.report.cancelled.is_empty());
    }
    let held = cache.strategies[&victim.id].persisted.engine.clone();
    // The process dies; the next book of market 0 is the same as the last one.
    cache = StepCache::default();
    let step = at(start + 5, 500);
    let left = deliver(&pool, twin.id, &step, &mut twin_cache)
        .await
        .unwrap();
    let right = deliver(&pool, victim.id, &step, &mut cache).await.unwrap();
    assert_eq!(left.report.regime, super::super::engine::Regime::Quiet);
    same_report(&left.report, &right.report, 5);
    // It measured from the mid it had last seen, which was stored with that step.
    assert_eq!(
        whole(&pool, victim.id).await.engine.last_yes_mid[&venues[0].id],
        held.last_yes_mid[&venues[0].id]
    );

    // Quiet books move the book clocks in memory only.
    for tick in 6..=10 {
        let step = at(start + tick, 500);
        let left = deliver(&pool, twin.id, &step, &mut twin_cache)
            .await
            .unwrap();
        let right = deliver(&pool, victim.id, &step, &mut cache).await.unwrap();
        same_report(&left.report, &right.report, tick as usize);
    }
    let stored_clock = whole(&pool, victim.id).await.engine.last_book_ts[&venues[1].id];
    assert!(
        stored_clock < start + 8,
        "the clock was saved: {stored_clock}"
    );
    // Another writer commits to the victim's row (the selection worker, the API): the
    // writer reads the row again, with its older book clocks.
    sqlx::query("UPDATE gdsm_strategies SET state_rev = state_rev + 1 WHERE id = $1")
        .bind(victim.id)
        .execute(&pool)
        .await
        .unwrap();
    // A late response: market 1's book as of two seconds before the last one seen.
    let mut late = at(start + 11, 500);
    late.snaps.retain(|snap| snap.condition_id == venues[1].id);
    late.snaps[0].book_ts = start + 8;
    let left = deliver(&pool, twin.id, &late, &mut twin_cache)
        .await
        .unwrap();
    let right = deliver(&pool, victim.id, &late, &mut cache).await.unwrap();
    assert!(
        left.report
            .notes
            .iter()
            .any(|note| note.starts_with("BOOK_TS_REGRESSION")),
        "{:?}",
        left.report.notes
    );
    same_report(&left.report, &right.report, 11);
    assert_eq!(
        cache.strategies[&victim.id].persisted.engine.last_book_ts[&venues[1].id],
        start + 10
    );
    std::env::remove_var("GDSM_STATE_FLUSH_SECS");
    test_clock::set(None);
}
