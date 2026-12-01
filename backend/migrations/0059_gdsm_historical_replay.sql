-- GDSM historical replay (worker-driven). Isolated from live/paper GDSM strategies and orders.

CREATE TABLE IF NOT EXISTS gdsm_replay_runs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    status text NOT NULL CHECK (status IN ('draft', 'ready', 'running', 'paused', 'completed', 'failed', 'stopped')),
    fingerprint text,
    config jsonb NOT NULL DEFAULT '{}'::jsonb,
    progress jsonb NOT NULL DEFAULT '{}'::jsonb,
    resume jsonb,
    report jsonb,
    error text,
    worker_id text,
    locked_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    started_at timestamptz,
    finished_at timestamptz
);

CREATE INDEX IF NOT EXISTS gdsm_replay_runs_user_created ON gdsm_replay_runs (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS gdsm_replay_runs_status ON gdsm_replay_runs (status) WHERE status IN ('running', 'ready');

CREATE TABLE IF NOT EXISTS gdsm_replay_journal (
    id bigserial PRIMARY KEY,
    run_id uuid NOT NULL REFERENCES gdsm_replay_runs(id) ON DELETE CASCADE,
    step_index bigint NOT NULL,
    event_ts bigint NOT NULL,
    payload jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (run_id, step_index)
);

CREATE INDEX IF NOT EXISTS gdsm_replay_journal_run_ts ON gdsm_replay_journal (run_id, event_ts);

ALTER TABLE gdsm_replay_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_replay_runs FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS gdsm_replay_runs_all ON gdsm_replay_runs;
CREATE POLICY gdsm_replay_runs_all ON gdsm_replay_runs FOR ALL
    USING (app_is_worker() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR user_id = app_user_id());

ALTER TABLE gdsm_replay_journal ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_replay_journal FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS gdsm_replay_journal_all ON gdsm_replay_journal;
CREATE POLICY gdsm_replay_journal_all ON gdsm_replay_journal FOR ALL
    USING (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_replay_runs r
            WHERE r.id = gdsm_replay_journal.run_id AND r.user_id = app_user_id()
        )
    )
    WITH CHECK (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_replay_runs r
            WHERE r.id = gdsm_replay_journal.run_id AND r.user_id = app_user_id()
        )
    );

GRANT SELECT, INSERT, UPDATE, DELETE ON gdsm_replay_runs TO pommarket_app, pommarket_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON gdsm_replay_journal TO pommarket_app, pommarket_worker;
GRANT USAGE, SELECT ON SEQUENCE gdsm_replay_journal_id_seq TO pommarket_app, pommarket_worker;