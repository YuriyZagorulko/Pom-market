-- Capture health row can be created by the recorder after a full capture reset.
--
-- 0044 seeded id=1 and granted only SELECT/UPDATE to the worker: the RLS policy was
-- FOR UPDATE. Deleting the row to clear stale metadata therefore left the recorder
-- unable to recreate it (the writer is an UPDATE), and the API/supervisor lost health.
-- The recorder now UPSERTs; this adds the missing INSERT grant and policy. Existing
-- SELECT/UPDATE policies and the admin read policy are unchanged.

GRANT INSERT ON clob_capture_health TO pommarket_worker;

DROP POLICY IF EXISTS clob_capture_health_insert ON clob_capture_health;
CREATE POLICY clob_capture_health_insert ON clob_capture_health
    FOR INSERT WITH CHECK (app_is_worker());