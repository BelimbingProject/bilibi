-- Transport receipts. The caller holds the random key, never the database.
CREATE TABLE base_agent_api_commits (
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    request_hash bytea NOT NULL CHECK (octet_length(request_hash) = 32),
    binding bytea NOT NULL CHECK (octet_length(binding) = 32),
    answer jsonb,
    PRIMARY KEY (tenant_id, request_hash)
);
