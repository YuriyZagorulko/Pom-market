# Netanyahu capture — read-only verification attempt

**Date:** 2025-12-05 (local agent)  
**Constraint:** No production mutations; no data copy.

---

## 1. Verdict

**NOT_AVAILABLE (verification incomplete)**

Production capture **could not be read** from this environment:

| Channel | Result |
|---------|--------|
| SSH `146.158.30.138:22602` | `Permission denied (publickey)` for `yuri`, `root`, `deploy`, `ubuntu` |
| `GET https://pommarket-api.pomvix.com/health` | `200` — API up |
| `GET /api/v1/historical-backtests/catalog` | `401` authentication required |
| `GET /api/v1/historical-data/status` | `401` authentication required |
| Local mount paths | All missing (see sign-off report §B) |

Therefore **condition-level coverage, snapshot counts, gaps, and export size on production disk are unknown** until an operator runs host read-only checks or provides authenticated catalog API access.

This is **not** proof that capture is absent on the VPS — only that **this diagnostic could not inspect it**.

---

## 2. Production capture path and mount (documented design)

From `docs/PRODUCTION_DEPLOYMENT.md`, `docs/deployment/CLOB_COOLIFY_STORAGE.md`, `docker-compose.prod.yml` / `docker-compose.capture.yml`:

| Item | Value |
|------|--------|
| Host HDD UUID | `2074496e-f50e-431a-a74d-1abe609ee656` |
| Host mount | `/mnt/pommarket-clob` (expected **ext4**) |
| Host capture root | `/mnt/pommarket-clob/market_capture` |
| Host marker | `/mnt/pommarket-clob/market_capture/.pommarket_hdd_mounted` |
| **clob-capture** container `CLOB_CAPTURE_DATA_DIR` | `/data/market_capture` (RW, mount guard) |
| **api** / **worker** container `CLOB_CAPTURE_DATA_DIR` | `/data/market_capture` (RO bind, `CLOB_CAPTURE_CATALOG_READ_ONLY=1`) |
| Compose bind source | `${CLOB_CAPTURE_HOST_DATA:-/mnt/pommarket-clob/market_capture}` |

**Capture container** is **not** in Coolify prod compose; started via `scripts/clob-capture-up.sh` on the capture/VPS host (`docs/PRODUCTION_DEPLOYMENT.md` §5).

**Read-only host preflight (no writes):** `bash scripts/clob-capture-hdd-check.sh`

---

## 3. Target condition ID

**Full condition ID (from sign-off + tests):**

`0x1cea3bf2fbcf0d8919909e902c86c7e19db01e868053c991490831f097b54538`

**Public market metadata (Polymarket Gamma, not capture proof):**

| Field | Value |
|-------|--------|
| Question | Netanyahu out by December 13, 2026? |
| Gamma `startDate` | `2026-11-30T10:35:17Z` |
| Gamma `endDate` | `2026-12-14T04:59:00Z` |
| CLOB token IDs (Yes, No) | `47385390355273918506324603343291423294610159616934753374647367784090246034647`, `43628462062010967224279747521597551249938362064975384257086943173473915088931` |

---

## 4. Requested replay window (project records)

**The sign-off report does not define UTC `from` / `to` for the Netanyahu incident.**

It specifies only a **logical** span ([`GDSM_LIFECYCLE_SIGNOFF_REPORT.md`](GDSM_LIFECYCLE_SIGNOFF_REPORT.md) §B):

> RunSpec window covering **first NO fill** through **YES churn** and **residual timeout** (172800s).

**Anchored facts from project records (not a full UTC window):**

| Source | Timestamp / note |
|--------|------------------|
| Production GDSM audit | **2026-12-05** (sign-off baseline commit `8d29430`, skill changelog) |
| `second_leg_timeout_secs` | **172800** (48h) — replay should extend through timeout after `unpaired_since` |
| Market title “Dec 13, 2026” | Resolution **deadline**, not the audit calendar day |
| Gamma `endDate` | `2026-12-14T04:59:00Z` — market close, not incident start |

**To set exact UTC bounds without guessing:** read production `gdsm_strategies.engine_state` / order audit for this `condition_id` at audit time (first NO fill `placed_ts` / `first_fill_ts`, last YES cancel, residual transition), then add **+172800s** for timeout coverage.

Until those timestamps exist, **December 13 UTC calendar bounds cannot be asserted from the repository alone.**

---

## 5. YES/NO coverage, counts, gaps

**On production disk:** not measured (access blocked).

**After access — catalog checks (read-only):**

1. `jq` market entry in `catalog/index.json` → `markets["0x1cea3bf2…"]`:
   - `tokens` for both CLOB token IDs
   - `min_ts_ms`, `max_ts_ms`, `events`, `books`, `gaps`, `l2_ready`, `manifest_ok`
