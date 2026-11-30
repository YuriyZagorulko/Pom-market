-- Exchange order status and bookkeeping confirmation are different facts.
-- Existing share, price, and PnL figures are not rewritten.

ALTER TABLE orders ADD COLUMN IF NOT EXISTS accounting_state text;
ALTER TABLE orders ADD COLUMN IF NOT EXISTS post_attempted_at timestamptz;
ALTER TABLE orders ADD COLUMN IF NOT EXISTS post_resolution text;

UPDATE orders AS o
SET accounting_state = CASE
    WHEN o.operating_mode = 'paper_trading' AND o.status = 'filled' THEN 'fully_confirmed'
    WHEN o.operating_mode = 'paper_trading' AND o.status = 'partially_filled' THEN 'partially_confirmed'
    WHEN o.operating_mode = 'live_trading'
         AND COALESCE(c.confirmed, 0) > 0
         AND o.size_shares > 0
         AND COALESCE(c.confirmed, 0) + 0.01 >= o.size_shares THEN 'fully_confirmed'
    WHEN o.operating_mode = 'live_trading' AND COALESCE(c.confirmed, 0) > 0 THEN 'partially_confirmed'
    WHEN o.operating_mode = 'live_trading'
         AND o.status IN ('submitting', 'unknown')
         AND COALESCE(o.exchange_order_id, '') = '' THEN 'unknown'
    WHEN o.operating_mode = 'live_trading'
         AND o.status IN ('submitted', 'partially_filled', 'filled', 'cancelled', 'submitting', 'unknown')
         THEN 'awaiting_confirmation'
    ELSE 'not_confirmed'
END
FROM (
    SELECT o2.id,
           COALESCE(SUM(f.shares) FILTER (WHERE f.ledger_basis = 'exchange_confirmed'), 0) AS confirmed
    FROM orders o2
    LEFT JOIN fills f ON f.order_id = o2.id
    GROUP BY o2.id
) AS c
WHERE c.id = o.id
  AND o.accounting_state IS NULL;

UPDATE orders
SET accounting_state = 'not_confirmed'
WHERE accounting_state IS NULL;

ALTER TABLE orders ALTER COLUMN accounting_state SET DEFAULT 'not_confirmed';
ALTER TABLE orders ALTER COLUMN accounting_state SET NOT NULL;

ALTER TABLE orders DROP CONSTRAINT IF EXISTS orders_accounting_state_check;
ALTER TABLE orders ADD CONSTRAINT orders_accounting_state_check
    CHECK (accounting_state IN (
        'not_confirmed',
        'awaiting_confirmation',
        'partially_confirmed',
        'fully_confirmed',
        'unknown'
    ));

UPDATE orders
SET post_attempted_at = COALESCE(submitted_at, updated_at)
WHERE operating_mode = 'live_trading'
  AND status IN ('submitting', 'submitted', 'partially_filled', 'filled', 'cancelled', 'unknown')
  AND post_attempted_at IS NULL;

UPDATE orders
SET post_resolution = 'needs_review'
WHERE operating_mode = 'live_trading'
  AND accounting_state = 'unknown'
  AND COALESCE(exchange_order_id, '') = ''
  AND post_resolution IS NULL;

ALTER TABLE orders DROP CONSTRAINT IF EXISTS orders_post_resolution_check;
ALTER TABLE orders ADD CONSTRAINT orders_post_resolution_check
    CHECK (
        post_resolution IS NULL
        OR post_resolution IN ('needs_review', 'deemed_not_sent', 'bound_to_exchange_order')
    );
