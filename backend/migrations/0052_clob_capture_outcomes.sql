-- Multi-outcome token metadata per watchlist market. YES/NO columns remain for legacy consumers (GDSM, UI).

CREATE TABLE IF NOT EXISTS clob_capture_outcomes (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    watchlist_id uuid NOT NULL REFERENCES clob_capture_watchlist (id) ON DELETE CASCADE,
    condition_id text NOT NULL,
    outcome_index integer NOT NULL,
    outcome_name text NOT NULL,
    token_id text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT clob_capture_outcomes_index_nonneg CHECK (outcome_index >= 0),
    UNIQUE (watchlist_id, outcome_index),
    UNIQUE (condition_id, token_id)
);

CREATE INDEX IF NOT EXISTS clob_capture_outcomes_watch_idx
    ON clob_capture_outcomes (watchlist_id, outcome_index);

ALTER TABLE clob_capture_watchlist
    ADD COLUMN IF NOT EXISTS gamma_event_id text;

ALTER TABLE clob_capture_outcomes ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_outcomes FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS clob_capture_outcomes_admin ON clob_capture_outcomes;
CREATE POLICY clob_capture_outcomes_admin ON clob_capture_outcomes
    FOR ALL USING (app_is_admin()) WITH CHECK (app_is_admin());

DROP POLICY IF EXISTS clob_capture_outcomes_read ON clob_capture_outcomes;
CREATE POLICY clob_capture_outcomes_read ON clob_capture_outcomes
    FOR SELECT USING (app_is_worker() OR app_is_admin() OR current_setting('app.role', true) = 'user');

GRANT SELECT ON clob_capture_outcomes TO pommarket_app, pommarket_worker;
GRANT INSERT, UPDATE, DELETE ON clob_capture_outcomes TO pommarket_app;

-- Backfill binary YES/NO rows so capture subscribes via outcomes table.
INSERT INTO clob_capture_outcomes (watchlist_id, condition_id, outcome_index, outcome_name, token_id)
SELECT w.id, w.condition_id, 0, 'Yes', w.yes_token_id
FROM clob_capture_watchlist w
WHERE w.removed_at IS NULL AND w.yes_token_id <> ''
ON CONFLICT (condition_id, token_id) DO NOTHING;

INSERT INTO clob_capture_outcomes (watchlist_id, condition_id, outcome_index, outcome_name, token_id)
SELECT w.id, w.condition_id, 1, 'No', w.no_token_id
FROM clob_capture_watchlist w
WHERE w.removed_at IS NULL AND w.no_token_id IS NOT NULL AND w.no_token_id <> ''
ON CONFLICT (condition_id, token_id) DO NOTHING;