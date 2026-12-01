-- Per-market historical capture retention on admin watchlist (not copy trading).

ALTER TABLE clob_capture_watchlist
    ADD COLUMN IF NOT EXISTS max_storage_bytes bigint,
    ADD COLUMN IF NOT EXISTS retention_days integer,
    ADD COLUMN IF NOT EXISTS retention_enabled boolean NOT NULL DEFAULT false;

COMMENT ON COLUMN clob_capture_watchlist.max_storage_bytes IS 'Max on-disk bytes for this condition_id (NULL = unlimited). Uses segment byte_size and file metadata.';
COMMENT ON COLUMN clob_capture_watchlist.retention_days IS 'Max age of segment data in days (NULL = unlimited when retention_enabled).';
COMMENT ON COLUMN clob_capture_watchlist.retention_enabled IS 'When true, worker may delete complete segments per max_storage_bytes and retention_days.';

CREATE TABLE IF NOT EXISTS clob_capture_retention_runs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    watchlist_id uuid REFERENCES clob_capture_watchlist (id) ON DELETE SET NULL,
    condition_id text NOT NULL,
    ran_at timestamptz NOT NULL DEFAULT now(),
    dry_run boolean NOT NULL,
    trigger_reason text NOT NULL,
    segments_deleted integer NOT NULL DEFAULT 0,
    rows_deleted bigint NOT NULL DEFAULT 0,
    bytes_freed bigint NOT NULL DEFAULT 0,
    result text NOT NULL DEFAULT 'ok',
    detail jsonb NOT NULL DEFAULT '{}'::jsonb
);

CREATE INDEX IF NOT EXISTS clob_capture_retention_runs_condition_idx
    ON clob_capture_retention_runs (condition_id, ran_at DESC);

ALTER TABLE clob_capture_retention_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_retention_runs FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS clob_capture_retention_runs_admin ON clob_capture_retention_runs;
CREATE POLICY clob_capture_retention_runs_admin ON clob_capture_retention_runs
    FOR ALL TO pommarket_app
    USING (app_role() = 'admin')
    WITH CHECK (app_role() = 'admin');

DROP POLICY IF EXISTS clob_capture_retention_runs_read ON clob_capture_retention_runs;
CREATE POLICY clob_capture_retention_runs_read ON clob_capture_retention_runs
    FOR SELECT TO pommarket_app, pommarket_worker
    USING (app_role() IN ('admin', 'user', 'worker'));

GRANT SELECT, INSERT ON clob_capture_retention_runs TO pommarket_app, pommarket_worker;