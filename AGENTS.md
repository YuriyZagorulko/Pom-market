# Pom-Market — Agent Instructions

Multi-user Polymarket-oriented platform. **Do not add a Python trading backend.** Do not copy source from `AndreySchurko/garnet-polymarket` (BUSL-1.1; grant does not cover this product).

## Operating policy (canonical)

**Git, CI/CD, production deployment, recovery after reboot, and agent role separation** are defined in:

**`.cursor/skills/pom-market/SKILL.md`**

Read that skill end-to-end before changing `.github/workflows/**`, `scripts/deploy/**`, production compose, Coolify configuration, capture supervisor/systemd, or performing any production operations.

- **`origin/main`** is the only Git source of truth for production code.
- **GitHub Actions** (`.github/workflows/backend-image.yml`) is the deployment orchestrator for the unified backend release; Coolify must not independently rebuild competing backend images.
- Local agents: **do not commit, push, or run production deploy/reboot** unless the user explicitly requests it — when they do, follow the skill’s safe Git sync and verification steps.

Domain skills (**GDSM**, **Historical Data Recording**) add trading and capture rules on top of this policy; they do not override it.

## Secrets handling (mandatory)

Before any task that touches credentials, `.env` files, passwords, tokens, keys, database roles, container environment, rotation, logs, reports, or commits, **read `.cursor/skills/secrets-handling/SKILL.md` end-to-end.** It prohibits temporary files containing secrets in any location (including `/tmp`, scratch and CI artifacts), requires approved storage only, and forbids printing or passing secret values. Identical copies: `.claude/skills/secrets-handling/SKILL.md` and `.cline/skills/secrets-handling/SKILL.md`.

## Architecture

| Component | Location | Port / role |
|-----------|----------|-------------|
| Rust API | `backend/` (`pommarket` crate, `src/api/`) | `:4321` — HTTP, auth, RLS session |
| Worker | `backend/src/bin/worker.rs` | Same DB; background loops (copy trading, GDSM paper ticks, etc.) |
| PostgreSQL | Docker / compose | RLS; migrations in `backend/migrations/` (linear, numbered) |
| Admin Console | `apps/admin` | `:4322` — admin role, read-heavy ops |
| User Dashboard | `apps/user` | `:4323` — user role, trading UI |

**Boundaries**

- **API**: Request validation, auth, orchestration, DB access via `pommarket_app` role. No long-running market polling in request handlers for GDSM (worker owns paper ticks).
- **Worker**: Periodic jobs, worker DB role, no user-facing HTTP.
- **Frontend apps**: Call `/api/v1/*` (often via Next.js proxy). No direct DB.
- **Copy trading** and **GDSM** are separate product surfaces; GDSM does not use `copy_strategies` / `strategy_capital_accounts` ledgers (see migration `0048_gdsm.sql`).

Shared packages (e.g. `packages/historical-data-ui`) follow the same API boundary.

## Before changing code

1. Read surrounding modules and tests; match naming, types, and error style.
2. **Minimal, isolated diffs** — fix the actual requirement, not drive-by refactors.
3. When behavior changes, **update or add tests** that would fail without the change.
4. **Preserve user edits** in the workspace; do not revert unrelated local changes.
5. **Frontend changes:** before marking work complete, follow **`.cursor/skills/pom-market/SKILL.md` §13** (lint attempt, production `pnpm --filter` build, targeted tests, required results table).

## GDSM strategy

Geopolitical Dual-Sided + Merge (GDSM) is documented in the project skill:

**`.cursor/skills/gdsm/SKILL.md`**

Before any change touching GDSM (backend `gdsm/`, `gdsm_http.rs`, worker paper loop, GDSM UI, or GDSM-related tests/backtests), **read that skill end-to-end** and update the skill when business rules or parameters change.

## Historical Data Recording

CLOB capture, Parquet archive, Capture Supervisor, gaps, retention, and Historical Replay are documented in the project skill:

**`.cursor/skills/historical-data-recording/SKILL.md`**

Capture **V1 is permanently retired** and its data is deleted. Capture V2 (`<capture>/v2`, `prototype/capture-v2`) is the only recorder and the only replay source. Do not restore V1, recreate V1 data, or add a V1 fallback or compatibility layer. See `docs/deployment/CAPTURE_V2_RELEASE.md`.

Before any change touching `backend/src/clob_capture/`, `capture_supervisor/`, `historical_data/`, `historical_backtest/` replay paths, `historical_replay/`, capture compose/scripts, or `packages/historical-data-ui` recording surfaces, **read that skill end-to-end** and update the skill when architecture or integrity rules change.

## Database and migrations

- Schema changes **only** via the next file in `backend/migrations/00NN_*.sql`. Never edit SQL that is already applied (checksum mismatch stops API/worker). Run `scripts/verify-migration-checksums.sh` when debugging startup failures.
- Treat user data as sacred; design migrations for zero unintended data loss.

## Security and trading safety

- Never enable `CONFIRM_LIVE_TRADING` in tests.
- Never log or return private keys or decrypted secrets.
- GDSM today is **paper-only** (no live Polymarket orders from `gdsm` module). Do not wire live order placement without explicit product approval.

## Local development vs production

- Local stack: `make dev` or `./scripts/docker-dev.sh` (merges `docker-compose.dev.yml`; hot reload). Plain `docker compose up` uses production images — avoid for daily work. `make dev-status` verifies dev images/mounts.
- Local dev is **not** production; turning off a developer machine must not stop production trading or capture (see **pom-market** skill § recovery).

## Git and deploy

- **Do not commit or push** unless the user explicitly requests it.
- Before any authorized push to `main`: fetch `origin`, integrate safely (no force push / no `reset --hard`), run relevant tests — see **pom-market** skill.
- Production releases use immutable `POM_*` digests from CI; never `latest` / `prod` tags as truth.
- **Do not** run production SSH cutover, Coolify production changes, host reboot tests, or capture-HDD operations unless the user explicitly asks; GitHub Actions deploys **every successful push to `main` automatically** (`production-deploy.yml` after Backend image; permanent rule, see `.claude/skills/pom-market/SKILL.md` §4). A push to `main` is therefore a production deploy. Never disable or cancel automatic deploy without the owner's explicit permission. Manual dispatch is for rollback and capture releases (`production-capture` approval).

## Local dev: login 500 / API down

If `cargo build` fails during edits, the API may stop → login 500 or “Could not reach the API”. Dev containers use `docker/dev-api-watch.sh`, which **keeps the last good binary** when a build fails.

Other common causes: editing an already-applied migration (checksum mismatch — worker/API exit on startup). Run `scripts/verify-migration-checksums.sh`. Never modify applied migration SQL; add the next `00NN_*.sql` instead.

Quick checks: `curl -s http://127.0.0.1:4321/health` → `{"status":"ok"}`. `POST /api/v1/auth/login` should return 200 or 401, not 500.