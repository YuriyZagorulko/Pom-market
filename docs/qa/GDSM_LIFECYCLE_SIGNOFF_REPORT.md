# GDSM Trading Lifecycle Redesign — Sign-off Report (A–M)

**Date:** 2025-12-05 (local validation)  
**Branch:** `feature/gdsm-trading-lifecycle-redesign`  
**Baseline audit commit:** `8d29430f6f029a224411b665ede449317c88042d`  
**Constraints:** local only; no commit/push/deploy; `CONFIRM_LIVE_TRADING` unchanged.

---

## A. Verdict

**PARTIAL**

| Area | Status |
|------|--------|
| Legacy vs redesigned replay on **identical capture** (Netanyahu Dec 13) | **BLOCKED** — no local capture |
| Redesigned lifecycle + adversarial **synthetic** replay | **PASS** (automated harness) |
| Historical Replay regression trio | **PASS** (after resume/snapshot fix in `execute.rs`) |
| True **code-level** legacy engine at `8d29430` on same binary | **PARTIAL** — comparison uses config variants on redesigned engine |
| GDSM UI operator diagnostics (E2E) | **PARTIAL** — build/tests pass; no authenticated E2E |
| Production churn metrics (71 YES / 147 cancels) | **BLOCKED** — requires capture replay |

**Headline answer to the main question:** On synthetic tapes the redesigned policies do not increase unpaired exposure versus a legacy-*like* config and add explicit residual/unwind semantics without auto-liquidation on timeout. **Cannot claim** improved churn or capital efficiency vs production Netanyahu incident until real Parquet replay runs.

---

## B. Historical data

| Check | Result |
|-------|--------|
| `CLOB_CAPTURE_DATA_DIR` | **unset** |
| `/var/lib/pommarket-capture` | missing |
| `/data/market_capture` | missing |
| `/mnt/pommarket-clob/market_capture` | missing |
| Netanyahu condition `0x1cea3bf2fbcf0d8919909e902c86c7e19db01e868053c991490831f097b54538` | not searchable locally |

**Connecting data (operator):**

```bash
export CLOB_CAPTURE_DATA_DIR=/path/to/market_capture   # catalog/index.json + segments/
```

Re-run Historical Replay with `RunSpec` window covering first NO fill through YES churn and residual timeout. Integration probe: `capture_data_inventory_for_signoff` in `backend/tests/gdsm_validation_signoff.rs`.

**Synthetic replay is not historical evidence** — all Netanyahu-shaped runs below are explicitly synthetic.

---

## C. Netanyahu replay

**Production incident (reference, not replayed):**

- Bankroll $10,000; ~171.83 NO @ ~$0.3745; implied YES cap ~$0.595  
- 71 YES cancellations / 1 YES fill; 147 total cancellations / 154 orders  
- One merge ~10.02 shares; residual → `manual_residual` after 172800s; `unwind_enabled=false`; realized PnL ~$0.656  

**Local synthetic reproduction** (`netanyahu_one_sided_synthetic_lifecycle`, seeded inventory):

- Second-leg cap from avg NO matches ~$0.595 (±2¢)  
- Live YES bids respect cap  
- `WaitForSecondLeg` → `ContinueWaiting`, not `FullUnwind`  
- Uneconomic YES ask → no live YES buys above cap  

**Legacy vs redesigned on default synthetic tape** (`policy_replay_metrics_on_synthetic_tape`): all four configs reported **zero** fills/cancels on the bundled minimal tape (no one-sided seed on that path). Churn comparison vs production **not available** without capture.

---

## D. Policy comparison

| Config | `residual_policy` | unwind | Timeout behavior (synthetic) |
|--------|-------------------|--------|------------------------------|
| A legacy_production_like | `ManualReview` | off | Matches legacy-style manual residual semantics |
| B redesign_wait | `WaitForSecondLeg` | off | `ResidualWaiting` after timeout; **no** sell (`scenario_timeout_wait_not_liquidation`) |
| C unwind $15 / $50 | `ControlledUnwind` | on | Sell when NO bid executable; no sell without bid (`gdsm_paper_unwind` + book outage scenario) |

**Controlled unwind** is paper-only in code; no live path enabled.

---

## E. Execution efficiency

**Synthetic default tape:** orders/fills/cancels all **0** for A/B/C — tape does not exercise second-leg churn.

**Designed instrumentation (redesign):** `CancelClass`, `cancel_meta` on orders, `performance_snapshot` / `operator_view`, audit trail via `run_gdsm_with_records`.

**Production benchmarks (not re-measured locally):** 71 YES cancels, 147 total cancels, 3209 `no_post_only_price` refusals — require replay audit to classify refusal vs churn vs economics.

**Fix applied this session:** `sync_inventory_phases` no longer clobbers `UnwindRequired` / `UnwindInProgress` without a live sell — reduces spurious phase churn before unwind quotes.

---

## F. Financial comparison

Synthetic replay on minimal tape: identical capital identity; no meaningful PnL spread across policies.

**Analytics rules (redesign):** bid-side VWAP for executable liquidation; mid not labeled liquidation; fees via existing decimal types; `marks_unavailable` when books absent.

**Not validated on Netanyahu window:** drawdown, capital utilization, residual age, unwind loss vs wait — **BLOCKED** on data.

---

## G. Adversarial scenarios

