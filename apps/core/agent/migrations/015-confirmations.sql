-- Short-lived browser 2FA confirmations requested by an AI connection:
-- turning on "Save without asking me" or confirming a step-up check in Bilibi
-- so the person never types a time-sensitive 2FA code into chat.
CREATE TABLE core_agent_confirmations (
    id text PRIMARY KEY CHECK (id ~ '^[0-9a-f]{32}$'),
    tenant_id bigint NOT NULL,
    user_id bigint NOT NULL,
    step_up_tenant_id bigint NOT NULL,
    step_up_user_id bigint NOT NULL,
    connection_id bigint NOT NULL REFERENCES core_agent_connections(id) ON DELETE CASCADE,
    connection_tenant_id bigint NOT NULL,
    connection_user_id bigint NOT NULL,
    browser_session_hash bytea NOT NULL,
    kind text NOT NULL CHECK (kind IN ('save_without_asking', 'step_up')),
    operation text NOT NULL,
    reason text NOT NULL,
    save_without_asking_until timestamptz,
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'confirmed', 'cancelled', 'expired')),
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    ended_at timestamptz
);
CREATE INDEX core_agent_confirmations_owner_idx
    ON core_agent_confirmations (tenant_id, user_id, status);
CREATE INDEX core_agent_confirmations_connection_idx
    ON core_agent_confirmations (connection_id, status);
