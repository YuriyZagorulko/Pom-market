# POM Market: Local Paper Bot Launch Report

**Date:** 2026-12-10.
**Scope:** local paper-trading only. Nothing was committed, pushed, merged or deployed, and production was not accessed.

## 1. Launch verdict: RUNNING

The corrected bot runs as a single worker, `pom-market-worker-1`, from image `pom-market-backend:gdsm-final-941bcf1ae11b-d3cd0a92cebe`. That image was built from the exact current working tree.

The verdict is based on the running worker, not on a successful container start:

- It holds the only trading lease.
- Startup reconciliation passed for 5 of 5 accounts.
- In the observation window (08:14:29–08:30:42 UTC) it ran 37 paper loops, all with `ok=true`, across all four strategies.
- Accounting reconciles to the cent.

**Restart during launch.** The machine froze and was restarted by the owner about 50 s after the first start (08:01:10 UTC).

- The previous boot's journal ends at 08:01:44 UTC, with no out-of-memory, kernel or I/O error.
- The worker and its database came back on their own at 08:14:27 UTC, through the restart policies set at launch.
- An earlier freeze or reboot (about 05:26 UTC) happened before this work started.
- The worker uses about 280–330 MB and 8–13 % CPU. The freeze is not attributed to it, but it is unexplained (§15).
- A per-minute host monitor now runs (§14).

## 2. Git branch, commit and working tree

| | |
|---|---|
| Branch | `feature/gdsm-adaptive-unpaired` |
| HEAD | `941bcf1ae11bb905a40615c358b7bb54a2a0795b` ("WIP") |
| Working tree | **Dirty**: 158 `git status` entries of uncommitted work. Nothing was committed, stashed, reset or checked out. |
| Build-input fingerprint | `d3cd0a92cebe`: sha256 of `git diff -- backend prototype/capture-v2` plus every untracked file under those paths. Identical before and after the build. |

The build inputs come from the Dockerfile: `backend/` (src, migrations, migrations-capture-v2, tests, build.rs, Cargo files) and `prototype/capture-v2/`.

Relevant changed files, all uncommitted:

- `backend/src/gdsm/{engine,residual,inventory_lifecycle,exposure,store,mod,adaptive_integration,corrections_scenarios,…}.rs`
- `backend/src/historical_backtest/{execute,replay,v2_source}.rs`
- `prototype/capture-v2/src/{collector,store,service}.rs`

The full inventory is in `reports/gdsm/PAPER-STRATEGY-CORRECTIONS-REPORT-2026-12-10.md` §13.

## 3. Proof that the worker runs the corrected source

**1. Image label.** The worker's container runs image `sha256:705425d1228f…`. Its labels are:

- `io.pommarket.source.identity` = `941bcf1ae11b+feature/gdsm-adaptive-unpaired+d3cd0a92cebe`
- `org.opencontainers.image.revision` = `941bcf1ae11bb905a40615c358b7bb54a2a0795b`
- `org.opencontainers.image.created` = `2026-12-10T07:51:26Z`

**2. Binary identity.** In the running container, `/usr/local/bin/pom-worker` has sha256 `eacd759f4f49cab72c3cff10e1d78e6a5237da37cc2d0108dfd3cd63b975361d`. The previous worker's binary was `487a7447…`. PID 1 is `pom-worker`.

**3. Correction-specific strings.** These strings exist only in the corrected code. They are present in the new binaries and absent from the old image.

| String (feature) | old `pom-worker` | new `pom-worker` | new `pom-clob-capture` |
|---|---|---|---|
| `adaptive decision changed to` (SELL→HOLD cancels the exit ask) | 0 | 1 | – |
| `exit ask withdrawn, no replacement sale` (no forced sale) | 0 | 1 | – |
| `REJECT_QUOTE_SHARED_EXPOSURE` (owner-wide caps) | 0 | 1 | – |
| `gdsm_shared_exposure:` (owner-wide advisory lock) | 0 | 1 | – |
| `print_price` (fill at our limit, print kept for audit) | 0 | 2 | – |
| `outage_seq` (V2 recorder gap-marker fix) | 0 | 0 | 1 |

**4. Behaviour at runtime.** The log shows the new startup sequence: lease acquired, startup reconciliation, Smart replacement settings per strategy.

**Not identifying.** The worker logs `revision="gdsm-stale-isolation-v1"`, and the lease `version` is `0.1.0+gdsm-stale-isolation-v1`. That is a stale source constant, not a build identity. Use the image label and binary hash above.

