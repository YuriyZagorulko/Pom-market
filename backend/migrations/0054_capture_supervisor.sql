-- Capture Supervisor desired state (reboot resume + API orchestration).

ALTER TABLE clob_capture_settings
    ADD COLUMN IF NOT EXISTS supervisor_desired text NOT NULL DEFAULT 'stopped'
        CONSTRAINT clob_capture_supervisor_desired_check
        CHECK (supervisor_desired IN ('running', 'stopped')),
    ADD COLUMN IF NOT EXISTS supervisor_version bigint NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS supervisor_operation text NOT NULL DEFAULT 'idle'
        CONSTRAINT clob_capture_supervisor_operation_check
        CHECK (supervisor_operation IN ('idle', 'starting', 'stopping')),
    ADD COLUMN IF NOT EXISTS supervisor_last_error text,
    ADD COLUMN IF NOT EXISTS supervisor_last_error_stage text,
    ADD COLUMN IF NOT EXISTS supervisor_last_reconcile_at timestamptz;

COMMENT ON COLUMN clob_capture_settings.supervisor_desired IS 'running = resume capture after reboot; stopped = never auto-start';
COMMENT ON COLUMN clob_capture_settings.supervisor_version IS 'Monotonic version for Start/Stop race safety';

GRANT SELECT, UPDATE (
    supervisor_desired,
    supervisor_version,
    supervisor_operation,
    supervisor_last_error,
    supervisor_last_error_stage,
    supervisor_last_reconcile_at,
    enabled,
    updated_at
) ON clob_capture_settings TO pommarket_worker;