# GDSM 1-hour production supervised paper run

**Date:** 2026-12-07  
**Environment:** production (`https://pommarket-api.pomvix.com`, Coolify application `pom-market:main`, compose `docker-compose.prod.yml`, branch `main`)  
**Mode:** observation of the existing paper strategy. No second strategy, no parameter changes, no deploy, no git commit.

## A. Executive summary

**Result: PARTIAL**

The existing GDSM strategy ran in paper mode for the full supervised hour. Scans, quote decisions, resting paper bids, capital identity, and the standard stop all behaved consistently. No live-trading path was enabled.

Second-leg fills, paired inventory, and merges did **not** occur during the hour. That is an absence of market conditions that passed the existing gates, not a demonstration that those lifecycle stages work.

| Item | Value |
|---|---|
| T0 (observation start, UTC) | 2026-12-07 01:17:29 |
| T0 local (UTC+2) | 2026-12-07 03:17:29 |
| Stop (UTC) | 2026-12-07 02:19:12 |
| Stop local (UTC+2) | 2026-12-07 04:19:12 |
| Duration | 1 h 01 min 43 s |
| Strategy | Geopolitical Dual-Sided + Merge |
| Strategy ID | `b6decc70-6819-421a-8482-6e20134b78ed` |
| Profile | `geopolitical-gdsm-paper-10k` |
| Quote / sim | `hybrid` / `conservative` |
| Selection | `automatic`, scan interval 600 s |
| Account | `paper` / `paper_trading`, emergency stop off, trading control `normal` |
| Final status | **stopped** by `POST /api/v1/gdsm/{id}/stop` |

The strategy was **already running** at pre-flight. A second start was not issued.

Paper-only evidence:

- Trading account `account_type=paper`, `operating_mode=paper_trading`.
- Coolify’s stored production compose sets `CONFIRM_LIVE_TRADING` to `false` on the API and worker services.
- GDSM in this codebase only reads public books and tape; it does not submit CLOB orders.
- One GDSM row, status `running` then `stopped`. Copy-trading strategy list was empty.
- Historical capture stayed stopped. Historical replay runs were `failed`, `stopped`, or `draft` (none active).

Not verified from inside the host: the live container environment via `docker inspect`, and the worker process count. SSH to `146.158.30.138:22602` was denied for the local key. Journal cadence (one step about every 10 s, no overlapping bursts) is the evidence that a single paper loop was ticking.

## B. Baseline vs final state

Baseline is the first API sample at 01:17:57 UTC, about 28 s after T0. “After” is the state immediately after the standard stop. Invested inventory was not liquidated.

During the hour, before the stop, reserved drifted from 46.42 to 45.67 and available rose by the same 0.75 as quotes were replaced. The stop then released the remaining 45.67 of reserved paper bids into available. Net available change versus baseline equals the baseline reserved amount. Realized PnL stayed 0. Identity `bankroll + realized = available + reserved + invested` held on every sample (`delta = 0`).

| Metric | Before | After | Delta |
|---|---:|---:|---:|
| Bankroll | 10000 | 10000 | 0 |
| Available | 9900.87114335 | 9947.29114335 | +46.42 |
| Reserved | 46.42 | 0 | −46.42 |
| Invested | 52.70885665 | 52.70885665 | 0 |
| Active positions | 3 | 3 | 0 |
| Unpaired YES/NO | 42 / 23 shares | 42 / 23 shares | 0 / 0 |
| Paper orders (open) | 5 | 0 | −5 |
| Fills | 3 | 3 | 0 |
| Merges | 0 | 0 | 0 |
| Active markets | 10 | 10 | 0 |

Open-order reserved matched the capital `reserved` field both at baseline (46.42) and immediately before the stop (45.67). After the stop, reserved is 0 and no order remains `open`, `partial`, or `cancel_pending`.

Pre-existing inventory, unchanged by the hour and by the stop:

