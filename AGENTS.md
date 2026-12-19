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

GDSM (the name is historical) is Adaptive Maker Inventory Trading on binary Polymarket markets: post-only bids placed by expected value, positions closed by SELL, MERGE or HOLD. It is documented in the project skill:

**`.cursor/skills/gdsm/SKILL.md`**

Before any change touching GDSM (backend `gdsm/`, `gdsm_http.rs`, worker paper loop, GDSM UI, or GDSM-related tests/backtests), **read that skill end-to-end** and update the skill when business rules or parameters change.

PAPER worker event execution, technical limits and local verification are documented in [GDSM event execution](docs/GDSM-EVENT-EXECUTION.md). Preserve per-market progress when another market's data request stalls.

**GDSM state persistence** ([docs/GDSM-STATE-PERSISTENCE.md](docs/GDSM-STATE-PERSISTENCE.md), migration 0081). Keep these rules in every change:

- Market events are processed in memory. A step that changes no durable state must not open a PostgreSQL transaction.
- A change is saved at the smallest level that holds it: a change in one market must not rewrite the state of the whole strategy or of other markets (`gdsm_strategy_state_parts`: per market one state row and one small row of book observations).
- Mandatory financial data (capital, orders, fills, merges, execution keys, inventory) is saved atomically and durably in the transaction of the step that changed it, under the existing lease → account → strategy locks. Do not make it eventually consistent and do not weaken PostgreSQL durability settings.
- Every new `EngineState` field is classified in `step_cache::durable_change`; when in doubt it is durable. A field the next step reads for a decision before rewriting it (like `last_yes_mid`) is durable. SQL reads a strategy's state only through `gdsm_state_doc`.
- Diagnostics must not load the trading path: persistence counters stay in process memory and the periodic log.
- Rolling back past 0081 needs `docs/deployment/0081_gdsm_state_parts_rollback.sql` before the older image; an image-only rollback is not enough.

**GDSM Adaptive Maker Inventory Trading** ([docs/GDSM-ADAPTIVE-MAKER-INVENTORY.md](docs/GDSM-ADAPTIVE-MAKER-INVENTORY.md), [docs/GDSM-ADAPTIVE-QUOTING.md](docs/GDSM-ADAPTIVE-QUOTING.md), [docs/GDSM-HYBRID-EXIT.md](docs/GDSM-HYBRID-EXIT.md)). Since 2026-12-18 this is the GDSM strategy; the merge-first strategy and its settings are removed. PAPER only. Keep these rules in every change:

- MERGE is one way to close a position, not a condition of opening one. A purchase is decided by its expected net result over SELL, MERGE and HOLD (`maker_quote::decide_entry`). `max_pair_cost` and `min_net_edge` bind only a bid that completes a pair. Do not bring back the passive completion path, pair sizing, the completion reserve, residual policies or quote modes.
- One engine and one profile (`profiles::adaptive_maker_inventory_config`). Entry and quoting are decided in `maker_quote.rs`, exits in `hybrid_exit.rs`. Do not add a parallel quoting or exit path, a second engine or a merge-only mode kept for compatibility.
- Every order is a post-only limit order on the tick. Never cross the book and never raise a bid only to be first in the queue.
- Never sell at a loss, never exit on age or by a stop, never add to a position below its cost. The only add on a held leg is the unfilled remainder of its first purchase at exactly its original price (`maker_quote::entry_completion_allowed`). Loss exits stay research-only behind `GDSM_RESEARCH_LOSS_EXITS`.
- No purchase without an observed way out (`no_exit`): this is the guard against directional buying. Do not remove it to trade more.
- Do not loosen the exposure limits (market 5 %, event group 7.5 %, total 21 % of the bankroll) without the owner's approval. Waiting inventory frees a market slot, never an exposure limit. The age of a position never blocks new purchases.
- A touch is not a fill, and a displayed size that disappears is not a trade. Fill probability comes from prints and the queue ahead, with its uncertainty. No decision reads data later than its own step.
- A resting order is filled by the CTF Exchange's three match types: a taker on its own leg (COMPLEMENTARY), a BUY taker on the other leg against a bid (MINT) and a SELL taker on the other leg against an ask (MERGE). The fill model, the flow estimate and selection see the other leg's prints mirrored (`engine::mirror_print`, `maker_quote::leg_prints`); a print is shared once in price-time priority and a transaction fills an order at most once. Do not go back to same-leg-only matching (2026-12-19).
- Order size is adaptive (`maker_quote::entry_size`): above the base only with evidence (prints behind the rate), never above the displayed depth, cash or any exposure limit, never under high uncertainty, never to average down.
- Depth is judged on the leg bought; MERGE as a route needs the other leg too. Neg-risk outcomes trade as binary markets (BUY → SELL, HOLD), never MERGE or conversion, inside the event-group limit; the "Other" placeholder is excluded.
- A fill prediction lives until its horizon; an order withdrawn earlier is censored, not a miss.
- Maker observations and decisions are reconstructible state, bounded per market, saved with the next transaction: never write the diagnostic state to PostgreSQL on every market event.
- Do not tune the strategy to market categories or to the historical trades of one account.
- Synthetic runs prove correctness and mechanics, not profitability. Do not recommend a configuration because it trades more.

