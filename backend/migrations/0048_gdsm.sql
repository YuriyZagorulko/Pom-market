-- Geopolitical Dual-Sided + Merge. Paper only.
-- Copy-trading tables and the shared capital ledger are unchanged.
-- GDSM virtual cash lives on these rows because strategy_capital_accounts
-- references copy_strategies.

CREATE TABLE gdsm_strategies (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    trading_account_id uuid NOT NULL REFERENCES trading_accounts(id) ON DELETE CASCADE,
    name text NOT NULL,
    profile text NOT NULL DEFAULT 'geopolitical-gdsm-paper-10k',
    status text NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft', 'running', 'stopped', 'halted')),
    quote_mode text NOT NULL CHECK (quote_mode IN ('simultaneous', 'asymmetric', 'hybrid')),
    sim_mode text NOT NULL CHECK (sim_mode IN ('conservative', 'optimistic')),
    config jsonb NOT NULL,
    bankroll_usd numeric(24, 8) NOT NULL,
    available_cash_usd numeric(24, 8) NOT NULL,
    reserved_cash_usd numeric(24, 8) NOT NULL DEFAULT 0,
    invested_capital_usd numeric(24, 8) NOT NULL DEFAULT 0,
    realized_pnl_usd numeric(24, 8) NOT NULL DEFAULT 0,
    peak_equity_usd numeric(24, 8) NOT NULL,
    max_drawdown_usd numeric(24, 8) NOT NULL DEFAULT 0,
    engine_state jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK (bankroll_usd > 0),
    CHECK (available_cash_usd >= 0),
    CHECK (reserved_cash_usd >= 0),
    CHECK (invested_capital_usd >= 0)
);

CREATE INDEX gdsm_strategies_user ON gdsm_strategies (user_id, created_at DESC);
CREATE INDEX gdsm_strategies_running ON gdsm_strategies (status) WHERE status = 'running';

CREATE TABLE gdsm_journal (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    strategy_id uuid NOT NULL REFERENCES gdsm_strategies(id) ON DELETE CASCADE,
    kind text NOT NULL,
    idempotency_key text NOT NULL UNIQUE,
    payload jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX gdsm_journal_strategy ON gdsm_journal (strategy_id, created_at DESC);

ALTER TABLE gdsm_strategies ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_strategies FORCE ROW LEVEL SECURITY;
ALTER TABLE gdsm_journal ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_journal FORCE ROW LEVEL SECURITY;

CREATE POLICY gdsm_strategies_all ON gdsm_strategies
    FOR ALL USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));
CREATE POLICY gdsm_journal_all ON gdsm_journal
    FOR ALL USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));

GRANT SELECT, INSERT, UPDATE, DELETE ON gdsm_strategies, gdsm_journal
    TO pommarket_app, pommarket_worker;
