-- Trading lifecycle, capital protection and manual residual management.
-- Additive only: new columns are nullable or defaulted, new tables are empty, and no
-- existing row or constraint changes meaning. Rollback SQL is documented in
-- docs/TRADING-LIFECYCLE-CAPITAL-PROTECTION-REPORT.md (drop the new tables/columns).

-- Who changed the account trading mode, when, and why (Emergency Stop reason etc.).
ALTER TABLE trading_accounts
    ADD COLUMN IF NOT EXISTS trading_control_reason text,
    ADD COLUMN IF NOT EXISTS trading_control_changed_at timestamptz,
    ADD COLUMN IF NOT EXISTS trading_control_changed_by uuid REFERENCES users(id) ON DELETE SET NULL;

-- What the worker last applied for each account, and the last reconciliation.
CREATE TABLE account_trading_runtime (
    trading_account_id uuid PRIMARY KEY REFERENCES trading_accounts(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    observed_state text,
    observed_control text,
    observed_at timestamptz,
    worker_instance text,
    worker_version text,
    live_orders integer NOT NULL DEFAULT 0,
    live_buy_orders integer NOT NULL DEFAULT 0,
    pending_cancels integer NOT NULL DEFAULT 0,
    reconciliation_status text NOT NULL DEFAULT 'pending'
        CHECK (reconciliation_status IN ('pending', 'ok', 'failed')),
    reconciled_at timestamptz,
    reconciled_by_instance text,
    reconciliation jsonb NOT NULL DEFAULT '{}'::jsonb,
    updated_at timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE account_trading_runtime ENABLE ROW LEVEL SECURITY;
ALTER TABLE account_trading_runtime FORCE ROW LEVEL SECURITY;
CREATE POLICY account_trading_runtime_all ON account_trading_runtime
    FOR ALL USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));
GRANT SELECT, INSERT, UPDATE ON account_trading_runtime TO pommarket_app, pommarket_worker;

-- Exactly one worker instance may run the trading loops. A lease is held while its
-- heartbeat is younger than expires_at; another instance may take it only after expiry
-- or an explicit release. Trading transactions re-check it (fencing).
CREATE TABLE worker_leases (
    lease_name text PRIMARY KEY,
    instance_id text NOT NULL,
    version text NOT NULL,
    hostname text,
    acquired_at timestamptz NOT NULL DEFAULT now(),
    heartbeat_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    released_at timestamptz
);

CREATE TABLE worker_lease_events (
    id bigserial PRIMARY KEY,
    lease_name text NOT NULL,
    instance_id text NOT NULL,
    version text NOT NULL,
    event text NOT NULL CHECK (event IN ('acquired', 'refused', 'released', 'lost', 'startup_reconciled')),
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX worker_lease_events_recent ON worker_lease_events (lease_name, created_at DESC);

GRANT SELECT, INSERT, UPDATE ON worker_leases TO pommarket_worker;
GRANT SELECT ON worker_leases TO pommarket_app;
GRANT SELECT, INSERT ON worker_lease_events TO pommarket_worker;
GRANT SELECT ON worker_lease_events TO pommarket_app;
GRANT USAGE, SELECT ON SEQUENCE worker_lease_events_id_seq TO pommarket_worker;

-- HARD CLOSE: the preview the operator confirmed, and the final report.
ALTER TABLE hard_close_operations
    ADD COLUMN IF NOT EXISTS preview jsonb,
    ADD COLUMN IF NOT EXISTS preview_generated_at timestamptz,
    ADD COLUMN IF NOT EXISTS report jsonb,
    ADD COLUMN IF NOT EXISTS reason text;

-- Liquidation previews. HARD CLOSE must name a preview younger than its validity window,
-- so the operator always confirmed against current books; the preview is copied onto the
-- operation for the final report.
CREATE TABLE liquidation_previews (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    trading_account_id uuid NOT NULL REFERENCES trading_accounts(id) ON DELETE CASCADE,
    generated_at timestamptz NOT NULL DEFAULT now(),
    valid_until timestamptz NOT NULL,
    preview jsonb NOT NULL
);

CREATE INDEX liquidation_previews_account ON liquidation_previews (trading_account_id, generated_at DESC);

ALTER TABLE liquidation_previews ENABLE ROW LEVEL SECURITY;
ALTER TABLE liquidation_previews FORCE ROW LEVEL SECURITY;
CREATE POLICY liquidation_previews_all ON liquidation_previews
    FOR ALL USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));
GRANT SELECT, INSERT ON liquidation_previews TO pommarket_app, pommarket_worker;

