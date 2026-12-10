-- Short-lived, single-use upload links for AI apps that cannot hold the
-- connection's bearer token. Only the SHA-256 of the link token is stored;
-- the token itself is returned once and never read back.
CREATE TABLE core_document_upload_links (
 id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
 tenant_id bigint NOT NULL REFERENCES tenants(id),
 company_id bigint NOT NULL,
 user_id bigint NOT NULL,
 -- The AI connection that issued it, and the effective permission it held.
 connection_id bigint NOT NULL,
 permission_level text NOT NULL CHECK (permission_level IN ('review', 'skip_review', 'full')),
 file_name text NOT NULL CHECK (length(file_name) BETWEEN 1 AND 255),
 token_hash bytea NOT NULL CHECK (octet_length(token_hash) = 32),
 created_at timestamptz NOT NULL DEFAULT now(),
 expires_at timestamptz NOT NULL,
 consumed_at timestamptz,
 UNIQUE (tenant_id, id),
 UNIQUE (tenant_id, token_hash),
 FOREIGN KEY (tenant_id, company_id) REFERENCES companies(tenant_id, id),
 FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id),
 FOREIGN KEY (tenant_id, connection_id) REFERENCES core_agent_connections(tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX core_document_upload_links_open_idx ON core_document_upload_links(tenant_id, expires_at) WHERE consumed_at IS NULL;
