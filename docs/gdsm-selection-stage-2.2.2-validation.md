# GDSM Stage 2.2.2 — DB Validation & Apply-Time Revalidation

**Date:** 2025-12-02  
**Database:** `pommarket_test` on `localhost:5440` (via `scripts/test-gdsm-selection-db.sh`)

---

## What was verified

| Area | Result |
|------|--------|
| Concurrent `try_begin_selection_scan` | **PASS** (7 DB tests) |
| Stale fencing / conditional `finish` | **PASS** |
| Idempotency `UNIQUE (idempotency_key)` | **PASS** |
| Crash duplicate add | **PASS** |
| Remove with open orders | **PASS** |
| `refresh_universe_metadata_worker` / `end_ts` | **PASS** |
| Interval → next scan | **PASS** |
| Apply-time CLOB revalidation (wiremock) | **PASS** fail path; dual tape via engine fixtures in `revalidate` unit test |
| CI workflow | **Added** `.github/workflows/gdsm-selection-db.yml` |

---

## Fixes in 2.2.2

| ID | Change |
|----|--------|
| R1 | `revalidate_auto_add` — fresh books + tape + `pair_ok` before add (no DB txn during HTTP) |
| R2 | Fence checks before/after revalidation in `apply_lifecycle_plan` |
| R3 | Audit rows `auto_add_revalidate_skipped` with reason codes |
| R4 | `refresh_universe_metadata_worker` + `catalog_listings` on scan report |
| R5 | `merge_listing_metadata` — safe `end_ts`/`closed` updates |
| R6 | DB tests use targeted cleanup (`sel-db` fixtures only), not global `TRUNCATE users` |
| R7 | `scripts/test-gdsm-selection-db.sh` + GitHub Actions job |

---

## Apply sequence (auto-add)

```
scan (Gamma+CLOB) → refresh_universe_metadata (DB, fenced)
→ plan_lifecycle (pure)
→ for each planned add:
    ownership check → capital check (check_universe_add_listed)
    ownership check → revalidate_auto_add (HTTP)
    ownership check → add_market_worker (short DB txn)
```

Files: `selection/tick.rs`, `selection/revalidate.rs`, `selection/universe.rs`, `store.rs`.

Reason codes: `apply_revalidate_clob_unavailable`, `apply_revalidate_pair_not_ok`, `apply_revalidate_tape_not_dual`, `apply_revalidate_capital`, `apply_revalidate_fence_lost`.

---

## Expiration / horizon

| Topic | Behaviour |
|-------|-----------|
| Source of `end_ts` | Gamma listing → `ListedMarket` → universe row |
| Update | Each automatic scan: `catalog_listings` matched to universe → `merge_listing_metadata` (never `end_ts <= 0`) |
| Hard 7d filter | `screen_meta` at add + `revalidate_auto_add` |
| In-universe horizon shrink | Metadata refresh only; **no** auto-remove on horizon; trading still governed by `tick_running` / `screen_market_checks` |
| close vs resolve | Auto-remove only `closed` + `check_universe_remove_safe`; no MERGE/REDEEM in lifecycle |

---

## Commands & results (2025-12-02 local)

```bash
bash scripts/test-gdsm-selection-db.sh
# 7 passed; 0 failed

cargo test --test gdsm_selection              # 2 passed
cargo test --test gdsm_selection_audit       # 13 passed
cargo test --test gdsm_selection_lifecycle   # 9 passed
cargo test --test gdsm_selection_revalidate_wiremock  # 2 passed
```

---

## CI

Workflow: `.github/workflows/gdsm-selection-db.yml`  
Runs Postgres 16 service + `scripts/test-gdsm-selection-db.sh`. Job **fails** if any DB test fails (not optional).

**Note:** CI must create DB roles via `migrate()` + `ensure_login_roles()` inside tests (same as other integration tests).

---

## Residual risks

- Revalidation adds **2 book + 1 tape HTTP calls per planned add** (rate limits with many strategies).
- Universe markets **not** in Gamma catalog batch are not metadata-refreshed until they reappear in a scan listing.
- `assisted` mode still inert on worker.
- No UI for run history.

---

## Verdict

**SAFE FOR PAPER AUTOMATIC** for sustained paper testing **when**:

1. `selection_mode = automatic` only on paper GDSM strategies.
2. DB suite runs in CI (`gdsm-selection-db` workflow).
3. `selection_auto_max_adds_per_scan` kept conservative (≤3).
4. Monitor `gdsm_selection_runs` / `consecutive_failures`.

**Not** approved for live trading or production automatic without observability and operational runbooks beyond this scope.