## Historical Data Recording

CLOB capture, Parquet archive, Capture Supervisor, gaps, retention, and Historical Replay are documented in the project skill:

**`.cursor/skills/historical-data-recording/SKILL.md`**

Capture **V1 is permanently retired** and its data is deleted. Capture V2 (`<capture>/v2`, `prototype/capture-v2`) is the only recorder and the only replay source. Do not restore V1, recreate V1 data, or add a V1 fallback or compatibility layer. See `docs/deployment/CAPTURE_V2_RELEASE.md`.

Before any change touching `backend/src/clob_capture/`, `capture_supervisor/`, `historical_data/`, `historical_backtest/` replay paths, `historical_replay/`, capture compose/scripts, or `packages/historical-data-ui` recording surfaces, **read that skill end-to-end** and update the skill when architecture or integrity rules change.

## Capture V2 — purpose and architectural philosophy (canonical)

This section is the canonical statement of why POM Market Capture V2 exists and which architectural rules every change must preserve. Agent skills and docs repeat or reference it; do not override it with strategy-specific requirements.

**Purpose.** Capture V2 is an independent, long-lived system for collecting and storing historical Polymarket market data. Its primary goal is POM Market's own archive that makes Historical Replay fast and repeatable: test GDSM and other trading strategies, compare algorithms, change parameters and rerun experiments on the same recorded history without waiting days or weeks for live market events. Capture V2 is universal research infrastructure for trading-algorithm research and development — not a component built for GDSM, and not dependent on GDSM.

**Independence from trading strategies.** Capture V2 must work independently of GDSM, any other trading strategy and its configuration, open orders, positions, and any bot's current Universe. Never design Capture V2 to record only markets currently used by GDSM. Do not add dynamic GDSM → Capture V2 integration to manage the recorded market list. Capture V2 owns its market set: its own selected markets, selection criteria and collection settings. It maintains that set itself and keeps recording regardless of changes in trading strategies.

**Intended workflow.**
1. Capture V2 selects and records a set of Polymarket markets (for example 30, 50 or 100), independent of any strategy.
2. Recording continues whether or not any strategy uses those markets; market events are stored in the historical archive.
3. Historical Replay replays the recorded history.
4. GDSM or another strategy runs on that historical data.
5. A developer changes strategy parameters and repeats the experiment on the same dataset.
6. Results of different experiments are compared on identical underlying market data.

**Universal archive.** The same Capture V2 archive must serve GDSM, alternative trading strategies, limit-order placement algorithm comparisons, market-behaviour research, execution analysis, adverse-selection research, strategy-parameter optimisation and repeatable experiments. The archive and its schema must not contain assumptions specific to any trading strategy.

**Data quality and replay realism.** Capture V2 collects the most complete and accurate public Polymarket market information available: order-book changes, available trade data, price changes, event timestamps, required market/token identifiers, and the information needed to restore the sequence of market events. Historical Replay uses the recorded data and keeps experiments reproducible. Do not present simulation as exact reproduction of real trading: public Polymarket data cannot reliably reconstruct other participants' queue, our exact queue position, or every detail of real execution. The limit-order execution model — delay, queue, cancels, partial fills — must therefore be explicit, testable and conservative where possible. Replay results must respect historical-data and execution-model limitations.

**Component boundaries.**
- **Capture V2:** collection, recording, integrity and storage of historical data; owns its recorded market set; makes no trading decisions; never places, cancels or executes orders.
- **Historical Replay:** replays recorded data; provides controlled playback speed; supplies the historical environment for strategy tests; must not require a live market connection to replay already-recorded history.
- **Trading strategies (GDSM and others):** use Replay for historical experiments; can run independently of Capture V2; never control Capture V2's recording lifecycle.

**Architectural prohibitions (mandatory for all future changes).**
- Never bind the Capture V2 market list to the GDSM Universe or to any strategy Universe.
- Never delete historical data merely because a market is no longer interesting to GDSM or another strategy.
- Never stop recording a market because a strategy closed a position or removed it from its Universe.
- Never add a dependency from Capture V2 on trading-worker state.
- Never turn Capture V2 into a component of a trading strategy.
- Never restore Capture V1 and never add V1 compatibility. V1 is permanently retired; Capture V2 is the sole system for recording and storing market history.
- Never degrade the integrity, reliability or recoverability of historical data for the sake of Replay speed.

**Development question and priorities.** For any new Capture V2 or Historical Replay feature ask: “Does this help create a high-quality universal historical archive and test different trading strategies quickly, reproducibly and realistically on it?” Priorities in order: (1) completeness and quality of historical data; (2) recording and recovery reliability; (3) efficient storage of large data volumes; (4) ability to replay long historical periods; (5) high Historical Replay speed; (6) repeatability and comparability of experiments; (7) realistic and verifiable execution model.

Implementation details: `.cursor/skills/historical-data-recording/SKILL.md` (mirror copies live in `.claude/skills/` and `.cline/skills/`). Agent-role excerpts: gdsm, historical-data-recording and pom-market skills.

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