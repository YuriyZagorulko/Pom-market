-- Precomputed analytics snapshot for completed historical replay runs.

ALTER TABLE gdsm_replay_runs ADD COLUMN IF NOT EXISTS analytics_report jsonb;

CREATE INDEX IF NOT EXISTS gdsm_replay_runs_analytics ON gdsm_replay_runs (id)
    WHERE analytics_report IS NOT NULL;