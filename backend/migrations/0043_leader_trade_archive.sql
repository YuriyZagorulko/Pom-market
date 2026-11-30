-- Leader-trade archive manifests. Parquet lives on disk. Live and paper tables are not touched.
-- 0040, 0041, and 0042 are unchanged.

CREATE TABLE IF NOT EXISTS leader_trade_archives (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    wallet text NOT NULL,
    period_start_s bigint NOT NULL,
    period_end_s bigint NOT NULL,
    detection_lag_ms bigint NOT NULL,
    status text NOT NULL CHECK (status IN ('complete', 'partial', 'incomplete', 'unavailable')),
    row_count bigint NOT NULL DEFAULT 0,
    fetched_count bigint NOT NULL DEFAULT 0,
    transaction_count bigint NOT NULL DEFAULT 0,
    market_count bigint NOT NULL DEFAULT 0,
    byte_size bigint NOT NULL DEFAULT 0,
    content_sha256 text,
    next_cursor text,
    timestamp_unit text,
    trade_id_field text NOT NULL DEFAULT 'absent',
    error text,
    files jsonb NOT NULL DEFAULT '[]'::jsonb,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (wallet, period_start_s, period_end_s, detection_lag_ms)
);

ALTER TABLE leader_trade_archives ENABLE ROW LEVEL SECURITY;
ALTER TABLE leader_trade_archives FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS leader_trade_archives_read ON leader_trade_archives;
CREATE POLICY leader_trade_archives_read ON leader_trade_archives
    FOR SELECT
    USING (app_is_worker() OR app_is_admin() OR app_role() = 'user');

DROP POLICY IF EXISTS leader_trade_archives_write ON leader_trade_archives;
CREATE POLICY leader_trade_archives_write ON leader_trade_archives
    FOR ALL
    USING (app_is_worker())
    WITH CHECK (app_is_worker());

GRANT SELECT ON leader_trade_archives TO pommarket_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON leader_trade_archives TO pommarket_worker;
