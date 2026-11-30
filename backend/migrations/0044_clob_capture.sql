-- Public CLOB capture manifests. Parquet lives on disk. Live and paper tables are not touched.
-- 0040, 0041, 0042, and 0043 are unchanged.

CREATE TABLE IF NOT EXISTS clob_capture_settings (
    id integer PRIMARY KEY CHECK (id = 1),
    enabled boolean NOT NULL DEFAULT false,
    warn_bytes bigint NOT NULL DEFAULT 5368709120,
    limit_bytes bigint NOT NULL DEFAULT 21474836480,
    free_floor_bytes bigint NOT NULL DEFAULT 1073741824,
    updated_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO clob_capture_settings (id) VALUES (1) ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS clob_capture_health (
    id integer PRIMARY KEY CHECK (id = 1),
    connection_status text NOT NULL DEFAULT 'stopped',
    last_heartbeat_at timestamptz,
    last_event_at timestamptz,
    subscribed_markets integer NOT NULL DEFAULT 0,
    subscribed_tokens integer NOT NULL DEFAULT 0,
    events_today bigint NOT NULL DEFAULT 0,
    parquet_bytes bigint NOT NULL DEFAULT 0,
    gap_count bigint NOT NULL DEFAULT 0,
    degraded boolean NOT NULL DEFAULT false,
    disk_warning boolean NOT NULL DEFAULT false,
    token_sync jsonb NOT NULL DEFAULT '[]'::jsonb,
    detail text,
    updated_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO clob_capture_health (id) VALUES (1) ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS clob_capture_watchlist (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    condition_id text NOT NULL,
    yes_token_id text NOT NULL,
    no_token_id text,
    question text,
    created_at timestamptz NOT NULL DEFAULT now(),
    removed_at timestamptz
);

CREATE UNIQUE INDEX IF NOT EXISTS clob_capture_watchlist_active
    ON clob_capture_watchlist (condition_id)
    WHERE removed_at IS NULL;

CREATE TABLE IF NOT EXISTS clob_capture_subscriptions (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    condition_id text NOT NULL,
    token_id text NOT NULL,
    outcome text,
    consumers jsonb NOT NULL DEFAULT '[]'::jsonb,
    started_at timestamptz NOT NULL DEFAULT now(),
    ended_at timestamptz
);

CREATE UNIQUE INDEX IF NOT EXISTS clob_capture_subscriptions_active
    ON clob_capture_subscriptions (token_id)
    WHERE ended_at IS NULL;

CREATE TABLE IF NOT EXISTS clob_capture_sessions (
    id uuid PRIMARY KEY,
    started_at timestamptz NOT NULL DEFAULT now(),
    ended_at timestamptz,
    close_reason text,
    status text NOT NULL CHECK (status IN ('open', 'closed'))
);

CREATE TABLE IF NOT EXISTS clob_capture_segments (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    session_id uuid REFERENCES clob_capture_sessions(id),
    condition_id text NOT NULL,
    token_id text NOT NULL,
    capture_date date NOT NULL,
    status text NOT NULL CHECK (status IN ('capturing', 'complete', 'partial', 'interrupted', 'unavailable', 'insufficient_storage')),
    data_start_ms bigint,
    data_end_ms bigint,
    row_count bigint NOT NULL DEFAULT 0,
    snapshot_count bigint NOT NULL DEFAULT 0,
    delta_count bigint NOT NULL DEFAULT 0,
    trade_count bigint NOT NULL DEFAULT 0,
    gap_count bigint NOT NULL DEFAULT 0,
    byte_size bigint NOT NULL DEFAULT 0,
    checksum text,
    schema_version text NOT NULL,
    path text,
    detail text,
    loaded_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS clob_capture_gaps (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    session_id uuid,
    condition_id text,
    token_id text,
    reason text NOT NULL,
    detail text,
    started_at timestamptz NOT NULL DEFAULT now(),
    ended_at timestamptz
);

ALTER TABLE clob_capture_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_settings FORCE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_health ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_health FORCE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_watchlist ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_watchlist FORCE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_subscriptions ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_subscriptions FORCE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_sessions ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_sessions FORCE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_segments ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_segments FORCE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_gaps ENABLE ROW LEVEL SECURITY;
ALTER TABLE clob_capture_gaps FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS clob_capture_settings_read ON clob_capture_settings;
CREATE POLICY clob_capture_settings_read ON clob_capture_settings
    FOR SELECT USING (app_is_worker() OR app_is_admin());
DROP POLICY IF EXISTS clob_capture_settings_admin ON clob_capture_settings;
CREATE POLICY clob_capture_settings_admin ON clob_capture_settings
    FOR UPDATE USING (app_is_admin()) WITH CHECK (app_is_admin());
DROP POLICY IF EXISTS clob_capture_settings_worker ON clob_capture_settings;
CREATE POLICY clob_capture_settings_worker ON clob_capture_settings
    FOR UPDATE USING (app_is_worker()) WITH CHECK (app_is_worker() AND enabled = false);

DROP POLICY IF EXISTS clob_capture_health_read ON clob_capture_health;
CREATE POLICY clob_capture_health_read ON clob_capture_health
    FOR SELECT USING (app_is_worker() OR app_is_admin());
DROP POLICY IF EXISTS clob_capture_health_write ON clob_capture_health;
CREATE POLICY clob_capture_health_write ON clob_capture_health
    FOR UPDATE USING (app_is_worker()) WITH CHECK (app_is_worker());

DROP POLICY IF EXISTS clob_capture_watchlist_read ON clob_capture_watchlist;
CREATE POLICY clob_capture_watchlist_read ON clob_capture_watchlist
    FOR SELECT USING (app_is_worker() OR app_is_admin());
DROP POLICY IF EXISTS clob_capture_watchlist_admin ON clob_capture_watchlist;
CREATE POLICY clob_capture_watchlist_admin ON clob_capture_watchlist
    FOR ALL USING (app_is_admin()) WITH CHECK (app_is_admin());

DROP POLICY IF EXISTS clob_capture_subscriptions_read ON clob_capture_subscriptions;
CREATE POLICY clob_capture_subscriptions_read ON clob_capture_subscriptions
    FOR SELECT USING (app_is_worker() OR app_is_admin());
DROP POLICY IF EXISTS clob_capture_subscriptions_write ON clob_capture_subscriptions;
CREATE POLICY clob_capture_subscriptions_write ON clob_capture_subscriptions
    FOR ALL USING (app_is_worker()) WITH CHECK (app_is_worker());

DROP POLICY IF EXISTS clob_capture_sessions_read ON clob_capture_sessions;
CREATE POLICY clob_capture_sessions_read ON clob_capture_sessions
    FOR SELECT USING (app_is_worker() OR app_is_admin());
DROP POLICY IF EXISTS clob_capture_sessions_write ON clob_capture_sessions;
CREATE POLICY clob_capture_sessions_write ON clob_capture_sessions
    FOR ALL USING (app_is_worker()) WITH CHECK (app_is_worker());

DROP POLICY IF EXISTS clob_capture_segments_read ON clob_capture_segments;
CREATE POLICY clob_capture_segments_read ON clob_capture_segments
    FOR SELECT USING (app_is_worker() OR app_is_admin());
DROP POLICY IF EXISTS clob_capture_segments_write ON clob_capture_segments;
CREATE POLICY clob_capture_segments_write ON clob_capture_segments
    FOR ALL USING (app_is_worker()) WITH CHECK (app_is_worker());

DROP POLICY IF EXISTS clob_capture_gaps_read ON clob_capture_gaps;
CREATE POLICY clob_capture_gaps_read ON clob_capture_gaps
    FOR SELECT USING (app_is_worker() OR app_is_admin());
DROP POLICY IF EXISTS clob_capture_gaps_write ON clob_capture_gaps;
CREATE POLICY clob_capture_gaps_write ON clob_capture_gaps
    FOR ALL USING (app_is_worker()) WITH CHECK (app_is_worker());

GRANT SELECT ON clob_capture_settings, clob_capture_health, clob_capture_watchlist,
    clob_capture_subscriptions, clob_capture_sessions, clob_capture_segments, clob_capture_gaps
    TO pommarket_app;
GRANT UPDATE ON clob_capture_settings TO pommarket_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON clob_capture_watchlist TO pommarket_app;
GRANT SELECT, UPDATE ON clob_capture_health TO pommarket_worker;
GRANT SELECT, UPDATE ON clob_capture_settings TO pommarket_worker;
GRANT SELECT ON clob_capture_watchlist TO pommarket_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON clob_capture_subscriptions, clob_capture_sessions,
    clob_capture_segments, clob_capture_gaps TO pommarket_worker;