| # | Scenario | Test / evidence | Result |
|---|----------|-----------------|--------|
| 1 | Healthy pair | synthetic tape (minimal) | No activity on tape |
| 2 | Uneconomic second leg | `scenario_uneconomic_second_leg_no_buy` | **PASS** |
| 3 | Book outage (YES empty) | `scenario_book_outage_residual_unwind_still_runs` | **PASS** (NO-side unwind) |
| 4 | Recovery economics | `scenario_recovery_quotes_second_leg_when_economic` | **PASS** |
| 5 | Persistent one-sided / wait | `scenario_timeout_wait_not_liquidation` | **PASS** |
| 6 | Partial second leg / no overbuy | `scenario_partial_second_leg_no_overbuy` | **PASS** |
| 7 | Partial unwind | `gdsm_paper_unwind` | **PASS** |
| 8 | Missing bid / wide spread | `unwind_no_bid_does_not_invent_fill` | **PASS** |
| 9 | Price churn / hysteresis | unit coverage in `execution.rs` + engine | **PARTIAL** — not full replay |
| 10 | Risk deterioration | engine cancel paths | **PARTIAL** — no dedicated replay scenario |
| 11 | Restart / recovery | `scenario_restart_unwind_no_duplicate_sell`, persistence tests | **PASS** |
| 12 | Correlated event group | `scenario_correlated_event_group_exposure` | **PASS** (ε-tolerance on decimal sum) |

Additional suites: `gdsm_lifecycle_redesign` (11), `gdsm_lifecycle_persistence` (5), `gdsm_paper_unwind` (7), `gdsm_replay_lifecycle_compare` (2).

---

## H. Restart and persistence

- Old engine JSON without `residual_policy` → defaults via serde + `effective_policy` / `normalize_engine_after_load` (`gdsm_lifecycle_persistence`)  
- `unwind_enabled=false` does not auto-sell after upgrade (`residual.rs` policy)  
- Restart with open unwind sell: single live sell preserved  
- **Phase preservation fix:** `UnwindRequired` survives `sync_inventory_phases` until unwind completes  

---

## I. Historical Replay regressions

| Test | Cause | Fix | Status |
|------|-------|-----|--------|
| `preflight_rejects_trade_only_gaps_and_a_short_period` | Open-ended catalog overlap too permissive | `catalog_period_overlaps_request` bounds | **PASS** |
| `pause_resume_and_a_restart_match_the_continuous_run` | Resume re-stepped seconds 0..start; duplicate journal/equity | Skip book replay when `snapshot_mode` + `index < start`; journal dedupe by `ts` | **PASS** |
| `a_jump_between_pause_and_resume_still_matches` | Same resume indexing | Same | **PASS** |

Full `historical_backtest::audit` module: **23/23 PASS** (local).

Protected WIP in `execute.rs` / `mod.rs` retained; not reverted.

---

## J. UI validation

**Code review + build/test (not E2E):**

- GDSM strategy details: phases, `residual_policy`, unwind/reprice fields, `cancel_meta`, performance tiles (`apps/user/src/app/gdsm/[id]/page.tsx`)  
- API diagnostics via `operator_view` — **note:** diagnostics often call `performance_snapshot(..., &[], now)` **without** live books → bid/ask / executable value may show **unavailable** until snaps are wired into store reads  
- Historical Replay UI touched in same branch — catalog/poll tests updated  

**E2E:** login gate only; no operator credential use per policy.

**Frontend validation:**

| Step | @pom/user |
|------|-----------|
| Lint script | **BLOCKED** (no `lint` in package.json) |
| `pnpm --filter @pom/user test` | **PASS** — 207/207 |
| `NEXT_DIST_DIR=/tmp/pom-user-next pnpm --filter @pom/user build` | **PASS** |

---

## K. Remaining risks

1. **No real Netanyahu Parquet replay** — primary acceptance criterion blocked.  
2. **Not a separate legacy binary** — engine at `8d29430` not checked out alongside redesign.  
3. **Churn vs production** — 71/147 cancellation story unverified.  
4. **`no_post_only_price` taxonomy** — not replayed at scale.  
5. **Operator diagnostics without books** — API may under-report executable exit value.  
6. **Scenarios 9–10** — incomplete replay coverage.  
7. **Disk pressure** on dev host — use `CARGO_TARGET_DIR=/tmp/...` after cleanup.  

---

## L. Git status

```
Branch: feature/gdsm-trading-lifecycle-redesign
HEAD:   8d29430f6f029a224411b665ede449317c88042d (= origin/main, 0 commits ahead)
```

**Modified (tracked):** GDSM engine/lifecycle, historical_backtest `execute.rs`, user GDSM + Historical Replay UI, allowlist, skill, tests.

**Untracked:** `backend/src/gdsm/{residual,execution,readiness,analytics}.rs`, sign-off tests, `docs/qa/` assets.

**Commit / push:** none performed.

**Session fixes (uncommitted):** Historical Replay resume indexing; inventory phase preservation; `event_group_exposure` pending notional; sign-off test tolerances.

---

## M. Recommendation

| Decision | Recommendation |
|----------|----------------|
| Merge redesigned branch to `main` | **Hold** until Netanyahu capture replay shows acceptable churn/capital vs legacy config **or** explicit product sign-off on synthetic-only evidence |
| Paper-production validation | **Yes, after** attaching `CLOB_CAPTURE_DATA_DIR` and running A/B/C replays with full audit export |
| Enable controlled unwind in paper | **Acceptable** locally; defaults remain conservative; loss budget required |
| Live trading / live unwind | **No** — out of scope; `CONFIRM_LIVE_TRADING` must stay false; no production unwind |

---

## Appendix: Running sign-off locally

```bash
export CARGO_TARGET_DIR=/tmp/pom-gdsm-target
cd backend
cargo test --test gdsm_validation_signoff -- --nocapture
cargo test --lib historical_backtest::audit::
cargo test --test gdsm_lifecycle_redesign --test gdsm_paper_unwind --test gdsm_lifecycle_persistence
# With capture:
export CLOB_CAPTURE_DATA_DIR=/path/to/market_capture
cargo test capture_data_inventory_for_signoff --test gdsm_validation_signoff -- --nocapture
```