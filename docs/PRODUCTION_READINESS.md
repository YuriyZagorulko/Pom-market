# Production readiness checklist

Legend: **DONE** (verified this session or by automated test), **PARTIAL**, **BLOCKED** (needs production operator), **NOT IMPLEMENTED**.

Date of last review: **2026-12-01** (local blocker remediation — production untouched).

## A. Core platform

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| A1 | `docker-compose.prod.yml` self-contained stack | DONE | File exists; postgres not published |
| A2 | Separate dev workflow (`docker-compose.dev.yml`) | DONE | Overlay pattern unchanged |
| A3 | Multi-stage Rust image (`docker/backend.Dockerfile`) | DONE | `nobody` user, api/worker/capture bins |
| A4 | Production Next.js images (no dev server) | DONE | `pnpm build` + `pnpm start` |
| A5 | Next.js non-root runtime | DONE | `USER node` in admin/user Dockerfiles (this change) |
| A6 | Health checks on api/admin/user/postgres | DONE | Defined in prod compose |
| A7 | Worker depends on healthy api + migrated DB | DONE | `depends_on` conditions |
| A8 | `CONFIRM_LIVE_TRADING=false` in prod compose | DONE | api/worker/capture env |
| A9 | Graceful stop (`stop_grace_period`) | DONE | compose services |
| A10 | Local prod port overlay | DONE | `docker-compose.prod-local-ports.yml` |
| A11 | Coolify compose smoke on server | BLOCKED | Requires VPS operator |

## B. PostgreSQL and migrations

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| B1 | Single migration head (SQLx, no Alembic) | DONE | Code head **v63**; production head operator-verified; `verify-embedded-migrations.sh` OK |
| B2 | One-shot migrate service | DONE | `pom-api --migrate-only` |
| B3 | API/worker skip concurrent migrate | DONE | `POM_SKIP_STARTUP_MIGRATION=true` + ledger verify |
| B4 | Migrate failure blocks api/worker | DONE | `service_completed_successfully` |
| B5 | Persistent `postgres-data` volume | DONE | compose volume |
| B6 | GDSM schema in migrations | DONE | `0048`, `0049` |
| B7 | Historical Data catalog migration | DONE | `0051` in tree + checksum script |
| B8 | Migration operator doc | DONE | `docs/deployment/MIGRATIONS.md` |
| B9 | Production DB migrate executed | BLOCKED | No production access (by design) |

## C. CLOB capture and HDD

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| C1 | Capture separate from prod compose | DONE | `docker-compose.capture.yml` |
| C2 | `restart: no` on capture | DONE | Avoid boot without HDD |
| C3 | Mount guard in Rust | DONE | `mount_guard.rs` + unit tests |
| C4 | Runtime mount loss stops recording | DONE | `drive.rs` housekeeping + `storage_unavailable` |
| C5 | `create_host_path: false` on bind | DONE | capture compose |
| C6 | Host preflight script | DONE | `clob-capture-hdd-check.sh` (UUID-first source optional) |
| C7 | Manual up/down scripts | DONE | `clob-capture-up.sh`, `clob-capture-down.sh` |
| C8 | UUID `2074496e-f50e-431a-a74d-1abe609ee656` documented | DONE | compose + mount_guard |
| C9 | Physical HDD smoke (mount + capture write) | BLOCKED | No Seagate on dev machine |
| C10 | Capture auto-start on reboot | DONE | Intentionally **off** (`restart: no`) |
| C11 | Operator marker file procedure | DONE | Documented in `PRODUCTION_DEPLOYMENT.md` |