| Market | Position | Phase |
|---|---|---|
| Netanyahu out by December 13, 2026? (`0x1cea3bf2…`) | 20 YES, cost 13.80 | `second_leg_pending` |
| Netanyahu out by end of 2026? (`0xd1796c09…`) | 22 YES, cost 19.78996516 | `second_leg_pending` |
| NATO x Russia military clash by December 31, 2026? (`0xf2bf0460…`) | 23 NO, cost 19.11889149 | `second_leg_pending` |

These three first legs and the three fill records existed before T0. `orders` in status `filled` stayed at 2 while `fills` and `stats.first_leg_fills` stayed at 3. That mismatch was already present at baseline and did not change.

## C. Scan statistics

Selection interval is 600 s. Six scans completed inside the supervised window. None failed. `consecutive_scan_failures` stayed 0. `gamma_error` stayed null. `clob_misses` stayed 0. No market was auto-added or removed.

The scan that finished at 01:12:56 UTC is pre-T0 baseline (766 discovered, 25 analyzed, 15 rejected, 0 adds) and is not included in the counts below.

| Finished (UTC) | Duration | Discovered | Analyzed | Rejected | Excellent | Good | Moderate | Adds |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 01:23:06 | 9.17 s | 766 | 25 | 14 | 0 | 0 | 11 | 0 |
| 01:33:15 | 8.85 s | 766 | 25 | 9 | 0 | 0 | 16 | 0 |
| 01:43:23 | 8.46 s | 766 | 25 | 9 | 0 | 0 | 16 | 0 |
| 01:53:32 | 8.76 s | 766 | 25 | 12 | 0 | 0 | 13 | 0 |
| 02:03:41 | 8.70 s | 766 | 25 | 14 | 0 | 0 | 11 | 0 |
| 02:13:51 | 10.09 s | 766 | 25 | 14 | 0 | 0 | 11 | 0 |

- Scan cycles in the window: **6**
- Duration average / min / max: **9.01 s / 8.46 s / 10.09 s**
- Gaps between successive finishes: about 608–610 s, which is the 600 s interval plus the scan’s own runtime. No skipped cycle.
- Auto-added markets: **0**
- Recent decision rows stayed `auto_add_skipped`, split between `hard_reject` and `tier_not_auto` (minimum auto tier is `good`; the analyzed batch was only `moderate` or `rejected`).
- Data-source errors: none recorded on these runs.

Worker paper ticks continued for the whole hour. Samples every 120 s showed `journal_newest` moving forward with no stall. Typical spacing inside the last 200 steps was about 9.9–10.0 s, consistent with `WORKER_POLL_SECONDS` default 8 s plus a short tick. The largest gap seen inside that rolling window rose to **20.1 s** at 02:04 UTC, in the same minute as the regime cancel described below, then the 10 s cadence resumed.

## D. Lifecycle audit

Chronological, only what actually happened.

### Before T0 (not counted as test activity)

Three unpaired first legs were already open. Five resting paper bids were already working (including a simultaneous YES 0.83 / NO 0.12 pair on `0x518c8de8…`, reserved 19.92 + 19.92). Merges: 0. Regime: `quiet`.

### 01:17–02:03 UTC — quoting, no new fills

Every two-minute sample kept the same three positions, the same three fills, and zero merges. Resting bids stayed open. Journal notes on each step (last 200 steps) were dominated by:

- second-leg size already covers unpaired inventory (no overbuy);
- opposite ask above `max_second_leg` (for example ask 0.961 vs cap 0.941, and ask 0.15 vs cap 0.13);
- no post-only price on one or both legs;
- YES spread too wide;
- tape prints older than the order (`print ts precedes order placement`), so they were not treated as fills.

At **01:33:55–01:34:05** the simultaneous YES bid on `0x518c8de8…` was replaced, not duplicated: `yes-125` at 0.83 went `cancel_pending`, then `yes-130` was placed at 0.85 for the same 24 shares. Reserved for that leg went from 19.92 to 20.40. Available fell by 0.48. Pair cost at the new bids was 0.85 + 0.12 = 0.97, still within `max_pair_cost` 0.98 and `min_net_edge` 0.01. The old order was not left open.

