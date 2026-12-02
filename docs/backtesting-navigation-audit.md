# Backtesting navigation & layout audit (2025-12-02)

## Sidebar root cause

`/backtesting` wrapped content in `<Desk>` (sidebar shell).  
`/historical-replay/**` and `/strategy-lab/**` rendered pages **without** `Desk`, so navigation disappeared on direct URL, refresh, and deep links.

**Fix:** segment layouts `historical-replay/layout.tsx` and `strategy-lab/layout.tsx` wrap all nested routes in `<Desk>` once (no duplicate sidebars).

## Page purposes

| Route | Purpose | Backend | Engine |
|-------|---------|---------|--------|
| `/backtesting` | Hub: Copy Strategy backtest + GDSM Historical **archive backtest** (sync API) | `historical_backtest` + copy APIs | Not full replay worker |
| `/backtests`, `/backtests/historical` | Legacy deep links → same panels + link to hub | same | same |
| `/historical-replay` | Create/manage **replay runs** on Parquet | `/api/v1/historical-replay/*` | Worker `historical_replay` + `gdsm::step` |
| `/strategy-lab` | Multi-variant experiments → each variant = replay run | `/api/v1/strategy-lab/*` | Orchestrator only; replays use Historical Replay |

## Canonical routes

- **Backtesting hub:** `/backtesting` (tabs `?tab=copy|gdsm`)
- **Legacy:** `/backtests`, `/backtests/historical` retained with “Open Backtesting hub” links
- **Replay:** `/historical-replay`, `/historical-replay/{id}`
- **Lab:** `/strategy-lab`, `/strategy-lab/new`, `/strategy-lab/{id}`

## Tests

- `apps/user/src/lib/desk-nav.test.ts` — active state for three sections + legacy `/backtests`