# GDSM Stage 2.2.1 — Production Readiness Audit

**Date:** 2025-12-02  
**Scope:** Automated selection lifecycle (`tick_selection`, store locks, apply, migration 0065)  
**Verdict:** **SAFE WITH RESTRICTIONS** (paper automatic; see §12)

---

## 1. Problems found (P0–P3)

| ID | Sev | Issue | Status |
|----|-----|-------|--------|
| L1 | **P0** | Stale scan could still `apply_lifecycle_plan` / `finish_selection_scan` after a new run stole `last_run_id` — dual writers on Universe | **Fixed** — `selection_run_owns_lock` fencing + conditional `finish_selection_scan` |
| L2 | **P0** | `finish_selection_scan` always cleared `scan_in_progress` regardless of owner | **Fixed** — only updates lifecycle when `last_run_id == run_id` |
| L3 | **P1** | Apply used scan-time `universe_add` only; capital could change during long HTTP scan | **Mitigated** — `check_universe_add_listed` at apply (deploy/concurrent/event-group); no CLOB re-fetch |
| L4 | **P1** | `remove_market_worker` did not re-check `check_universe_remove_safe` | **Fixed** |
| L5 | **P1** | `finish_selection_scan` could mark completed run even if not `running` | **Fixed** — `WHERE status = 'running'` |
| L6 | **P2** | Adding market to Universe does not reserve capital; trading reserves happen on `place_leg` in `tick_running` — correct, but operators must understand | **Documented** |
| L7 | **P2** | No cross-strategy capital coupling — each GDSM row has isolated `engine_state` | **By design** |
| L8 | **P2** | Gamma global failure → empty candidates, no Universe mutation; per-tick errors logged | **OK** |
| L9 | **P2** | `assisted` selection_mode has no worker behavior | **Documented** |
| L10 | **P3** | Migration 0065 not idempotent (`CREATE TABLE` without IF NOT EXISTS) | **Accepted** — linear migration system |
| L11 | **P3** | Selection loop polls all `running` strategies each minute — O(n) DB reads | **Accepted** for low n |
| H1 | **P1** | `horizon_min_days` (7) is **hard** in `screen_meta` at add time; scoring also uses horizon | **OK** — market ending tomorrow rejected at add |
| H2 | **P2** | `ListedMarket.end_ts` not refreshed while in universe — trading continues under tick rules; no auto-remove on horizon breach | **Gap documented** |
| H3 | **P2** | `closed` flag on universe entry drives auto-remove only; resolution/settle not wired in lifecycle | **By Stage 2.2 scope** |

---

## 2. Concurrency & lock ownership

```
try_begin_selection_scan:
  FOR UPDATE gdsm_strategies
  → reject if scan_in_progress && !stale
  → fail previous run row if stale
  → INSERT gdsm_selection_runs
  → selection_lifecycle := { scan_in_progress: true, last_run_id: run_id }

apply / add / remove:
  selection_run_owns_lock(strategy_id, run_id) must be true

finish_selection_scan:
  UPDATE runs WHERE id AND status='running'
  clear lifecycle lock ONLY IF last_run_id == run_id
```

**Two workers:** Second `try_begin` blocks on `FOR UPDATE`, then sees `scan_in_progress` → `None`.  
**Stale 30m:** New run gets new `run_id`; old worker loses `selection_run_owns_lock` → apply aborts; finish no-ops on lifecycle.

**Limitation:** Old HTTP scan may still run until apply boundary — wasted work, not incorrect mutation.

---

## 3. Crash recovery

| Crash point | Behavior |
|-------------|----------|
| After run INSERT | Lock held; stale recovery → failed run + new scan |
| After Gamma/CLOB | Same; no Universe change until apply |
| After plan | Same |
| Mid auto-add | `add_market_worker` transactional; duplicate add rejected on retry |
| After decision INSERT | `ON CONFLICT DO NOTHING` on `idempotency_key` |
| Before finish | Lock remains until stale or successful finish by owner |

**Idempotency:** DB `UNIQUE (idempotency_key)` on `gdsm_selection_decisions` — verified in integration test.

---

## 4. Capital allocation audit

