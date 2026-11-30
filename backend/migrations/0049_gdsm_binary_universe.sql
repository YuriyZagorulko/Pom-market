-- GDSM may quote any binary market and record a sequential quote mode.
-- Copy-trading tables are unchanged. Existing asymmetric rows stay valid.

ALTER TABLE gdsm_strategies DROP CONSTRAINT gdsm_strategies_quote_mode_check;
ALTER TABLE gdsm_strategies ADD CONSTRAINT gdsm_strategies_quote_mode_check
    CHECK (quote_mode IN ('simultaneous', 'asymmetric', 'sequential', 'hybrid'));

CREATE POLICY gdsm_strategies_admin_read ON gdsm_strategies
    FOR SELECT USING (app_is_admin());
CREATE POLICY gdsm_journal_admin_read ON gdsm_journal
    FOR SELECT USING (app_is_admin());