**Not in this runtime.** The recorder fix is in `pom-clob-capture`. The capture service was not started and its configuration was not changed (§10).

## 4. Images and containers

| | |
|---|---|
| Running worker | `pom-market-worker-1`, created 2026-12-10T08:01:10Z, started 08:14:27Z after the reboot |
| Run settings | restart `unless-stopped`, user `nobody`, network `pom-market_default` |
| Image | `pom-market-backend:gdsm-final-941bcf1ae11b-d3cd0a92cebe` |
| Image ID | `sha256:705425d1228f4dab44c5955eda9717e0bc9c5430d71d204551eafb5832dcf054` (local build, no registry digest) |
| Build | `docker build -f docker/backend.Dockerfile` from the working tree (`cargo build --release --locked`), image written at 08:00:47Z |
| Database | `pom-market-postgres-1` (`postgres:16-alpine`), volume `pom-market_postgres-data`. Restart policy changed from `no` to `unless-stopped`, because it did not come back after the earlier reboot |
| API | Not running. The bot does not need it. To use the UI, start `pom-api` from the same image; do not use the old `pom-market-api-1` (`pom-market-api-dev`) |

Launch command:

```
docker run -d --name pom-market-worker-1 --network pom-market_default --restart unless-stopped \
  --user nobody --env-file .env pom-market-backend:gdsm-final-941bcf1ae11b-d3cd0a92cebe pom-worker
```

## 5. Database and environment

- **Database.** `pommarket_freshness` on `pom-market-postgres-1`, the same database the previous paper worker used. The bot continues the existing paper books from 2026-12-09.
- **Migrations.** Ledger head 72 before and after. The worker logged `migration ledger verified migration_head=72`, and no migration was applied.
- **Backup before the switch.** `backups/pommarket_freshness-pre-final-worker-20261210T075253Z.dump`:
  - 189,178,088 B, mode 600, sha256 `cafbda5255d04d4996e003e638a1402759a5261146e1e53e14b8cbf513cfca3c`;
  - verified by a full `pg_restore --exit-on-error` into a separate offline server;
  - restored and live copies matched: journal 23,020 rows, 5 strategies, head 72, and an equal md5 over every strategy's config and engine state.
- **Environment.** The repository `.env`, unchanged. All three database URLs point to `postgres:5432/pommarket_freshness`.

## 6. Isolation from the ongoing validation

The ongoing recording and replay validation does not use this database or any container. Its pieces are:

- **Recorder.** A standalone process (`reports/validation/final-2026-12-10/bin/v2live`) that writes a scratch V2 store under `reports/validation/final-2026-12-10/rec/`. It reads only the public market socket.
- **Configs.** Exported read-only (`SET default_transaction_read_only=on`) into JSON files.
- **Replay.** Runs offline from those files.

None of these was stopped, restarted or shared with the bot. The disposable test databases used earlier were removed after the tests (§10).

## 7. Live trading is disabled

- `.env`: `CONFIRM_LIVE_TRADING=false`. The worker logged `confirm_live_trading=false` at both starts.
- All 5 `trading_accounts` are `operating_mode = paper_trading`, and `live_confirmed_at` is NULL on all of them.
- GDSM has no exchange order path. Fills are simulated (paper) from public books and prints.
- No live credentials were added or enabled, and no environment value was changed.

## 8. Strategies and loaded configuration

| ID | Strategy | Event cap | Outcome cap | Pair ceiling | Min edge | Adaptive | Replacement |
|---|---|---|---|---|---|---|---|
| `fb9146a9-a54a-46af-bcb0-28d9d0f99a6d` | GDSM six-hour supervised paper | 3000 | 2000 | 0.98 | 0.01 | – | smart |
| `87817b14-d079-47d4-9228-b8cae0eb14d2` | GDSM V2 paper throughput | 3000 | 2000 | 0.98 | 0.01 | – | smart |
| `19bcaa7c-82d6-4935-a8cf-3f6815942bcb` | GDSM V3 paper execution | 3000 | 2000 | 0.98 | 0.01 | – | smart |
| `ba76af44-ac68-4757-8189-debf75b55c00` | GDSM adaptive unpaired conservative | 3000 | 2000 | 0.98 | 0.01 | conservative | smart |

