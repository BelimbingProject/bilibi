-- Keep the pending occurrence separate from the next company or tenant check.
ALTER TABLE core_agent_standing_requests ADD COLUMN retry_at timestamptz;

UPDATE core_agent_standing_requests
SET retry_at = CASE WHEN last_result <> 'queue_full' THEN next_run_at END,
    next_run_at = last_run_at,
    uncollected_at = CASE WHEN message_id IS NOT NULL THEN uncollected_at END,
    missed_at = CASE WHEN message_id IS NOT NULL THEN missed_at END
WHERE last_result IN ('queue_full', 'company_unavailable', 'away')
  AND last_run_at IS NOT NULL AND NOT paused AND deleted_at IS NULL;
