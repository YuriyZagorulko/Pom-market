-- Explicit archive integrity checks.
--
-- This is deliberately separate from Historical Replay: a replay validates only the
-- catalog scope it needs (no hashing, no full-tree scan), while "Check data integrity"
-- walks the whole archive, hashes every new or changed segment and records the result.
--
-- `historical_integrity_files` is the durable per-file state. A later run may reuse a
-- row only when the size and modification time still match, so an unchanged file does
-- not have to be read again, and a changed one always does.

CREATE TABLE IF NOT EXISTS historical_integrity_runs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    status text NOT NULL CHECK (
        status IN ('queued', 'running', 'completed', 'completed_with_errors', 'failed', 'cancelled')
    ),
    requested_by uuid REFERENCES users (id) ON DELETE SET NULL,
    worker_id text,
    locked_at timestamptz,
    heartbeat_at timestamptz,
    started_at timestamptz,
    finished_at timestamptz,
    files_total bigint NOT NULL DEFAULT 0,
    files_checked bigint NOT NULL DEFAULT 0,
    files_reused bigint NOT NULL DEFAULT 0,
    files_new bigint NOT NULL DEFAULT 0,
    files_changed bigint NOT NULL DEFAULT 0,
    files_ok bigint NOT NULL DEFAULT 0,
    files_corrupt bigint NOT NULL DEFAULT 0,
    files_unreadable bigint NOT NULL DEFAULT 0,
    files_missing bigint NOT NULL DEFAULT 0,
    files_removed bigint NOT NULL DEFAULT 0,
    bytes_checked bigint NOT NULL DEFAULT 0,
    current_path text,
    error text,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS historical_integrity_runs_created_idx
    ON historical_integrity_runs (created_at DESC);

CREATE INDEX IF NOT EXISTS historical_integrity_runs_active_idx
    ON historical_integrity_runs (status) WHERE status IN ('queued', 'running');

CREATE TABLE IF NOT EXISTS historical_integrity_files (
    path text PRIMARY KEY,
    bytes bigint NOT NULL,
    modified_ms bigint NOT NULL,
    sha256 text,
    seal_sha256 text,
    status text NOT NULL CHECK (
        status IN ('ok', 'corrupt', 'unreadable', 'changed_since_seal', 'missing')
    ),
    error text,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    run_id uuid,
    checked_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS historical_integrity_files_problem_idx
    ON historical_integrity_files (status) WHERE status <> 'ok';

ALTER TABLE historical_integrity_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE historical_integrity_runs FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS historical_integrity_runs_worker ON historical_integrity_runs;
CREATE POLICY historical_integrity_runs_worker ON historical_integrity_runs
    FOR ALL
    USING (app_is_worker())
    WITH CHECK (app_is_worker());

DROP POLICY IF EXISTS historical_integrity_runs_read ON historical_integrity_runs;
CREATE POLICY historical_integrity_runs_read ON historical_integrity_runs
    FOR SELECT USING (app_role() IN ('admin', 'user'));

DROP POLICY IF EXISTS historical_integrity_runs_request ON historical_integrity_runs;
CREATE POLICY historical_integrity_runs_request ON historical_integrity_runs
    FOR INSERT WITH CHECK (app_role() IN ('admin', 'user'));

DROP POLICY IF EXISTS historical_integrity_runs_cancel ON historical_integrity_runs;
CREATE POLICY historical_integrity_runs_cancel ON historical_integrity_runs
    FOR UPDATE
    USING (app_role() IN ('admin', 'user'))
    WITH CHECK (app_role() IN ('admin', 'user'));

ALTER TABLE historical_integrity_files ENABLE ROW LEVEL SECURITY;
ALTER TABLE historical_integrity_files FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS historical_integrity_files_worker ON historical_integrity_files;
CREATE POLICY historical_integrity_files_worker ON historical_integrity_files
    FOR ALL
    USING (app_is_worker())
    WITH CHECK (app_is_worker());

DROP POLICY IF EXISTS historical_integrity_files_read ON historical_integrity_files;
CREATE POLICY historical_integrity_files_read ON historical_integrity_files
    FOR SELECT USING (app_role() IN ('admin', 'user'));

GRANT SELECT, INSERT, UPDATE, DELETE ON historical_integrity_runs TO pommarket_app, pommarket_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON historical_integrity_files TO pommarket_app, pommarket_worker;
