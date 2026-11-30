-- Incremental market-data rollups. 0040–0045 are unchanged.

CREATE TABLE IF NOT EXISTS market_data_rollups (
    segment_id uuid NOT NULL REFERENCES clob_capture_segments(id) ON DELETE CASCADE,
    token_id text NOT NULL,
    bucket_ms bigint NOT NULL,
    bucket_start_ms bigint NOT NULL,
    metric text NOT NULL,
    quality text NOT NULL,
    value numeric,
    source_checksum text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (segment_id, token_id, bucket_ms, bucket_start_ms, metric)
);

ALTER TABLE market_data_rollups ENABLE ROW LEVEL SECURITY;
ALTER TABLE market_data_rollups FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS market_data_rollups_read ON market_data_rollups;
CREATE POLICY market_data_rollups_read ON market_data_rollups
    FOR SELECT USING (
        app_is_worker() OR app_is_admin() OR EXISTS (
            SELECT 1 FROM clob_capture_segments s
            JOIN market_data_preferences p ON p.condition_id = s.condition_id
            WHERE s.id = market_data_rollups.segment_id AND p.user_id = app_user_id()
        )
    );
DROP POLICY IF EXISTS market_data_rollups_worker ON market_data_rollups;
CREATE POLICY market_data_rollups_worker ON market_data_rollups
    FOR ALL USING (app_is_worker()) WITH CHECK (app_is_worker());

GRANT SELECT ON market_data_rollups TO pommarket_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON market_data_rollups TO pommarket_worker;