- The event cap is `max_event_group_unpaired_usd` and the outcome cap is `max_unpaired_per_market_usd`.
- Each strategy has bankroll $10,000, on its own paper account.
- The caps are explicit values in each stored config, not defaults. `shared_event_exposure_usd` and `shared_outcome_exposure_usd` are unset, so the owner-wide checks use exactly these values.
- No configuration was edited. The full configs are in `reports/validation/final-2026-12-10/live-configs.json`.
- The fifth strategy, "Geopolitical Dual-Sided + Merge" (`71c74b8d-…`), is a draft on a separate owner and does not trade.

## 9. Containers and images removed

The old worker was **retained**, not removed (§10). It was stopped (`docker stop -t 60`, exit 137, the known shutdown behaviour of that binary), set to `restart=no`, and renamed to `pom-market-worker-1-pre-final`. It never reached its database after the earlier reboot, so it placed no trades while it was being replaced.

**Removed: 9 stopped worker generations.** Each was:

- exited;
- not part of compose;
- without mounts;
- running `pom-worker` from an older image;
- superseded by later generations.

Six still had `restart=unless-stopped`, a duplicate-worker hazard.

- `pom-market-worker-1-pre-clock-fix`
- `pom-market-worker-1-pre-closure`
- `pom-market-worker-1-pre-discovery`
- `pom-market-worker-1-pre-reliability`
- `pom-market-worker-1-pre-smart`
- `pom-market-worker-1-smart-v1`
- `pom-market-worker-1-smart-v2`
- `pom-market-worker-v2-held`
- `pom-market-worker-v3-held`

**Removed: 8 images whose only user was one of those containers.**

- `gdsm-stale-isolation-f22e206f2ff1` (`1adbc100ff0a`)
- `local-gdsm-adaptive` (`faef7599591a`)
- `gdsm-clock-quiet-941bcf1ae11b-68120202` (`e2b969567ab9`)
- `gdsm-market-reliability-…-0f20f53cf412` (`6653ae5384a1`)
- `gdsm-smart-replacement-…-ae92dc519aca` (`70b8efaa5f7e`)
- `gdsm-smart-replacement-…-eb6122e27777` (`dd21bb2c620e`)
- `local-gdsm-v2` (`2158d2f599d6`)
- `local-gdsm-v3` (`8ce450d35212`)

**Removed: my own disposable test resources.** Cleanup followed §14 of the corrections report:

- `pomtest-disposable-pg`, `pomtest-claude-5541`, `pom-rc-pg`;
- network `pomtest-disposable-net`;
- my offline snapshot server `pomtest-snapshot-pg` and its copied volume `pomtest-snapshot-data`.

Other notes:

- No database volume, capture data, recording or user data was deleted, and no prune command was used.
- Disk free went from 19 GB to 25 GB.

## 10. Containers and images retained

| Retained | Reason |
|---|---|
| `pom-market-worker-1-pre-final` + image `gdsm-lifecycle-941bcf1ae11b-71643fbedf68` | Rollback. Stopped, `restart=no`. It works with this database (head 72) |
| `pom-market-postgres-1`, volume `pom-market_postgres-data` | The bot's database |
| `pom-market-worker-dev-held`, `pom-market-api-1`, `pom-market-admin-1`, `pom-market-user-1`, `pom-market-historical-replay-worker-1`, `*-e2e-1`, `pommarket-*` | Compose-managed dev or e2e services with source mounts. Purpose is not fully certain, so left alone. All stopped |
| `pom-market-capture-clob-capture-1` | Recorder configuration must not change. Stopped, untouched |
| `pom-gdsm-closure-gate`, `pom-gdsm-restart-gate` and their images | Earlier validation gate runs. The `gdsm-closure-gate` image is still referenced. Kept as uncertain |
| `pomtest-pg5440/5541/5542`, `pom-disp-readiness` | Created by other sessions. Not mine |
| `pomlead-*`, `pomvix-*`, `gadgeto-*`, others | Unrelated projects |

## 11. Health check, 08:14:29 → 08:30:42 UTC (16 min after the restart)

