-- Unified historical market catalog metadata and admin audit trail.

ALTER TABLE clob_capture_watchlist
    ADD COLUMN IF NOT EXISTS market_slug text,
    ADD COLUMN IF NOT EXISTS event_slug text,
    ADD COLUMN IF NOT EXISTS end_ts_ms bigint,
    ADD COLUMN IF NOT EXISTS category text,
    ADD COLUMN IF NOT EXISTS record_enabled boolean NOT NULL DEFAULT true;

CREATE INDEX IF NOT EXISTS clob_capture_watchlist_slug_idx
    ON clob_capture_watchlist (market_slug)
    WHERE market_slug IS NOT NULL AND removed_at IS NULL;

CREATE TABLE IF NOT EXISTS historical_data_audit (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    actor_id uuid REFERENCES users (id) ON DELETE SET NULL,
    action text NOT NULL,
    condition_id text,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS historical_data_audit_created_idx
    ON historical_data_audit (created_at DESC);

ALTER TABLE historical_data_audit ENABLE ROW LEVEL SECURITY;
ALTER TABLE historical_data_audit FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS historical_data_audit_admin ON historical_data_audit;
CREATE POLICY historical_data_audit_admin ON historical_data_audit
    FOR ALL
    USING (app_is_admin())
    WITH CHECK (app_is_admin());

DROP POLICY IF EXISTS historical_data_audit_worker ON historical_data_audit;
CREATE POLICY historical_data_audit_worker ON historical_data_audit
    FOR ALL
    USING (app_is_worker())
    WITH CHECK (app_is_worker());

GRANT SELECT, INSERT ON historical_data_audit TO pommarket_app;

-- Shared catalog read for authenticated users (global archive, not per-user prefs).

DROP POLICY IF EXISTS clob_capture_watchlist_read ON clob_capture_watchlist;
CREATE POLICY clob_capture_watchlist_read ON clob_capture_watchlist
    FOR SELECT USING (app_is_worker() OR app_is_admin() OR current_setting('app.role', true) = 'user');

DROP POLICY IF EXISTS clob_capture_segments_user_read ON clob_capture_segments;
CREATE POLICY clob_capture_segments_user_read ON clob_capture_segments
    FOR SELECT USING (
        EXISTS (
            SELECT 1 FROM market_data_preferences p
            WHERE p.user_id = app_user_id() AND p.condition_id = clob_capture_segments.condition_id
        )
        OR EXISTS (
            SELECT 1 FROM clob_capture_watchlist w
            WHERE w.removed_at IS NULL AND w.condition_id = clob_capture_segments.condition_id
        )
    );

DROP POLICY IF EXISTS clob_capture_gaps_user_read ON clob_capture_gaps;
CREATE POLICY clob_capture_gaps_user_read ON clob_capture_gaps
    FOR SELECT USING (
        EXISTS (
            SELECT 1 FROM market_data_preferences p
            WHERE p.user_id = app_user_id() AND p.condition_id = clob_capture_gaps.condition_id
        )
        OR EXISTS (
            SELECT 1 FROM clob_capture_watchlist w
            WHERE w.removed_at IS NULL AND w.condition_id = clob_capture_gaps.condition_id
        )
    );

DROP POLICY IF EXISTS clob_capture_subscriptions_user_read ON clob_capture_subscriptions;
CREATE POLICY clob_capture_subscriptions_user_read ON clob_capture_subscriptions
    FOR SELECT USING (app_is_worker() OR app_is_admin() OR current_setting('app.role', true) = 'user');