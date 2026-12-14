# Historical Data Recording — reference

Quick map for agents. Normative rules live in [SKILL.md](./SKILL.md).

---

## Code map (Rust)

| Area | Path |
|------|------|
| Capture V2 crate (event, store, catalog, compaction, status, collector, replay) | `prototype/capture-v2/src/` |
| V2 replay source adapter | `backend/src/historical_backtest/v2_source.rs` |
| Module root | `backend/src/clob_capture/mod.rs` |
| WebSocket loop | `backend/src/clob_capture/drive.rs` |
| Subscribe / parse / facts | `backend/src/clob_capture/logic.rs` |
| Parquet writer | `backend/src/clob_capture/parquet.rs` |
| Manifests, checkpoint, reconcile | `backend/src/clob_capture/recovery.rs` |
| Gap reason codes | `backend/src/clob_capture/gap_reasons.rs` |
| HDD mount guard | `backend/src/clob_capture/mount_guard.rs` |
| DB settings, health, gaps, segments | `backend/src/clob_capture/store.rs` |
| Non-CLOB archives + chain checkpoint | `backend/src/clob_capture/archive.rs` |
| Per-market retention execution | `backend/src/clob_capture/market_data_store.rs`, `historical_data/retention.rs` |
| Capture binary | `backend/src/bin/clob_capture.rs` |
| Supervisor binary | `backend/src/bin/capture_supervisor.rs` |
| Supervisor reconcile / HDD / docker | `backend/src/capture_supervisor/reconcile.rs`, `hdd.rs`, `docker.rs` |
| Recording phase gates | `backend/src/capture_supervisor/gate.rs` |
| Historical Data compose (status) | `backend/src/historical_data/compose.rs` |
| Start/stop recording | `backend/src/historical_data/recording.rs` |
| Recording events DB | `backend/src/historical_data/recording_events.rs` |
| Supervisor HTTP client | `backend/src/historical_data/supervisor_client.rs` |
| HTTP routes | `backend/src/api/historical_data_http.rs`, `clob_capture_http.rs` |
| Catalog (metadata-only index) | `backend/src/historical_backtest/catalog.rs` |
| Replay-scoped catalog validation | `backend/src/historical_backtest/catalog_validation.rs` |
| Explicit archive integrity check | `backend/src/historical_data/integrity.rs` |
| Streaming segment reader / identity | `backend/src/historical_backtest/segment_stream.rs` |
| Event tape + order | `backend/src/historical_backtest/replay.rs` |
| Replay integrity modes | `backend/src/historical_backtest/replay_integrity.rs` |
| GDSM on tape | `backend/src/historical_backtest/execute.rs` |
| Historical replay worker | `backend/src/historical_replay/worker.rs` |
| Shared Admin UI | `packages/historical-data-ui/src/historical-data-app.tsx` |
| Integrity UI panel | `packages/historical-data-ui/src/integrity-panel.tsx` |
| Admin pages | `apps/admin/src/app/historical-data/` |

---

## Binaries and ports

| Binary | Typical role |
|--------|----------------|
| `pom-capture-supervisor` | Host HTTP `CAPTURE_SUPERVISOR_BIND` (default `127.0.0.1:9471`) |
| `pom-clob-capture` | Long-running ingest; DB heartbeat to `clob_capture_health` |
| `pom-api` | Proxies recording start/stop to supervisor |
| `pom-worker` | `historical_replay::tick_replay_runs`, optional watchlist retention |

Supervisor routes: `GET /health`, `GET /status`, `POST /start`, `/stop`, `/reconcile` (Bearer token).

---

## On-disk layout (CLOB — Capture V2 only)

Root: `CLOB_CAPTURE_DATA_DIR` / `resolve_capture_dir()` — production host path documented in [docs/PRODUCTION_DEPLOYMENT.md](../../../docs/PRODUCTION_DEPLOYMENT.md).

Capture V1 layout (`v1/provider=.../dataset=l2_capture/...`) is permanently retired; do not read, recreate or add compatibility for it. The active Capture V2 store lives under `<capture dir>/v2`:

```
{capture_dir}/v2/
  catalog.jsonl                  # reader index (published catalog; compaction replaces atomically)
  status.json                    # recorder lifecycle + heartbeat + counters
  ingest.wal, wal.ckpt, wal.durable
  book-checkpoint.json
  part-cursor.json
  retired.jsonl, retention.kept_from
  verified.jsonl
  dedup/                         # generations.json, gen-YYYYMMDD.log/.frozen
  capture_v2/
    date=YYYY-MM-DD/shard=NN/part-<NNNNNN>.parquet
    ...                          # each authoritative part has a .seal.json beside it
```

The authoritative record is `.seal.json` plus the Parquet it names; `catalog.jsonl` is the reader index. The recording market set is owned by Capture V2/Historical Data (`clob_capture_watchlist`, `record_enabled`), independent of GDSM/strategy Universe and worker state. Archive datasets (leaders, RTDS, etc.) use separate archive paths/checkpoints — separate from CLOB WS.

---

## Key PostgreSQL objects

