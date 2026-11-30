-- Separate confirmed exchange fills from pre-trade book simulations.
-- Existing share, price, and PnL figures are not rewritten.

ALTER TABLE fills ADD COLUMN IF NOT EXISTS ledger_basis text;
ALTER TABLE fills ADD COLUMN IF NOT EXISTS exchange_trade_id text;
ALTER TABLE fills ADD COLUMN IF NOT EXISTS making_amount numeric(24, 8);
ALTER TABLE fills ADD COLUMN IF NOT EXISTS taking_amount numeric(24, 8);
ALTER TABLE fills ADD COLUMN IF NOT EXISTS confirmation_status text;
ALTER TABLE fills ADD COLUMN IF NOT EXISTS fee_rate_bps numeric(24, 8);

UPDATE fills AS f
SET ledger_basis = CASE
    WHEN o.operating_mode = 'live_trading' THEN 'legacy_walk_book'
    WHEN f.paper_execution_mode = 'synthetic_source_price' THEN 'paper_synthetic'
    WHEN o.operating_mode = 'paper_trading' THEN 'paper_simulation'
    ELSE 'legacy_unclassified'
END
FROM orders AS o
WHERE o.id = f.order_id
  AND f.ledger_basis IS NULL;

UPDATE fills
SET ledger_basis = 'legacy_unclassified'
WHERE ledger_basis IS NULL;

ALTER TABLE fills ALTER COLUMN ledger_basis SET DEFAULT 'legacy_unclassified';
ALTER TABLE fills ALTER COLUMN ledger_basis SET NOT NULL;

ALTER TABLE fills DROP CONSTRAINT IF EXISTS fills_ledger_basis_check;
ALTER TABLE fills ADD CONSTRAINT fills_ledger_basis_check
    CHECK (ledger_basis IN (
        'legacy_walk_book',
        'legacy_unclassified',
        'paper_simulation',
        'paper_synthetic',
        'exchange_confirmed'
    ));

CREATE UNIQUE INDEX IF NOT EXISTS fills_exchange_trade_id_uidx
    ON fills (exchange_trade_id)
    WHERE exchange_trade_id IS NOT NULL;

ALTER TABLE orders ADD COLUMN IF NOT EXISTS size_matched numeric(24, 8);
ALTER TABLE orders ADD COLUMN IF NOT EXISTS raw_exchange_response jsonb;

ALTER TABLE positions ADD COLUMN IF NOT EXISTS mark_price_usd numeric(24, 8);
ALTER TABLE positions ADD COLUMN IF NOT EXISTS mark_observed_at timestamptz;
ALTER TABLE positions ADD COLUMN IF NOT EXISTS quantity_reliability text;
UPDATE positions
SET quantity_reliability = CASE
    WHEN operating_mode = 'paper_trading' THEN 'paper'
    WHEN operating_mode = 'live_trading' THEN 'legacy_walk_book'
    ELSE 'unverified'
END
WHERE quantity_reliability IS NULL;
ALTER TABLE positions ALTER COLUMN quantity_reliability SET DEFAULT 'unverified';
ALTER TABLE positions ALTER COLUMN quantity_reliability SET NOT NULL;
ALTER TABLE positions DROP CONSTRAINT IF EXISTS positions_quantity_reliability_check;
ALTER TABLE positions ADD CONSTRAINT positions_quantity_reliability_check
    CHECK (quantity_reliability IN (
        'unverified',
        'paper',
        'legacy_walk_book',
        'exchange_confirmed'
    ));

CREATE TABLE IF NOT EXISTS reconciliation_findings (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    trading_account_id uuid NOT NULL REFERENCES trading_accounts(id) ON DELETE CASCADE,
    strategy_id uuid,
    order_id uuid,
    token_id text,
    kind text NOT NULL,
    dedup_key text NOT NULL,
    detail jsonb NOT NULL DEFAULT '{}',
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (dedup_key)
);

ALTER TABLE reconciliation_findings ENABLE ROW LEVEL SECURITY;
ALTER TABLE reconciliation_findings FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS reconciliation_findings_all ON reconciliation_findings;
CREATE POLICY reconciliation_findings_all ON reconciliation_findings FOR ALL
    USING (app_is_worker() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR user_id = app_user_id());

GRANT SELECT, INSERT, UPDATE, DELETE ON reconciliation_findings TO pommarket_app, pommarket_worker;