| Check | Result |
|---|---|
| Container | running, 0 restarts since 08:14:27 (the reboot is the only restart) |
| Trading lease | 1 active lease (`trading`, instance `750eca4a-…`). Heartbeat 1.4 s old at the check, expiry rolling 30 s ahead |
| Lease events (last 30 min) | `acquired` ×2 and `startup_reconciled` ×2: one each for the pre-freeze and post-reboot starts. No contention, no fencing errors |
| Migrations | ledger verified, head 72, nothing applied |
| Startup reconciliation | `accounts_ok=5, accounts_failed=[]` at both starts |
| Paper loop | 37 loops, all `ok=true`. Loop time median 17.0 s, min 16.2 s, max 30.8 s, roughly every 26 s |
| Strategies | 37 ticks each for all four strategies |
| Market data | `misses=0` on every tick, `trade_errors=0`. RTDS connected |
| Runtime reconciliation | `ok` on all 5 accounts at 08:30:33 |
| Cash identity (bankroll + realized = available + reserved + invested) | difference exactly 0 on all four |
| Reserved cash | equals the sum of live buy reservations on all four (428.451 / 657.917 / 438.379 / 353.470) |
| Duplicate live orders (market, leg, side) | 0 |
| Live orders | six-hour 14, V2 19, V3 12, adaptive 10 (some cancels pending) |
| Owner-wide exposure | max event $315.30 (Pedro Sánchez) vs cap $3,000; max outcome $120.00 vs cap $2,000 |
| Fills since launch | 0 in the window (normal for quiet geopolitical books). Lifetime fills 12 / 8 / 9 / 13, 1 merge, V2 realized +$2.02 |
| Panics, lease loss, reconciliation failures | 0 |
| Production connections | none. The only database is the local `postgres` container. Outbound traffic goes to public Polymarket CLOB, Gamma, Data API and RTDS |
| Resource use | worker 280–330 MiB, 8–13 % CPU; database about 100 MiB |

## 12. Heartbeat and loop statistics

These are the window figures. Recompute them later with the commands in §14.

- Heartbeat: the lease row's `heartbeat_at` advances every few seconds, and `expires_at` = heartbeat + 30 s.
- Loop: `gdsm paper loop elapsed_ms=… ok=true` about every 26 s; 37 in 16 minutes.

## 13. Errors and warnings

- **1 WARN per start:** `released selection scans orphaned by a previous worker recovered=1`. This is expected: the previous instance stopped mid-scan.
- **No ERROR lines.**
- **Unresolved: the host freeze at about 08:01:50 UTC** (§1, §15).
- **Unresolved, low: revision string.** The `revision` constant does not identify the build (§3).

## 14. How to inspect the running bot later

```
# container, image, restarts
docker inspect -f '{{.State.Status}} {{.State.StartedAt}} restarts={{.RestartCount}} {{.Config.Image}}' pom-market-worker-1
docker exec pom-market-worker-1 sha256sum /usr/local/bin/pom-worker   # expect eacd759f…

# logs: loop health, warnings, errors
docker logs --since 1h pom-market-worker-1 2>&1 | grep -E 'paper loop|WARN|ERROR' | tail -50

# read-only database checks (no writes; no credentials printed)
reports/validation/final-2026-12-10/lq.sh -c "select * from worker_leases" \
  -c "select s.name, r.reconciliation_status, r.live_orders, r.observed_at from account_trading_runtime r join gdsm_strategies s on s.trading_account_id=r.trading_account_id"

# host load / memory history (one line per minute)
tail -20 reports/validation/final-2026-12-10/host-monitor.log
```

**Rollback:**

1. `docker stop -t 60 pom-market-worker-1`.
2. Optionally restore the pre-final dump.
3. `docker start pom-market-worker-1-pre-final`, after setting its restart policy if needed.

## 15. Remaining risks and limitations

1. **Unexplained host freeze.** The last journal line was 34 s after the first worker start. The worker's footprint is small, and a similar reboot occurred earlier without this work. The host monitor will show whether load or memory rises before any further freeze.
2. **The bot continues existing books.** Orders and positions opened by earlier binaries are now managed by the corrected code. Startup reconciliation accepted them, but their entry decisions were made under the old rules.
3. **Compose services could start a second worker.** `pom-market-worker-dev-held` (dev watch) and the compose `worker` service are retained. `docker compose up` could start another worker. Lease fencing should keep it from trading, but avoid compose until this run is reviewed.
4. **The revision constant is stale** (§3). Identify the build by the image label and binary hash.
5. **No new fills in the first 16 minutes.** Execution behaviour still has to be judged over the observation period.
6. **The corrections are uncommitted.** The image is reproducible only from this working tree, fingerprint `d3cd0a92cebe`.