| Object | Role |
|--------|------|
| `clob_capture_settings` | Global enable + `supervisor_*` desired state |
| `clob_capture_health` | Connection status, heartbeats, `disk_warning` |
| `clob_capture_watchlist` | Catalog + per-market `record_enabled`, retention columns |
| `clob_capture_subscriptions` | Active token targets |
| `clob_capture_gaps` | Interruptions; `normalized_reason`, recovery/backfill columns (migration `0064`) |
| `clob_capture_segments` | DB mirror of sealed segments |
| `historical_data_audit` | Admin audit trail |
| `capture_recording_events` | Durable recording lifecycle for Admin (migration `0064`) |
| `gdsm_replay_runs.replay_integrity_mode` | strict / gap_aware / diagnostic |

Migrations (linear): `0044_clob_capture.sql`, `0051_historical_data_catalog.sql`, `0054_capture_supervisor.sql`, `0055_supervisor_recovery_audit.sql`, `0058_capture_supervisor_reconcile.sql`, `0057_historical_watchlist_retention.sql`, `0059+` historical replay, `0064_capture_recording_resilience.sql`.

---

## API (admin-heavy)

| Method | Path | Notes |
|--------|------|--------|
| GET | `/api/v1/historical-data/status` | Phase, admin status, data quality summary |
| POST | `/api/v1/historical-data/recording/start` \| `stop` | Supervisor orchestration |
| GET | `/api/v1/historical-data/markets` | Catalog + recording flags |
| GET | `/api/v1/historical-data/quality` | Per-market gap/segment stats |
| GET | `/api/v1/historical-data/recording/events` | Interruption/recovery timeline |
| GET | `/api/v1/historical-data/audit` | Catalog ops audit |
| GET | `/api/v1/historical-data/integrity` | Integrity summary: status, progress, last full check, pending files, problems |
| POST | `/api/v1/historical-data/integrity/check` | Queue a full archive integrity check (runs in the worker) |
| POST | `/api/v1/historical-data/integrity/{id}/cancel` | Cancel a queued/running check |
| GET | `/api/v1/historical-data/integrity/files` | Problem files (`problems_only` default true, `limit`) |
| GET/POST | `/api/v1/admin/clob-capture` | Lower-level capture settings |
| * | `/api/v1/historical-replay/*` | Replay runs; config `replay_integrity_mode` |
| * | `/api/v1/historical-backtests/*` | Batch backtests on archive |

---

## Compose, scripts, systemd

| Artifact | Purpose |
|----------|---------|
| `docker-compose.capture.yml` | Prod capture; `restart: no`; mount guard |
| `docker-compose.capture.dev.yml` | Dev volume; `unless-stopped` |
| `scripts/clob-capture-up.sh` | Legacy/manual up after HDD check |
| `scripts/clob-capture-hdd-check.sh` | UUID/mount/marker read-only check |
| `scripts/clob-capture-preflight.sh` | HDD + API + DB + network |
| `scripts/run-capture-supervisor-dev.sh` | Local supervisor |
| `deploy/pom-capture-supervisor.service` | systemd unit |
| `deploy/fstab/pommarket-clob.fstab.example` | Mount-at-boot example |

---

## Documentation index (read, do not copy)

| Doc | Topic |
|-----|--------|
| [docs/CAPTURE_SUPERVISOR.md](../../../docs/CAPTURE_SUPERVISOR.md) | Supervisor env, reconcile, dev workflow |
| [docs/PRODUCTION_DEPLOYMENT.md](../../../docs/PRODUCTION_DEPLOYMENT.md) | HDD, capture compose split, operator steps |
| [docs/deployment/COOLIFY.md](../../../docs/deployment/COOLIFY.md) | App stack deploy (capture separate) |
| [docs/deployment/ENVIRONMENT.md](../../../docs/deployment/ENVIRONMENT.md) | Env var tables |
| [docs/HISTORICAL_WATCHLIST_RETENTION.md](../../../docs/HISTORICAL_WATCHLIST_RETENTION.md) | Per-market retention worker |
| [docs/deployment/PRE_PRODUCTION_AUDIT.md](../../../docs/deployment/PRE_PRODUCTION_AUDIT.md) | Docker / release checklist |
| `.cursor/skills/gdsm/SKILL.md` | GDSM replay uses `gdsm::step` on tapes |

---

## Suggested test commands

```bash
# Unit / fault tolerance (no DB)
cargo test --manifest-path backend/Cargo.toml --test capture_fault_tolerance
cargo test --manifest-path backend/Cargo.toml --test capture_supervisor_unit

# Lib: recovery, drive, replay_integrity, gap_reasons
cargo test --manifest-path backend/Cargo.toml --lib clob_capture::recovery::
cargo test --manifest-path backend/Cargo.toml --lib historical_backtest::replay_integrity

# Integration (Postgres)
bash scripts/test-integration.sh   # includes historical_data_recording_api when env set
```

---

## Replay ordering key (implementation)

Events sort by `(exchange_or_receive_ms, receive_ordinal, segment_sha, row_index)`. Decisions at time T must not see rows with a greater sort key. GDSM groups by Unix second; fills cannot use prints from the same second before quotes are placed in `step` — see module docs in `replay.rs` and `execute.rs`.