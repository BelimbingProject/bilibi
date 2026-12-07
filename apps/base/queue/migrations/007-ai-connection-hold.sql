-- Record the originating AI connection as a historical reference (no Core FK)
-- and add the 'held' state so turning a tenant's AI Connect off can hold
-- not-yet-started AI-queued jobs until their starter resumes or cancels them.
ALTER TABLE base_queue_jobs
    ADD COLUMN ai_connection_id bigint CHECK (ai_connection_id > 0),
    ADD COLUMN held_at timestamptz,
    ADD COLUMN hold_reason varchar(64),
    DROP CONSTRAINT base_queue_jobs_state_check,
    ADD CONSTRAINT base_queue_jobs_state_check CHECK (
        state IN ('available','scheduled','executing','retryable','held','completed','cancelled','discarded')
    ),
    ADD CONSTRAINT base_queue_jobs_ai_actor_check CHECK (
        actor_kind = 'user' OR ai_connection_id IS NULL
    ),
    ADD CONSTRAINT base_queue_jobs_hold_check CHECK (
        (state = 'held') = (held_at IS NOT NULL AND hold_reason IS NOT NULL)
    ),
    ADD CONSTRAINT base_queue_jobs_hold_reason_check CHECK (
        hold_reason IS NULL OR hold_reason ~ '^[a-z][a-z0-9_]{0,63}$'
    );

CREATE INDEX base_queue_ai_holdable ON base_queue_jobs (tenant_id, id)
WHERE ai_connection_id IS NOT NULL
    AND state IN ('available', 'scheduled')
    AND attempt = 0
    AND attempted_at IS NULL;
