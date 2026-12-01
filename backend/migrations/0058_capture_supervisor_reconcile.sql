-- Narrow Supervisor reconcile metadata updates while capture enabled=true.
-- Worker RLS on clob_capture_settings blocks direct UPDATE when enabled (0044).

CREATE OR REPLACE FUNCTION capture_supervisor_note_reconcile(p_error text, p_stage text)
RETURNS timestamptz
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = public
AS $$
DECLARE
    touched timestamptz;
BEGIN
    IF session_user::text <> 'pommarket_worker' THEN
        RAISE EXCEPTION 'capture_supervisor_note_reconcile: forbidden database role %', session_user
            USING ERRCODE = '42501';
    END IF;
    IF app_role() IS DISTINCT FROM 'worker' THEN
        RAISE EXCEPTION 'capture_supervisor_note_reconcile: app.role must be worker'
            USING ERRCODE = '42501';
    END IF;
    UPDATE clob_capture_settings SET
        supervisor_last_reconcile_at = now(),
        supervisor_last_error = p_error,
        supervisor_last_error_stage = p_stage,
        supervisor_operation = CASE
            WHEN supervisor_operation IN ('starting', 'stopping') THEN supervisor_operation
            ELSE 'idle'
        END,
        updated_at = now()
    WHERE id = 1;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'capture_supervisor_note_reconcile: settings row missing';
    END IF;
    SELECT supervisor_last_reconcile_at INTO touched FROM clob_capture_settings WHERE id = 1;
    RETURN touched;
END;
$$;

ALTER FUNCTION capture_supervisor_note_reconcile(text, text) OWNER TO pommarket;

COMMENT ON FUNCTION capture_supervisor_note_reconcile(text, text) IS
    'Updates supervisor reconcile metadata on clob_capture_settings id=1. Callable only as pommarket_worker with app.role=worker.';

REVOKE ALL ON FUNCTION capture_supervisor_note_reconcile(text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION capture_supervisor_note_reconcile(text, text) TO pommarket_worker;