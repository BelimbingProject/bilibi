-- Transport receipts. The caller holds the random key, never the database.
CREATE TABLE base_agent_api_commits (
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    request_hash bytea PRIMARY KEY CHECK (octet_length(request_hash) = 32),
    binding bytea NOT NULL CHECK (octet_length(binding) = 32),
    answer jsonb,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    answered_at timestamptz,
    CHECK ((answer IS NULL) = (answered_at IS NULL))
);
