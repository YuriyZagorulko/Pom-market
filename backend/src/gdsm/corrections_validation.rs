//! Deterministic multi-strategy paper validation for the 2026-12-10 corrections.
//!
//! Not a market replay: books and prints come from a seeded random walk, so the run is
//! reproducible and needs no database, no network and no capture files. Four strategies of
//! one owner trade six markets (two of them in the same event, two on a 0.001 tick) and see
//! each other's exposure exactly as `store::apply_snaps` provides it. The run checks the
//! correction invariants on every step and prints a JSON summary.
//!
//! Run: `cargo test --lib gdsm::engine::corrections_validation -- --ignored --nocapture`

use super::*;
use crate::gdsm::exposure;
use crate::gdsm::metrics;
use rust_decimal::prelude::ToPrimitive;

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    /// Uniform integer in `[0, n)`.
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

struct Market {
    id: &'static str,
    group: &'static str,
    tick: Decimal,
    /// YES fair value in ticks.
    fair: i64,
    /// Sum of the two best bids above or below 1.00, in ticks (negative = cheap pair).
    pair_skew: i64,
}

fn book_for(m: &Market, yes: bool, rng: &mut Lcg) -> Book {
    let ticks_per_unit = (Decimal::ONE / m.tick).to_i64().unwrap();
    let spread = 1 + rng.below(3) as i64;
    let fair = if yes { m.fair } else { ticks_per_unit - m.fair };
    // Each bid sits below fair so that the two bids sum to 1 + pair_skew ticks (roughly).
    let bid = (fair - spread / 2 + m.pair_skew / 2).clamp(1, ticks_per_unit - 2);
    let ask = (bid + spread).min(ticks_per_unit - 1);
    let px = |t: i64| Decimal::from(t) * m.tick;
    Book {
        bids: vec![
            Level {
                price: px(bid),
                size: Decimal::from(200 + rng.below(800)),
            },
            Level {
                price: px((bid - 1).max(1)),
                size: Decimal::from(500),
            },
        ],
        asks: vec![Level {
            price: px(ask),
            size: Decimal::from(200 + rng.below(800)),
        }],
        tick_size: m.tick,
    }
}

fn prints_for(
    m: &Market,
    yes_book: &Book,
    no_book: &Book,
    now: i64,
    seq: &mut u64,
    rng: &mut Lcg,
) -> Vec<Print> {
    let mut out = vec![];
    for (leg, book) in [(Leg::Yes, yes_book), (Leg::No, no_book)] {
        if rng.below(3) != 0 {
            continue;
        }
        *seq += 1;
        let bid = book.best_bid().unwrap().price;
        let through = Decimal::from(rng.below(3) as i64) * m.tick;
        let sell = rng.below(4) != 0;
        let price = if sell {
            (bid - through).max(m.tick)
        } else {
            book.best_ask().unwrap().price
        };
        out.push(Print {
            id: format!("{}-{}", m.id, seq),
            leg,
            price,
            size: Decimal::from(20 + rng.below(400)),
            ts: now - 1,
            aggressor: if sell {
                Aggressor::Sell
            } else {
                Aggressor::Buy
            },
        });
    }
    out
}

fn groups_final(markets: &[Market]) -> BTreeMap<String, String> {
    markets
        .iter()
        .map(|m| (m.id.to_string(), m.group.to_string()))
        .collect()
}