-- One row per GDSM market position covered by an account HARD CLOSE.
CREATE TABLE gdsm_liquidation_items (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    operation_id uuid NOT NULL REFERENCES hard_close_operations(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    strategy_id uuid NOT NULL REFERENCES gdsm_strategies(id) ON DELETE CASCADE,
    condition_id text NOT NULL,
    market_title text,
    status text NOT NULL DEFAULT 'pending' CHECK (status IN (
        'pending', 'cancelling', 'liquidating', 'closed', 'partial', 'failed', 'dust', 'excluded'
    )),
    detail text,
    requested_yes numeric(24, 8) NOT NULL DEFAULT 0,
    requested_no numeric(24, 8) NOT NULL DEFAULT 0,
    cost_basis_usd numeric(24, 8) NOT NULL DEFAULT 0,
    merged_shares numeric(24, 8) NOT NULL DEFAULT 0,
    sold_yes numeric(24, 8) NOT NULL DEFAULT 0,
    sold_no numeric(24, 8) NOT NULL DEFAULT 0,
    remaining_yes numeric(24, 8) NOT NULL DEFAULT 0,
    remaining_no numeric(24, 8) NOT NULL DEFAULT 0,
    proceeds_usd numeric(24, 8) NOT NULL DEFAULT 0,
    fees_usd numeric(24, 8) NOT NULL DEFAULT 0,
    realized_pnl_usd numeric(24, 8) NOT NULL DEFAULT 0,
    attempts integer NOT NULL DEFAULT 0,
    -- attempts made before the last operator retry; each retry gets a fresh bounded round
    attempt_base integer NOT NULL DEFAULT 0,
    last_attempt_at timestamptz,
    executions jsonb NOT NULL DEFAULT '[]'::jsonb,
    error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (operation_id, strategy_id, condition_id)
);

CREATE INDEX gdsm_liquidation_items_operation ON gdsm_liquidation_items (operation_id);
CREATE INDEX gdsm_liquidation_items_strategy ON gdsm_liquidation_items (strategy_id);

ALTER TABLE gdsm_liquidation_items ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_liquidation_items FORCE ROW LEVEL SECURITY;
CREATE POLICY gdsm_liquidation_items_all ON gdsm_liquidation_items
    FOR ALL USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));
GRANT SELECT, INSERT, UPDATE ON gdsm_liquidation_items TO pommarket_app, pommarket_worker;

-- Manual residual registry. Rows are never deleted: a resolved residual stays as history,
-- and the same market can open a new residual later.
CREATE TABLE gdsm_residuals (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    trading_account_id uuid NOT NULL REFERENCES trading_accounts(id) ON DELETE CASCADE,
    strategy_id uuid NOT NULL REFERENCES gdsm_strategies(id) ON DELETE CASCADE,
    condition_id text NOT NULL,
    market_title text,
    status text NOT NULL DEFAULT 'open' CHECK (status IN (
        'open', 'acknowledged', 'monitoring', 'action_pending',
        'partially_resolved', 'resolved', 'needs_attention'
    )),
    source text NOT NULL CHECK (source IN ('engine_phase', 'hard_close', 'execution')),
    engine_phase text,
    reason text NOT NULL,
    opened_at timestamptz NOT NULL DEFAULT now(),
    acknowledged_at timestamptz,
    acknowledged_by uuid REFERENCES users(id) ON DELETE SET NULL,
    resolved_at timestamptz,
    resolved_reason text,
    initial_yes_shares numeric(24, 8) NOT NULL DEFAULT 0,
    initial_no_shares numeric(24, 8) NOT NULL DEFAULT 0,
    initial_cost_usd numeric(24, 8) NOT NULL DEFAULT 0,
    yes_shares numeric(24, 8) NOT NULL DEFAULT 0,
    no_shares numeric(24, 8) NOT NULL DEFAULT 0,
    cost_usd numeric(24, 8) NOT NULL DEFAULT 0,
    live_orders integer NOT NULL DEFAULT 0,
    last_seen_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX gdsm_residuals_one_unresolved
    ON gdsm_residuals (strategy_id, condition_id) WHERE status <> 'resolved';
CREATE INDEX gdsm_residuals_account ON gdsm_residuals (trading_account_id, status);
CREATE INDEX gdsm_residuals_user ON gdsm_residuals (user_id, opened_at DESC);

CREATE TABLE gdsm_residual_notes (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    residual_id uuid NOT NULL REFERENCES gdsm_residuals(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    author_id uuid REFERENCES users(id) ON DELETE SET NULL,
    body text NOT NULL CHECK (char_length(body) BETWEEN 1 AND 4000),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX gdsm_residual_notes_residual ON gdsm_residual_notes (residual_id, created_at);

-- Every operator action and every automatic status transition, with its result.
CREATE TABLE gdsm_residual_actions (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    residual_id uuid NOT NULL REFERENCES gdsm_residuals(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    actor_id uuid REFERENCES users(id) ON DELETE SET NULL,
    action text NOT NULL,
    params jsonb NOT NULL DEFAULT '{}'::jsonb,
    idempotency_key text NOT NULL,
    status text NOT NULL CHECK (status IN ('pending', 'executed', 'partial', 'rejected', 'failed')),
    result jsonb NOT NULL DEFAULT '{}'::jsonb,
    error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    completed_at timestamptz,
    UNIQUE (residual_id, idempotency_key)
);

CREATE INDEX gdsm_residual_actions_residual ON gdsm_residual_actions (residual_id, created_at);

ALTER TABLE gdsm_residuals ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_residuals FORCE ROW LEVEL SECURITY;
ALTER TABLE gdsm_residual_notes ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_residual_notes FORCE ROW LEVEL SECURITY;
ALTER TABLE gdsm_residual_actions ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_residual_actions FORCE ROW LEVEL SECURITY;

CREATE POLICY gdsm_residuals_all ON gdsm_residuals
    FOR ALL USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));
CREATE POLICY gdsm_residual_notes_all ON gdsm_residual_notes
    FOR ALL USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));
CREATE POLICY gdsm_residual_actions_all ON gdsm_residual_actions
    FOR ALL USING (app_owns(user_id)) WITH CHECK (app_owns(user_id));

GRANT SELECT, INSERT, UPDATE ON gdsm_residuals, gdsm_residual_notes, gdsm_residual_actions
    TO pommarket_app, pommarket_worker;