## D. Historical Data

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| D1 | Unified catalog API + UI | DONE | Code present; local dev validated in prior work |
| D2 | `record_enabled` vs running capture | DONE | Documented; compose.rs messaging |
| D3 | Capture scope: watchlist-only `desired_tokens()`; strategy markets are catalog metadata only | DONE | `clob_capture/store.rs` (`desired_tokens`, `strategy_market_tokens`) |
| D4 | Purge does not delete on catalog remove alone | DONE | Explicit purge API |
| D5 | Integration test `historical_data_catalog` | PARTIAL | `#[ignore]` — needs test DB |
| D6 | End-to-end record on real HDD | BLOCKED | Requires production HDD + capture up |

## E. Security

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| E1 | `.env.production.example` without secrets | DONE | Updated `market.pomvix.com` |
| E2 | `validate.sh` rejects dev passwords / CHANGE_ME | DONE | Script reviewed |
| E3 | JWT/encryption length in production | DONE | `validate.sh` when `ENVIRONMENT=production` |
| E4 | CORS from env origins | DONE | `config.rs` + ENVIRONMENT.md |
| E5 | Cookie HTTPS production behaviour | PARTIAL | Depends on proxy; not e2e tested on HTTPS |
| E6 | Worker auto live execution | DONE | `CONFIRM_LIVE_TRADING` gate in codebase |
| E7 | GDSM paper only | DONE | store + API responses |

## F. Domains and Coolify

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| F1 | User primary domain documented | DONE | `market.pomvix.com` in deployment doc |
| F2 | Admin/API domains final | PARTIAL | Examples only; operator must confirm |
| F3 | Coolify step-by-step | DONE | `docs/deployment/COOLIFY.md` |
| F4 | Master deployment guide | DONE | `docs/PRODUCTION_DEPLOYMENT.md` |

## G. Testing (local prep session)

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| G1 | `docker compose … config` valid | DONE | Run in session (see report) |
| G2 | Production image build | PARTIAL | See build output in report |
| G3 | `cargo test` mount_guard / gdsm | DONE | lib tests |
| G4 | `scripts/deploy/validate.sh` with prod .env | BLOCKED | Needs generated secrets on server |
| G5 | Full prod-like stack curl health | PARTIAL | Optional local overlay; not always run |
| G6 | Auth refresh e2e on prod images | PARTIAL | Not run this session |

## H. Observability

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| H1 | JSON logs available | DONE | `LOG_FORMAT=json` |
| H2 | API `/health` | DONE | |
| H3 | Capture health in DB/UI | DONE | clob_capture health + admin |
| H4 | Dedicated metrics stack | NOT IMPLEMENTED | By design (minimal ops) |
| H5 | HDD free space in UI | DONE | historical-data storage tab |

## I. GDSM (paper)

| # | Requirement | Status | Evidence / notes |
|---|-------------|--------|------------------|
| I1 | Independent of copy capital ledger | DONE | migration `0048` |
| I2 | Worker paper tick | DONE | `tick_running` in worker |
| I3 | Skill + AGENTS.md reference | DONE | `.cursor/skills/gdsm/SKILL.md` |

---

## Summary counts

| Status | Count (approx.) |
|--------|-----------------|
| DONE | Majority of infra items |
| PARTIAL | HTTPS cookies, some e2e, integration tests ignored, image build time |
| BLOCKED | Production deploy, HDD smoke, production migrate |
| NOT IMPLEMENTED | Heavy monitoring stack |

## Production agent — remaining steps

1. Configure DNS: `market.pomvix.com`, admin, optional API → Coolify.
2. Create `.env` from example; `generate-secrets.sh`; run `validate.sh`.
3. Deploy `docker-compose.prod.yml`; confirm migrate exit 0 and head **51**.
4. HTTPS proxy; set origins to match URLs; smoke login and change bootstrap password.
5. Mount HDD by UUID; create marker; run `clob-capture-hdd-check.sh`.
6. Start capture via `clob-capture-up.sh` only after check passes.
7. Enable recording in Historical Data; verify segments on HDD and admin status.
8. Schedule Postgres backups; document rollback restore path.

**Confirmed:** No production systems were modified in this prep task. Capture not started. LIVE not enabled.