#[test]
#[ignore = "validation run; prints a JSON summary"]
fn corrections_validation_run() {
    let mut rng = Lcg(20_261_210);
    let mut markets = vec![
        Market {
            id: "m1-netanyahu-a",
            group: "netanyahu",
            tick: dec("0.01"),
            fair: 22,
            pair_skew: 1,
        },
        Market {
            id: "m2-netanyahu-b",
            group: "netanyahu",
            tick: dec("0.01"),
            fair: 30,
            pair_skew: 1,
        },
        Market {
            id: "m3-ceasefire",
            group: "ceasefire",
            tick: dec("0.01"),
            fair: 45,
            pair_skew: -2,
        },
        Market {
            id: "m4-fine-a",
            group: "fine",
            tick: dec("0.001"),
            fair: 452,
            pair_skew: -30,
        },
        Market {
            id: "m5-fine-b",
            group: "fine2",
            tick: dec("0.001"),
            fair: 610,
            pair_skew: 12,
        },
        Market {
            id: "m6-wide",
            group: "wide",
            tick: dec("0.01"),
            fair: 70,
            pair_skew: 4,
        },
    ];
    // `GDSM_VALIDATION_CONFIGS`: optional JSON file `[{"name", "config"}]` with the existing
    // strategies' configs (run as Hybrid / Conservative, as they are configured). Without it,
    // four `paper_10k` variants are used.
    let mut strategies: Vec<(String, QuoteMode, GdsmConfig, EngineState)> = vec![];
    if let Ok(path) = std::env::var("GDSM_VALIDATION_CONFIGS") {
        let raw: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for row in raw {
            let cfg: GdsmConfig = serde_json::from_value(row["config"].clone()).unwrap();
            let name = row["name"].as_str().unwrap().to_string();
            strategies.push((name, QuoteMode::Hybrid, cfg, EngineState::new(dec("10000"))));
        }
    } else {
        for (name, mode, adaptive) in [
            ("hybrid", QuoteMode::Hybrid, false),
            ("hybrid-adaptive", QuoteMode::Hybrid, true),
            ("asymmetric", QuoteMode::Asymmetric, false),
            ("sequential", QuoteMode::Sequential, true),
        ] {
            let mut c = paper_10k();
            c.adaptive_unpaired = adaptive;
            strategies.push((name.to_string(), mode, c, EngineState::new(dec("10000"))));
        }
    }
    let mut rejects: Vec<BTreeMap<String, u64>> = vec![BTreeMap::new(); strategies.len()];

    let start = 1_800_000_000i64;
    let steps = 6 * 360; // six hours at 10 s
    let mut seq = 0u64;
    let mut violations: Vec<String> = vec![];
    let mut max_owner_outcome = Decimal::ZERO;
    let mut max_owner_event = Decimal::ZERO;
    let mut shared_rejects = 0u64;
    let mut placed_total = 0u64;
    for k in 0..steps {
        let now = start + k * 10;
        // Fair values drift; the Netanyahu pair cheapens for a while mid-run (adverse for NO).
        for m in markets.iter_mut() {
            let step = rng.below(3) as i64 - 1;
            let limit = (Decimal::ONE / m.tick).to_i64().unwrap();
            m.fair = (m.fair + step).clamp(limit / 20, limit - limit / 20);
            if m.group == "netanyahu" && k == steps / 2 {
                m.fair += 6;
            }
        }
        let snaps: Vec<MarketSnap> = markets
            .iter()
            .map(|m| {
                let yes = book_for(m, true, &mut rng);
                let no = book_for(m, false, &mut rng);
                let trades = prints_for(m, &yes, &no, now, &mut seq, &mut rng);
                MarketSnap {
                    condition_id: m.id.into(),
                    event_group: m.group.into(),
                    title: m.id.into(),
                    yes_token: format!("{}-y", m.id),
                    no_token: format!("{}-n", m.id),
                    yes,
                    no,
                    trades,
                    data_ok: true,
                    book_ts: now,
                    venue_confirmed_ts: 0,
                    jump: zero(),
                    volatility: dec("0.01"),
                    liquidity_usd: dec("8000"),
                    neg_risk: false,
                    closed: false,
                    resolved: false,
                    end_ts: start + 40 * 86_400,
                    tags: vec!["geopolitics".into()],
                    binary: true,
                    signed_flow: Decimal::from(rng.below(12) as i64),
                }
            })
            .collect();
        let groups: BTreeMap<String, String> = markets
            .iter()
            .map(|m| (m.id.to_string(), m.group.to_string()))
            .collect();
        for i in 0..strategies.len() {
            // What the store loads: every *other* strategy's committed state.
            let mut shared = exposure::SharedExposure::default();
            for (j, other) in strategies.iter().enumerate() {
                if j != i {
                    shared.merge(&exposure::own_exposure(&other.3, &groups));
                }
            }
            let (name, mode, cfg, state) = &mut strategies[i];
            state.shared_exposure = shared;
            let report = step(
                state,
                StepInput {
                    now,
                    mode: *mode,
                    sim: SimMode::Conservative,
                    config: cfg,
                    snaps: &snaps,
                },
            );
            placed_total += report.placed.len() as u64;
            for a in report
                .audits
                .iter()
                .filter(|a| a.action.starts_with("REJECT"))
            {
                *rejects[i].entry(a.action.clone()).or_default() += 1;
            }
            shared_rejects += report
                .audits
                .iter()
                .filter(|a| a.action == "REJECT_QUOTE_SHARED_EXPOSURE")
                .count() as u64;
            if !state.capital.identity_ok() {
                violations.push(format!("{name}@{now}: capital identity"));
            }
            for f in &report.new_fills {
                let o = state.orders.iter().find(|o| o.id == f.order_id).unwrap();
                if o.side == OrderSide::Buy && f.price != o.limit {
                    violations.push(format!("{name}: buy fill {} != limit {}", f.price, o.limit));
                }
                if let Some(p) = f.print_price {
                    if o.side == OrderSide::Buy && p > o.limit {
                        violations.push(format!("{name}: fill from a print above the limit"));
                    }
                }
            }
            for o in state.orders.iter().filter(|o| o.live()) {
                let tick = snaps
                    .iter()
                    .find(|s| s.condition_id == o.condition_id)
                    .map(|s| {
                        if o.leg == Leg::Yes {
                            s.yes.tick_size
                        } else {
                            s.no.tick_size
                        }
                    });
                if let Some(t) = tick {
                    if (o.limit / t).fract() != zero() {
                        violations.push(format!("{name}: off-grid limit {} on tick {t}", o.limit));
                    }
                }
            }
            for m in state.markets.values() {
                if let Some(pc) = m.pair_cost() {
                    // Paired cost may only exceed the ceiling through an exit, never by a buy.
                    if pc > cfg.max_pair_cost + dec("0.0000001") && m.paired() > dec("0.0000001") {
                        violations
                            .push(format!("{name}: held pair cost {pc} on {}", m.condition_id));
                    }
                }
            }
        }
        // Owner-wide exposure after the round, against the default caps (3000 / 2000).
        let mut owner = exposure::SharedExposure::default();
        for s in &strategies {
            owner.merge(&exposure::own_exposure(&s.3, &groups));
        }
        max_owner_event =
            max_owner_event.max(owner.by_event.values().copied().max().unwrap_or_default());
        max_owner_outcome =
            max_owner_outcome.max(owner.by_outcome.values().copied().max().unwrap_or_default());
    }

    let end = start + steps * 10;
    let mut per_strategy = serde_json::Map::new();
    let mut final_owner = exposure::SharedExposure::default();
    for s in &strategies {
        final_owner.merge(&exposure::own_exposure(&s.3, &groups_final(&markets)));
    }
    let owner_total: Decimal = final_owner.by_event.values().copied().sum();
    for (i, (name, _, cfg, state)) in strategies.iter().enumerate() {
        let m = metrics::compute(state, cfg, end);
        per_strategy.insert(
            name.to_string(),
            serde_json::json!({
                "metrics": m,
                "unpaired_positions": state.unpaired_report.values().map(|r| serde_json::json!({
                    "market": r.condition_id, "held": r.held_leg, "shares": r.unpaired_shares,
                    "avg": r.avg_cost, "status": r.status, "gap_ticks": r.completion_gap_ticks,
                    "adverse_move": r.adverse_move, "unrealized_mid": r.unrealized_mid,
                })).collect::<Vec<_>>(),
                "realized": state.capital.realized,
                "rejected_entries": rejects[i],
                "fills_by_market": state.fills.iter().fold(BTreeMap::<String, u64>::new(), |mut acc, f| { *acc.entry(f.condition_id.clone()).or_default() += 1; acc }),
                "live_orders": state.orders.iter().filter(|o| o.live()).map(|o| serde_json::json!({
                    "market": o.condition_id, "leg": o.leg, "role": o.leg_role, "limit": o.limit,
                    "age_secs": end - o.placed_ts, "filled": o.filled_shares,
                })).collect::<Vec<_>>(),
                "max_drawdown_marked_mid": state.max_drawdown,
                "residual_decisions": state.markets.values().filter_map(|m| m.last_residual.as_ref().map(|r| (m.condition_id.clone(), r.decision.clone()))).collect::<Vec<_>>(),
            }),
        );
    }
    let summary = serde_json::json!({
        "kind": "deterministic synthetic paper validation (seeded random walk, not a market replay)",
        "seed": 20_261_210,
        "steps": steps,
        "step_secs": 10,
        "markets": markets.iter().map(|m| serde_json::json!({"id": m.id, "group": m.group, "tick": m.tick})).collect::<Vec<_>>(),
        "orders_placed": placed_total,
        "shared_exposure_rejects": shared_rejects,
        "max_owner_event_exposure": max_owner_event,
        "max_owner_outcome_exposure": max_owner_outcome,
        "violations": violations,
        "final_owner_event_exposure": final_owner.by_event,
        "final_owner_event_share": final_owner.by_event.iter().map(|(k, v)| (k.clone(), if owner_total > zero() { (*v / owner_total).round_dp(4) } else { zero() })).collect::<BTreeMap<_, _>>(),
        "strategies": per_strategy,
    });
    println!(
        "VALIDATION_SUMMARY {}",
        serde_json::to_string_pretty(&summary).unwrap()
    );
    assert!(violations.is_empty(), "{violations:?}");
    // Owner-wide caps hold up to one clip of slack (a fill can land after the check).
    assert!(
        max_owner_event <= dec("3000") + dec("80"),
        "event exposure {max_owner_event}"
    );
    assert!(
        max_owner_outcome <= dec("2000") + dec("80"),
        "outcome exposure {max_owner_outcome}"
    );
}
