# Historical Replay — HDD performance procedure (capture host)

**Purpose:** measure Historical Replay's fast path and the explicit integrity check against the
**real** capture archive, without disturbing capture or a running replay. Nothing here is a
release gate; it produces the numbers that the release report must quote for production-scale
data.

**Do not run this while capture is writing or a replay is running.** Agree on a window first
(see § "Safety"). Local/synthetic numbers come from
`backend/tests/historical_replay_catalog_perf.rs` and must never be reported as HDD numbers.

---

## 1. What gets measured

| Metric | Source |
|---|---|
| Segment count, total bytes | `catalog.segments` (index) and `du -sb` |
| Catalog Validation | `historical_backtest::validate_for_replay` (footers only, 0 hashed bytes) |
| Replay preparation → first event | `MergedReplayEvents::open` + first `next()` |
| Integrity Check (hashing) | `historical_data::integrity::scan_archive` |
| Integrity Check (reuse, unchanged) | same scan with stored state (expect ~0 bytes read) |
| Peak RSS | `/proc/self/status` `VmHWM` |
| Disk I/O | `/proc/<pid>/io` (`read_bytes`, `rchar`) around each phase |

The automated harness is `backend/tests/gdsm_replay_production_perf.rs` (self-skips with an
explicit message when `POM_REPLAY_PERF_DIR` is absent) plus
`backend/tests/historical_replay_catalog_perf.rs` (`POM_PERF_MARKETS`) for the fast-path
breakdown on any archive-sized tree.

## 2. Safety rules

1. Confirm capture is idle for the window: `curl -s http://127.0.0.1:PORT/health` on the
   supervisor and check `clob_capture_health` / `supervisor_desired`.
2. Confirm no replay run is `running`: `select count(*) from gdsm_replay_runs where status='running';`
3. Prefer a **read-mostly** run: the harness only reads Parquet, but `refresh_catalog` rewrites
   `<root>/catalog/index.json` (idempotent metadata). If even that is unacceptable, run against a
   copy or `rsync` snapshot of one or two market directories.
4. Run under `nice -n 19` and, where available, `ionice -c3` so capture keeps priority.
5. Never `DELETE`, re-seal or rewrite archive files during the measurement.

## 3. Commands (capture host)

```bash
# 0. Snapshot facts first (cheap, no Parquet reads)
export PERF_ROOT=/var/lib/pommarket-capture      # adjust to the mounted archive
find "$PERF_ROOT" -name '*.parquet' | wc -l
du -sb "$PERF_ROOT"

# 1+2. Catalog + validation + replay prep + integrity (single binary, prints a table)
cd backend
nice -n 19 ionice -c3 env \
  POM_REPLAY_PERF_DIR="$PERF_ROOT" \
  cargo test --release --test gdsm_replay_production_perf -- --ignored --nocapture

# 3. Fast-path breakdown on the same tree (optional, cheap)
nice -n 19 env POM_PERF_MARKETS=200 \
  cargo test --release --test historical_replay_catalog_perf -- --nocapture

# 4. Disk I/O for one phase (optional): wrap the run and read /proc/<pid>/io before/after
```

Record, per run: segment count, total bytes, wall time for each phase, `read_bytes` delta,
`VmHWM`, and `integrity_hashed_bytes` (must equal the bytes of new/changed files, not the whole
archive on a reuse run).

## 4. Expected shape (acceptance, not a promise)

* Catalog Validation reads only Parquet footers (`catalog_validation_probe().0 == scoped_files`)
  and hashes **0** bytes (`archive_hash_probe()` unchanged).
* Replay preparation reads each scoped segment **once** (no separate hashing pass).
* Integrity reuse run reads ~0 bytes when nothing changed; a full run reads exactly the archive.
* Peak RSS stays flat as the archive grows (streaming; no whole-tape `Vec`).

## 5. Reporting

Copy the numbers into the release report under "performance", and state explicitly which rows
came from the **real HDD archive** and which were synthetic. Do not extrapolate HDD seek costs
from SSD/tmpfs measurements.
