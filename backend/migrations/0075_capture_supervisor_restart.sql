-- Supervisor may restart a capture whose recorder is stuck (status.json error/stale heartbeat)
-- after a backoff. The timestamp lives on clob_capture_settings id=1; only the worker role,
-- with app.role=worker, may record it (same SECURITY DEFINER pattern as 0058).

ALTER TABLE clob_capture_settings
    ADD COLUMN IF NOT EXISTS supervisor_last_restart_at timestamptz;

CREATE OR REPLACE FUNCTION capture_supervisor_note_restart()
RETURNS timestamptz
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = public
AS $$
DECLARE
    touched timestamptz;
BEGIN
    IF session_user::text <> 'pommarket_worker' THEN
        RAISE EXCEPTION 'capture_supervisor_note_restart: forbidden database role %', session_user
            USING ERRCODE = '42501';
    END IF;
    IF app_role() IS DISTINCT FROM 'worker' THEN
        RAISE EXCEPTION 'capture_supervisor_note_restart: app.role must be worker'
            USING ERRCODE = '42501';
    END IF;
    UPDATE clob_capture_settings SET
        supervisor_last_restart_at = now(),
        updated_at = now()
    WHERE id = 1;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'capture_supervisor_note_restart: settings row missing';
    END IF;
    SELECT supervisor_last_restart_at INTO touched FROM clob_capture_settings WHERE id = 1;
    RETURN touched;
END;
$$;

ALTER FUNCTION capture_supervisor_note_restart() OWNER TO pommarket;

COMMENT ON FUNCTION capture_supervisor_note_restart() IS
    'Records a supervisor recorder restart on clob_capture_settings id=1. Callable only as pommarket_worker with app.role=worker.';

REVOKE ALL ON FUNCTION capture_supervisor_note_restart() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION capture_supervisor_note_restart() TO pommarket_worker;