No second leg filled. The resting second-leg bids (NO on the two YES inventories, YES on the NATO NO inventory) were sized to the unpaired share count and were not crossed by a usable print.

### 02:03–02:12 UTC — regime change, cancel, and re-quote

`diagnostics` regime moved `quiet` → `trending` → `event` → `quiet` → `trending` → `quiet`.

At **02:03:47** all five resting bids were cancelled together (`yes-130`, `no-126`, `no-127`, `yes-128`, `no-129`). Over the next several ticks the worker placed and cancelled replacement bids, including another simultaneous pair on `0x518c8de8…` (YES 0.84 × 23 shares reserved 19.32, NO 0.10 × 200 shares reserved 20.00; pair cost 0.94). By **02:10:59** the book was back to five open paper bids and no `cancel_pending` leftovers.

This cluster is 22 place ids and 22 cancel ids in the in-window journal, and `orders_placed` / `cancelled` each rose by 23 from the T0 counters (126→149 and 119→142) before the stop. There was no second fill, no negative residual, and no stuck `cancel_pending`. `stats.cancel_reasons` barely moved (`execution_efficiency` 74→75, `stale` stayed 21), so these regime cancels are not reflected in that counter.

### What did not happen

- No new first-leg fill.
- No second-leg fill. The unpaired books stayed one-sided because the opposite ask was above the inventory cap, the post-only price was missing, or the existing bid already covered the unpaired size.
- No paired position.
- No merge eligibility and no paper merge.
- No auto-add.
- No manual order, no manual merge, no bankroll edit.

## E. Bugs and remediation

No production code, compose, or strategy parameters were changed. No runtime restart was required: the paper loop did not stall, data scans did not fail, and capital identity never broke.

### Observed during the hour (not patched)

**1. Regime flapping caused a cancel/replace burst. Severity: low. Trading impact: none in this hour.**

- Timestamp: 2026-12-07 02:03:47–02:10:59 UTC.
- Strategy `b6decc70-6819-421a-8482-6e20134b78ed`.
- Markets: `0x518c8de8…`, `0x1cea3bf2…`, `0xd1796c09…`, `0xf2bf0460…`.
- Evidence: journal place/cancel pairs above; regime field on successive samples; one ~20 s gap between paper ticks at 02:04; capital identity still 0; final pre-stop reserved equal to the sum of the five open `reserved_usd` values.
- Expected: an `event` regime cancels resting quotes, and a return to `quiet` may quote again. The burst matches that rule, repeated because the regime changed several times in a few minutes.
- Residual risk: repeated cancel/replace spends the reprice budget and can delay a fill. It did not double-fill or leak reserved cash.
- Local follow-up: replay this window (or a short synthetic book that oscillates across `trend_volatility` / `event_jump`) and check whether `detect_regime` plus `cancel_all` should debounce. Do not tune thresholds on production to force trades.

**2. Cancel classification is incomplete. Severity: low. Observability, not a fill bug.**

- `stats.cancelled` was 142 before the stop, while `cancel_reasons` summed to 96 (`execution_efficiency` 75 + `stale` 21).
- Every cancelled order had `cancellation_reason = null` (142 of 142).
- `diagnostics.last_cancellations` still carries some `execution_efficiency` reprice reasons, so the class is computed and then not stored on the order.
- Code to inspect locally: `RestingOrder.cancellation_reason`, `stats.cancel_reasons`, and the cancel path in `backend/src/gdsm/engine.rs` (`apply_cancels` / `cancel_meta`). Regime `cancel_all` should get an explicit reason as well.
- Repro: load this strategy’s engine state (or a fixture with a resting bid), run one reprice replace and one event `cancel_all`, and assert the order reason and the stats counter both move.

**3. Marks stayed unavailable while quotes were live. Severity: low.**

