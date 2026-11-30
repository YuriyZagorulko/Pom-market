-- Per-user market data preferences. Parquet stays shared. 0040–0044 are unchanged.

CREATE TABLE IF NOT EXISTS market_data_preferences (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    condition_id text NOT NULL,
    question text,
    category text,
    yes_token_id text,
    no_token_id text,
    capture_enabled boolean NOT NULL DEFAULT false,
    kinds jsonb NOT NULL,
    retention_days integer,
    auto_delete boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK (condition_id LIKE '0x%'),
    CHECK (retention_days IS NULL OR (retention_days BETWEEN 1 AND 3650)),
    UNIQUE (user_id, condition_id)
);

CREATE INDEX IF NOT EXISTS market_data_preferences_user_idx
    ON market_data_preferences (user_id, question);

CREATE TABLE IF NOT EXISTS market_data_cleanup_runs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid REFERENCES users(id) ON DELETE SET NULL,
    dry_run boolean NOT NULL,
    status text NOT NULL CHECK (status IN ('planned', 'completed', 'blocked')),
    planned_bytes bigint NOT NULL DEFAULT 0,
    freed_bytes bigint NOT NULL DEFAULT 0,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS market_data_segment_state (
    segment_id uuid PRIMARY KEY REFERENCES clob_capture_segments(id) ON DELETE CASCADE,
    state text NOT NULL CHECK (state IN ('active', 'repack', 'deleted')),
    freed_bytes bigint NOT NULL DEFAULT 0,
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS clob_capture_segments_condition_idx
    ON clob_capture_segments (condition_id, capture_date);

ALTER TABLE market_data_preferences ENABLE ROW LEVEL SECURITY;
ALTER TABLE market_data_preferences FORCE ROW LEVEL SECURITY;
ALTER TABLE market_data_cleanup_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE market_data_cleanup_runs FORCE ROW LEVEL SECURITY;
ALTER TABLE market_data_segment_state ENABLE ROW LEVEL SECURITY;
ALTER TABLE market_data_segment_state FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS market_data_preferences_owner ON market_data_preferences;
CREATE POLICY market_data_preferences_owner ON market_data_preferences
    FOR ALL USING (app_is_worker() OR app_is_admin() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR app_is_admin() OR user_id = app_user_id());

DROP POLICY IF EXISTS market_data_cleanup_owner ON market_data_cleanup_runs;
CREATE POLICY market_data_cleanup_owner ON market_data_cleanup_runs
    FOR ALL USING (app_is_worker() OR app_is_admin() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR app_is_admin() OR user_id = app_user_id());

DROP POLICY IF EXISTS market_data_segment_state_read ON market_data_segment_state;
CREATE POLICY market_data_segment_state_read ON market_data_segment_state
    FOR SELECT USING (
        app_is_worker() OR app_is_admin() OR EXISTS (
            SELECT 1 FROM clob_capture_segments s
            JOIN market_data_preferences p ON p.condition_id = s.condition_id
            WHERE s.id = market_data_segment_state.segment_id AND p.user_id = app_user_id()
        )
    );
DROP POLICY IF EXISTS market_data_segment_state_worker ON market_data_segment_state;
CREATE POLICY market_data_segment_state_worker ON market_data_segment_state
    FOR ALL USING (app_is_worker()) WITH CHECK (app_is_worker());

DROP POLICY IF EXISTS clob_capture_segments_user_read ON clob_capture_segments;
CREATE POLICY clob_capture_segments_user_read ON clob_capture_segments
    FOR SELECT USING (
        EXISTS (
            SELECT 1 FROM market_data_preferences p
            WHERE p.user_id = app_user_id() AND p.condition_id = clob_capture_segments.condition_id
        )
    );

DROP POLICY IF EXISTS clob_capture_gaps_user_read ON clob_capture_gaps;
CREATE POLICY clob_capture_gaps_user_read ON clob_capture_gaps
    FOR SELECT USING (
        EXISTS (
            SELECT 1 FROM market_data_preferences p
            WHERE p.user_id = app_user_id() AND p.condition_id = clob_capture_gaps.condition_id
        )
    );

DROP POLICY IF EXISTS clob_capture_settings_user_read ON clob_capture_settings;
CREATE POLICY clob_capture_settings_user_read ON clob_capture_settings
    FOR SELECT USING (app_user_id() IS NOT NULL);

DROP POLICY IF EXISTS clob_capture_health_user_read ON clob_capture_health;
CREATE POLICY clob_capture_health_user_read ON clob_capture_health
    FOR SELECT USING (app_user_id() IS NOT NULL);

REVOKE SELECT ON clob_capture_segments FROM pommarket_app;
GRANT SELECT (
    id, session_id, condition_id, token_id, capture_date, status,
    data_start_ms, data_end_ms, row_count, snapshot_count, delta_count,
    trade_count, gap_count, byte_size, checksum, schema_version, detail, loaded_at, updated_at
) ON clob_capture_segments TO pommarket_app;

GRANT SELECT, INSERT, UPDATE, DELETE ON market_data_preferences, market_data_cleanup_runs TO pommarket_app;
GRANT SELECT ON market_data_segment_state TO pommarket_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON market_data_preferences, market_data_cleanup_runs, market_data_segment_state TO pommarket_worker;

CREATE OR REPLACE FUNCTION market_data_peer_policies(p_condition text)
RETURNS TABLE(retention_days integer, auto_delete boolean)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = public
AS $$
    SELECT retention_days, auto_delete
    FROM market_data_preferences
    WHERE condition_id = p_condition
      AND EXISTS (
          SELECT 1 FROM market_data_preferences mine
          WHERE mine.condition_id = p_condition AND mine.user_id = app_user_id()
      );
$$;

REVOKE ALL ON FUNCTION market_data_peer_policies(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION market_data_peer_policies(text) TO pommarket_app, pommarket_worker;
