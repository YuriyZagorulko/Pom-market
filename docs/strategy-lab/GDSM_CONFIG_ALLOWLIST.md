# GDSM config — Strategy Lab allowlist

Source of truth: `GdsmConfig` in `backend/src/gdsm/engine.rs`. Defaults: `paper_10k()`.

Classification:

- **Variant** — may differ between variants of one experiment (after lock, frozen per variant).
- **Experiment** — single value for all variants; stored in fairness bundle / replay JSON root.
- **Unsupported** — must not be tuned per variant in Lab; fixed or ignored for historical replay.

Types use Rust/Decimal semantics unless noted. Constraints reflect engine usage; invalid values fail at serde/parse or engine checks.

---

## Experiment-level (replay JSON root + fairness bundle)

| Field | Type | Default (Lab) | Constraints | Trading / sim impact |
|-------|------|---------------|-------------|------------------------|
| `capital` | decimal string | `10000` | `> 0` | Starting cash for replay; scales position sizing vs `max_deployed_usd`. |
| `markets[]` | array | (user pick) | ≥1 market; `end_ts` required | Universe for replay; defines which tape conditions load. |
| `from_ms` / `to_ms` | i64 optional | catalog bounds | `from ≤ to` | Time window on Parquet tape; drives fairness & `dataset_fingerprint`. |
| `sources` | string[] | `polymarket_clob/l2_capture` | known providers | Which capture datasets are read. |
| `fee_bps` | i32 optional | `0` | ≥0 | Overrides `gdsm_config.fee_bps` when set (worker). |
| `slippage_bps` | i32 optional | `0` | ≥0 | Execution model slippage (historical sim). |
| `latency_ms` | i64 optional | `0` | ≥0 | Execution delay model. |
| `sim_mode` | enum | `conservative` | `conservative` \| `optimistic` | Fill strictness on tape prints. |
| `quote_mode` | enum | `simultaneous` | GDSM quote modes | How YES/NO bids are placed each step. |
| `playback_speed` | string | `max` | Lab: `max` only | Worker pacing; no effect on deterministic outcome when `max`. |
| `batch_steps` | usize optional | `120` | 1..=10_000 | Worker batch size / pause granularity. |

---

## Variant-level (`gdsm_config` overrides on baseline)

| Field | Type | `paper_10k` default | Constraints | Trading impact |
|-------|------|------------------------|-------------|----------------|
| `max_pair_cost` | USD | `0.98` | `(0, 2]` typical | Max all-in pair cost for quoting/merge economics (`pair_ok`). Primary “pair limit” knob. |
| `min_net_edge` | USD | `0.01` | ≥0 | Minimum edge required to quote a pair. |
| `max_deployed_usd` | USD | `7000` | >0, ≤ capital | Cap on capital deployed in bids. |
| `reserve_ratio` | ratio | `0.30` | [0,1] | In live, reserves cash; in replay, interacts with capital accounting projections. |
| `min_clip_usd` | USD | `15` | >0, ≤ `max_clip_usd` | Minimum order clip. |
| `max_clip_usd` | USD | `40` | ≥ `min_clip_usd` | Maximum order clip. |
| `fee_bps` | i32 | `0` | ≥0 | Fee on fills unless overridden by experiment `fee_bps`. |
| `capital_cost_bps` | i32 | `0` | ≥0 | Friction in `pair_ok`. |
| `merge_fee_per_share` | USD | `0` | ≥0 | Deducted on merge. |
| `max_unpaired_per_market_usd` | USD | `2000` | ≥0 | Caps one-sided exposure per market. |
| `max_unpaired_total_usd` | USD | `3000` | ≥0 | Portfolio unpaired cap; regime ReduceOnly. |
| `max_event_group_unpaired_usd` | USD | `3000` | ≥0 | Event-group unpaired cap. |
| `min_liquidity_usd` | USD | `500` | ≥0 | `screen_market` liquidity gate. |
| `min_depth_usd` | USD | `50` | ≥0 | Book depth gate. |
| `max_spread` | USD price | `0.06` | >0 | Max spread to quote. |
| `max_volatility` | USD price | `0.08` | >0 | Volatility gate / regime input. |
| `second_leg_timeout_secs` | seconds | `172800` | ≥0 | Time until residual policy applies (not automatic liquidation). |
| `residual_policy` | enum | `wait_for_second_leg` (new paper_10k); missing JSON → `manual_review` | `wait_for_second_leg` \| `controlled_unwind` \| `manual_review` | Residual lifecycle after timeout. |
| `unwind_enabled` | bool | `false` | — | Paper sell simulation; required with loss budget for controlled unwind. |
| `unwind_max_loss_usd` | USD | `0` | ≥0 | Max realized loss per unwind; `0` disables selling. |
| `unwind_max_fraction` | ratio | `1` | (0,1] | Max fraction of unpaired inventory in one unwind clip. |
| `min_meaningful_improve_ticks` | ticks | `2` (paper_10k); serde default `1` | ≥0 | Execution-efficiency reprice threshold. |
| `reprice_hysteresis_ticks` | ticks | `1` (paper_10k); serde default `0` | ≥0 | Oscillation guard on reprice. |
| `book_stale_secs` | seconds | `15` | ≥0 | Stale book rejection. |
| `cancel_delay_secs` | seconds | `2` | ≥0 | Cancel processing delay. |
| `event_jump` | USD price | `0.08` | >0 | Event regime threshold. |
| `trend_volatility` | USD price | `0.04` | >0 | Trending regime threshold. |
| `max_open_orders` | u32 | `40` | 0 = no cap | Limits resting orders. |
| `max_concurrent_markets` | u32 | `20` | 0 = no cap | Caps simultaneous markets (multi-market replay). |
| `max_daily_loss_usd` | USD | `500` in profile | `0` disables | Stops new quotes after daily realized loss; **preserved** when set in user `gdsm_config` (see ARCHITECTURE.md). |
| `horizon_min_days` | days | `7` | ≥0 | Metadata screen `end_ts` window (weak effect in fixed-market replay). |
| `horizon_max_days` | days | `90` | ≥ `horizon_min_days` | Same. |

---

## Unsupported in Strategy Lab (fixed at experiment baseline)

| Field | Reason |
|-------|--------|
| `include_elections` | Universe screening for live scan; irrelevant when market is fixed on tape. |
| `allowlist` / `blocklist` | Condition filters for discovery, not replay tape. |
| `categories` | Tag filters for discovery. |
| `all_binary` | Worker forces `true` for historical replay (`apply_replay_gdsm_defaults`). |

Lab rejects variant JSON that includes unsupported keys. Baseline may still store copies for audit transparency.

---

## Engine / accounting constants (not user-tunable in Lab)

| Constant | Value | Notes |
|----------|-------|-------|
| `STRATEGY_VERSION` | `gdsm-step-1` | Recorded in audits; must match across compared runs. |
| `AUDIT_VERSION` | from `gdsm` | Decision payload schema. |
| `ANALYTICS_VERSION` | `replay-analytics-1` | Post-run analytics snapshot. |

---

## Validation

Server: `strategy_lab::allowlist::validate_variant_overrides` merges overrides onto experiment baseline `GdsmConfig` and rejects unknown or unsupported keys.

Client: show only **variant** fields in variant editor; experiment form owns **experiment** fields.