-- Answers live in chat history, subject to chat retention.
CREATE TABLE core_agent_standing_requests (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    user_id bigint NOT NULL,
    company_id bigint,
    connection_id bigint NOT NULL REFERENCES core_agent_connections(id) ON DELETE CASCADE,
    request_text text NOT NULL CHECK (length(btrim(request_text)) BETWEEN 1 AND 3000),
    frequency text NOT NULL CHECK (frequency IN ('daily','weekly','monthly')),
    at_minute smallint NOT NULL CHECK (at_minute BETWEEN 0 AND 1439),
    weekday smallint CHECK (weekday BETWEEN 1 AND 7),
    monthday smallint CHECK (monthday BETWEEN 1 AND 28),
    timezone text NOT NULL,
    paused boolean NOT NULL DEFAULT false,
    next_run_at timestamptz NOT NULL,
    last_run_at timestamptz,
    last_result text,
    conversation_id text UNIQUE REFERENCES core_agent_chat_conversations(id) ON DELETE SET NULL,
    message_id text REFERENCES core_agent_chat_messages(id) ON DELETE SET NULL,
    missed_at timestamptz,
    version bigint NOT NULL DEFAULT 1,
    CHECK ((frequency='weekly') = (weekday IS NOT NULL)),
    CHECK ((frequency='monthly') = (monthday IS NOT NULL)),
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX core_agent_requests_owner ON core_agent_standing_requests(tenant_id,user_id,id);
CREATE INDEX core_agent_requests_due ON core_agent_standing_requests(tenant_id,next_run_at) WHERE NOT paused;
CREATE INDEX core_agent_requests_missed ON core_agent_standing_requests(tenant_id,last_run_at)
    WHERE NOT paused AND missed_at IS NULL;
ALTER TABLE core_agent_chat_messages ADD COLUMN scheduled boolean NOT NULL DEFAULT false;
CREATE INDEX core_agent_scheduled_work ON core_agent_chat_messages(tenant_id,user_id,connection_id)
    WHERE scheduled AND status IN ('queued','delivered','read');