2. Preflight API: `POST /api/v1/historical-replay/preflight` with condition filter + resolved `from_ms` / `to_ms` (auth required).
3. Do **not** treat `l2_ready: true` alone as window replayable — confirm segment contributions overlap the replay interval and `gaps == 0` (or `GapAware` policy) for that window.

---

## 6. Local Historical Replay minimum files

From `backend/src/historical_backtest/catalog.rs` and historical-data skill:

| Required | Purpose |
|----------|---------|
| **`catalog/index.json`** at capture root | Segment index + per-market/per-token aggregates |
| **Confirmed segment pairs** | Each `*.parquet` + sibling `*.manifest.json` (`confirmed: true`, `sha256` matches Parquet) |
| **Full capture root tree** | Mount guard + replay both expect catalog at root — **subdirectory-only export is insufficient** unless index is regenerated locally with same paths |

Loader: `historical_backtest::load_events` / `list_sorted_parquet_paths_for_filter` — only **catalog-matched, manifest_ok** segments for the condition and time filter.

Optional: Postgres catalog rows (watchlist metadata) — **not** a substitute for Parquet on disk for replay execution.

---

## 7. Export size and safe transfer (recommendation only — not executed)

**Scope for one market + bounded window (once UTC range known):**

1. On host (read-only inspection first):
   ```bash
   ROOT=/mnt/pommarket-clob/market_capture
   CID='0x1cea3bf2fbcf0d8919909e902c86c7e19db01e868053c991490831f097b54538'
   python3 - <<'PY'
   import json, sys
   root=sys.argv[1]; cid=sys.argv[2].lower()
   c=json.load(open(f"{root}/catalog/index.json"))
   m=c.get("markets",{}).get(cid) or c.get("markets",{}).get(cid if cid.startswith('0x') else '0x'+cid)
   print(json.dumps(m, indent=2)[:8000] if m else "MARKET_NOT_IN_CATALOG")
   PY "$ROOT" "$CID"
   ```
2. List segment paths whose contributions include `$CID` and overlap `[from_ms, to_ms]` (catalog `contributions` / `data_start_ms` / `data_end_ms`).
3. **Export set:** `catalog/index.json` **or** a fresh index built from exported segments only (heavier) + listed `parquet` + `manifest.json` files preserving relative paths under `market_capture/`.

**Size estimate:** **unknown** until segment list for the window is computed (typically MB–GB per day per active token for L2).

**Safe transfer (read-only export):**

- `rsync -aH --numeric-ids` from host path to dev machine **copy only**; do not delete/rotate on source.
- Verify each file: manifest `sha256` == `sha256sum` of Parquet (same rule as `refresh_catalog` / `seal_segment`).
- Set local: `export CLOB_CAPTURE_DATA_DIR=/path/to/market_capture`
- Run preflight + `capture_data_inventory_for_signoff` test.

**Approved mechanisms:** operator SSH + `rsync`/`scp`; RO bind to analyst machine; **not** mutating production mounts or enabling new public endpoints.

---

## 8. Blockers and integrity concerns

1. **No production shell access** from dev agent — primary blocker.
2. **Catalog HTTP requires auth** — cannot query `l2_ready`/gaps remotely without session.
3. **Replay UTC window unset in git** — need DB/audit timestamps before claiming December coverage.
4. **`l2_ready` vs window** — catalog flag is necessary but not sufficient for incident window replay.
5. **Capture process** may be on same VPS or separate “capture host” (`PRODUCTION_AGENT_RUNBOOK.md`) — verify both app RO mount and `clob-capture` writer health.
6. **Disk full / missing HDD** — if `clob-capture-hdd-check.sh` fails, tape may be stale or on wrong volume.

---

## 9. Operator read-only checklist (awaiting approval)

Run on **VPS / capture host** with production SSH key (port **22602**):

```bash
bash scripts/clob-capture-hdd-check.sh
df -h /mnt/pommarket-clob
findmnt -T /mnt/pommarket-clob/market_capture
docker ps --format 'table {{.Names}}\t{{.Status}}\t{{.Image}}' | grep -E 'clob-capture|api|worker'
docker inspect <api-or-worker-container> --format '{{json .Mounts}}' | python3 -m json.tool | grep -A3 market_capture
test -f /mnt/pommarket-clob/market_capture/catalog/index.json && wc -c /mnt/pommarket-clob/market_capture/catalog/index.json
```

Then authenticated API or `jq` on catalog for condition `0x1cea3bf2fbcf0d8919909e902c86c7e19db01e868053c991490831f097b54538`.

**No commit/push/deploy performed.**