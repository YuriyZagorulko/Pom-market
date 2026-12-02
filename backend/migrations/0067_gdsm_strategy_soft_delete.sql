-- Soft-delete GDSM paper strategies; retain journal and selection audit rows.

ALTER TABLE gdsm_strategies
    ADD COLUMN IF NOT EXISTS deleted_at timestamptz;

CREATE INDEX IF NOT EXISTS gdsm_strategies_active_user
    ON gdsm_strategies (user_id, created_at DESC)
    WHERE deleted_at IS NULL;

CREATE INDEX IF NOT EXISTS gdsm_strategies_active_running
    ON gdsm_strategies (updated_at)
    WHERE status = 'running' AND deleted_at IS NULL;