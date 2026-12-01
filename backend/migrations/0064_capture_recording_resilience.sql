-- Fault-tolerant recording: durable admin-visible events, richer gap metadata, replay integrity mode.

CREATE TABLE IF NOT EXISTS capture_recording_events (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    event_type text NOT NULL,
    outcome text NOT NULL CHECK (outcome IN ('success', 'interrupted', 'failed', 'degraded', 'info')),
    summary text,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    duration_ms bigint,
    condition_id text,
    token_id text,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS capture_recording_events_created_idx
    ON capture_recording_events (created_at DESC);

CREATE INDEX IF NOT EXISTS capture_recording_events_type_idx
    ON capture_recording_events (event_type, created_at DESC);

ALTER TABLE capture_recording_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE capture_recording_events FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS capture_recording_events_admin ON capture_recording_events;
CREATE POLICY capture_recording_events_admin ON capture_recording_events
    FOR SELECT USING (app_is_admin());
DROP POLICY IF EXISTS capture_recording_events_worker ON capture_recording_events;
CREATE POLICY capture_recording_events_worker ON capture_recording_events
    FOR INSERT WITH CHECK (app_is_worker());
DROP POLICY IF EXISTS capture_recording_events_app_read ON capture_recording_events;
CREATE POLICY capture_recording_events_app_read ON capture_recording_events
    FOR SELECT USING (app_is_admin());

GRANT SELECT, INSERT ON capture_recording_events TO pommarket_app, pommarket_worker;

ALTER TABLE clob_capture_gaps
    ADD COLUMN IF NOT EXISTS normalized_reason text,
    ADD COLUMN IF NOT EXISTS source text,
    ADD COLUMN IF NOT EXISTS recovery_status text NOT NULL DEFAULT 'open',
    ADD COLUMN IF NOT EXISTS backfill_status text NOT NULL DEFAULT 'none',
    ADD COLUMN IF NOT EXISTS recovered_at timestamptz;

CREATE INDEX IF NOT EXISTS clob_capture_gaps_open_idx
    ON clob_capture_gaps (ended_at) WHERE ended_at IS NULL;

COMMENT ON COLUMN clob_capture_gaps.normalized_reason IS
    'Canonical outage code: WEBSOCKET_DISCONNECTED, HEARTBEAT_TIMEOUT, STORAGE_UNAVAILABLE, etc.';

-- Replay integrity stored in run config; optional column for indexed filters.
ALTER TABLE gdsm_replay_runs
    ADD COLUMN IF NOT EXISTS replay_integrity_mode text NOT NULL DEFAULT 'gap_aware'
    CHECK (replay_integrity_mode IN ('strict', 'gap_aware', 'diagnostic'));