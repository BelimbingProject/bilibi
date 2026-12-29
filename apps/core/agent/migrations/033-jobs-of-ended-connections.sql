-- A connection revoked or switched off before Queue kept a marker for it may
-- still have jobs waiting. Record the marker so they follow their worker's
-- policy like the jobs of a connection ended from now on. A replaced
-- connection keeps its jobs: its owner approved the same app again.
INSERT INTO base_queue_ai_connection_holds (ai_connection_id, hold_reason)
SELECT id, CASE WHEN revoked_at IS NULL THEN 'ai_connection_off' ELSE 'ai_connection_revoked' END
FROM core_agent_connections
WHERE (revoked_at IS NOT NULL AND end_reason IS DISTINCT FROM 'replaced')
   OR (revoked_at IS NULL AND enabled_session_id IS NULL)
ON CONFLICT (ai_connection_id) DO NOTHING;
