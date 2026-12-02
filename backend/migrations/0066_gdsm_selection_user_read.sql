-- User-visible GDSM selection audit (GET /api/v1/gdsm/{id}/selection).

ALTER TABLE gdsm_selection_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_selection_runs FORCE ROW LEVEL SECURITY;
ALTER TABLE gdsm_selection_decisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_selection_decisions FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS gdsm_selection_runs_all ON gdsm_selection_runs;
CREATE POLICY gdsm_selection_runs_all ON gdsm_selection_runs FOR ALL
    USING (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_strategies s
            WHERE s.id = gdsm_selection_runs.strategy_id AND s.user_id = app_user_id()
        )
    )
    WITH CHECK (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_strategies s
            WHERE s.id = gdsm_selection_runs.strategy_id AND s.user_id = app_user_id()
        )
    );

DROP POLICY IF EXISTS gdsm_selection_decisions_all ON gdsm_selection_decisions;
CREATE POLICY gdsm_selection_decisions_all ON gdsm_selection_decisions FOR ALL
    USING (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_strategies s
            WHERE s.id = gdsm_selection_decisions.strategy_id AND s.user_id = app_user_id()
        )
    )
    WITH CHECK (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_strategies s
            WHERE s.id = gdsm_selection_decisions.strategy_id AND s.user_id = app_user_id()
        )
    );

GRANT SELECT ON gdsm_selection_runs, gdsm_selection_decisions TO pommarket_app;