- **Universe add** = list membership only; **no** cash move.
- **Deploy caps** enforced in `check_universe_add` / `place_leg` using `engine_state` at tick time.
- **Auto lifecycle** re-checks at apply via `check_universe_add_listed` (deploy room, unpaired total, event group, concurrent markets, duplicate).
- **10 Excellent candidates** with full concurrent cap → plan produces 0 executed adds when `universe_add` fails; apply-time recheck blocks if plan stale.
- **Multi-strategy:** Separate `gdsm_strategies.engine_state`; no shared bankroll row.

---

## 5. Expiration / horizon

1. **7-day minimum:** `screen_meta` hard reject if `end_ts` too soon — auto-add calls `screen_meta` in `add_market_worker`.
2. **Market ending tomorrow:** Cannot pass `screen_meta` → not auto-added.
3. **In-universe horizon shrink:** Universe entry keeps static `end_ts`; `tick_running` still runs `screen_market_checks` — may stop quoting; **no** auto-remove on horizon alone.
4. **Orders near expiry:** Existing engine cancel/timeout semantics unchanged.
5. **Unpaired at close:** Auto-remove skipped unless `check_universe_remove_safe`.
6. **Merged pairs:** Inventory rules unchanged.
7. **endDate change on Gamma:** Not propagated to listed universe automatically (P2 gap).
8. **close vs resolve:** Remove uses `ListedMarket.closed` + safe inventory check only.

---

## 6. Gamma/CLOB failures

| Failure | Selection | Paper tick |
|---------|-----------|------------|
| Gamma down | Empty batch, run completes/fails with `gamma.error` in stats | Unaffected |
| Per-candidate CLOB miss | `hard_reject` / tier capped | N/A |
| Partial tape | Max Moderate + no auto-add | Unaffected |
| `tick_selection` Err | Logged warn; loop continues | Unaffected |

Isolated loops in `worker.rs` (separate `tokio::spawn`).

---

## 7. Tests run

```bash
cargo test --test gdsm_selection           # 2 passed
cargo test --test gdsm_selection_audit     # 13 passed
cargo test --test gdsm_selection_lifecycle # 9 passed
cargo test --test gdsm_selection_lifecycle_db -- --ignored  # requires pommarket_test
```

DB tests (when run): concurrent lock, stale fencing, idempotency constraint.

---

## 8. Files changed in 2.2.1

- `backend/src/gdsm/store.rs` — fencing, finish guard, remove safe check
- `backend/src/gdsm/selection/tick.rs` — apply fencing + deploy recheck
- `backend/src/gdsm/selection/universe.rs` — `check_universe_add_listed`
- `backend/tests/gdsm_selection_lifecycle.rs` — capital apply test
- `backend/tests/gdsm_selection_lifecycle_db.rs` — lock/idempotency DB tests
- `docs/gdsm-selection-stage-2.2.1-audit.md` — this report

---

## 9. Residual risks

- Long scans without stale: lock held up to 30m (no second scan).
- No CLOB re-validation at apply — capital/concurrent yes; pair_ok/tier from scan age.
- Live Gamma/CLOB rate limits under many automatic strategies (P2).
- `assisted` mode unset.
- No operator UI for run history.

---

## 10. Restrictions for production automatic

1. Enable **`selection_mode: automatic`** only on **paper** GDSM strategies.
2. Keep **`selection_auto_max_adds_per_scan` ≤ 3** initially.
3. Monitor `gdsm_selection_runs` for `failed` and `consecutive_failures`.
4. Run DB integration suite on release CI when `pommarket_test` is available.
5. Do not run multiple worker fleets without shared DB (single Postgres is the supported lock).

---

## 11. Verdict

**SAFE WITH RESTRICTIONS** for **PAPER automatic** selection after P0 fencing fixes and apply-time capital recheck.

**Update (2.2.2):** DB suite green on `pommarket_test` (7 tests). Apply-time full CLOB revalidation added. See [`docs/gdsm-selection-stage-2.2.2-validation.md`](docs/gdsm-selection-stage-2.2.2-validation.md).

Not **SAFE FOR** unrestricted production automatic without: DB tests in CI, observability, and operational limits in §10.

**NOT SAFE** for live trading — out of scope (GDSM paper-only).