- `diagnostics.performance.marks_unavailable` was true on all 31 samples, including samples with five open bids.
- The skill says marks are omitted when books are missing, and they must not be invented. Quotes in the same hour required books, so either the mark path uses a stricter book check than quoting, or the flag is stuck.
- Local follow-up: `analytics::mark_inventory` against a snapshot from one of the quoted markets (`0x518c8de8…` at YES 0.84 / NO 0.10). Do not fabricate PnL in production.

### Runtime fixes

None. Capture was already stopped and was left stopped. The worker was not restarted. PostgreSQL was not restarted.

## F. Resource usage

Host CPU, RAM, swap, disk I/O, PostgreSQL connection count, and worker RSS were **not** readable: SSH to the production host was denied, and Coolify’s server page does not embed those metrics in the initial HTML.

What was measured from the API, every 120 s (31 samples, 01:17:57–02:18:14 UTC):

| Signal | Result |
|---|---|
| API `/health` | 200 on every sample, `database: true` |
| Health latency | 23–246 ms |
| GDSM detail latency | 204–391 ms |
| API errors | 0 |
| Worker restarts | none visible; journal timestamps stayed monotonic |
| Paper-tick gap | typical ~10 s; max 20.1 s at 02:04, then recovered |
| Capture process | `stopped` on every sample; `recording_active=false` |
| Historical replay | no active run |
| Extra diagnostic workers | none were started |

`historical-data` status also reports `degraded: true` while capture is intentionally stopped. That flag was not “fixed” by starting capture.

## G. Final safety state

- Live trading was not enabled. Account remains `paper` / `paper_trading`. `CONFIRM_LIVE_TRADING` in the Coolify compose was `false` at pre-flight and was not edited.
- Strategy `b6decc70-6819-421a-8482-6e20134b78ed` is **stopped**.
- Stop semantics were checked first: `POST …/stop` calls `release_orders`. It cancels resting paper bids and returns reserved cash to available. It does not delete fills, journal, or inventory, and it does not merge or unwind.
- Open paper orders after the stop: **none**. The five bids that were open at 02:18 UTC were cancelled by that stop. Their reserved 45.67 is back in available.
- Unpaired inventory is unchanged (20 YES, 22 YES, 23 NO on the three markets above), still `second_leg_pending`.
- The production worker process was not restarted. With the strategy stopped, it should not place further GDSM paper bids for this id. A second GDSM strategy was not created. Copy-trading strategies: 0.
- Historical capture V1/V2 was stopped at the start and was still stopped at the end (`supervisor_desired=stopped`, `capture_process_running=false`).
- No bankroll, threshold, subscription, or watchlist change.

Side effect outside trading state: the production dashboard refresh session that was already present in the local browser was rotated so the API could be read. If `https://pommarket.pomvix.com` or the admin console asks for a sign-in, that is this session rotation, not a password change. No password was set or reset.

## H. Recommendations

1. Leave this strategy stopped until you explicitly want another paper session. Start the same id (`b6decc70-6819-421a-8482-6e20134b78ed`) through the usual API or UI. Do not create a second GDSM row.
2. Local code task: persist `cancellation_reason` and make `stats.cancel_reasons` include regime `cancel_all`, using the 02:03–02:10 UTC journal as the fixture. Do not patch this on the server.
3. Local code task: decide whether quiet/trending/event should debounce before `cancel_all`, given several regime flips in eight minutes with no fills.
4. Local code task: explain `marks_unavailable=true` while resting bids are open, without inventing marks when the book is actually missing.
5. Pre-existing, unchanged this hour: `filled` order rows (2) vs fill records / `first_leg_fills` (3). Worth a read-only reconciliation locally; do not delete rows to make the counts match.
6. Give the operator SSH (or a read-only metrics endpoint) if the next supervised run must include host CPU, RAM, swap, and `docker ps` proof of a single worker. This run could not inspect the host.

## Safety checks that blocked nothing

Pre-flight did not find a live-trading flag, a second GDSM worker in the journal, a capital-identity break, or a running capture. The hour was therefore observed rather than aborted. The strategy was stopped at the end because there was no separate approval to leave it running.
