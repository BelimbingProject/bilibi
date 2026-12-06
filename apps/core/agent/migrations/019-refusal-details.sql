-- Ended access-token digests kept so a bearer refusal names why the connection
-- ended to the token's holder without keeping live rows in core_agent_tokens.
CREATE TABLE core_agent_ended_tokens (
 token_hash bytea PRIMARY KEY CHECK (octet_length(token_hash) = 32),
 connection_id bigint NOT NULL REFERENCES core_agent_connections(id) ON DELETE CASCADE,
 ended_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX core_agent_ended_tokens_connection_idx ON core_agent_ended_tokens(connection_id);

-- Latest refusal per connection, shown on AI Connect and the status-bar AI panel.
CREATE TABLE core_agent_connection_refusals (
 connection_id bigint PRIMARY KEY REFERENCES core_agent_connections(id) ON DELETE CASCADE,
 tenant_id bigint NOT NULL REFERENCES tenants(id),
 reason text NOT NULL,
 occurred_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX core_agent_connection_refusals_tenant_idx ON core_agent_connection_refusals(tenant_id);
