-- Structured GDSM decision audit for historical replay.

CREATE TABLE IF NOT EXISTS gdsm_replay_decisions (
    run_id uuid NOT NULL REFERENCES gdsm_replay_runs(id) ON DELETE CASCADE,
    decision_id text NOT NULL,
    step_index bigint NOT NULL,
    historical_ts bigint NOT NULL,
    processing_ts timestamptz NOT NULL DEFAULT now(),
    condition_id text NOT NULL DEFAULT '',
    action text NOT NULL,
    payload jsonb NOT NULL,
    PRIMARY KEY (run_id, decision_id)
);

CREATE INDEX IF NOT EXISTS gdsm_replay_decisions_run_step ON gdsm_replay_decisions (run_id, step_index);
CREATE INDEX IF NOT EXISTS gdsm_replay_decisions_run_ts ON gdsm_replay_decisions (run_id, historical_ts);
CREATE INDEX IF NOT EXISTS gdsm_replay_decisions_action ON gdsm_replay_decisions (run_id, action);

ALTER TABLE gdsm_replay_runs ADD COLUMN IF NOT EXISTS audit_summary jsonb;

ALTER TABLE gdsm_replay_decisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_replay_decisions FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS gdsm_replay_decisions_all ON gdsm_replay_decisions;
CREATE POLICY gdsm_replay_decisions_all ON gdsm_replay_decisions FOR ALL
    USING (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_replay_runs r
            WHERE r.id = gdsm_replay_decisions.run_id AND r.user_id = app_user_id()
        )
    )
    WITH CHECK (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_replay_runs r
            WHERE r.id = gdsm_replay_decisions.run_id AND r.user_id = app_user_id()
        )
    );

GRANT SELECT, INSERT, UPDATE, DELETE ON gdsm_replay_decisions TO pommarket_app, pommarket_worker;