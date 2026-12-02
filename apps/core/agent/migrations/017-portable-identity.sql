-- Portable AI Connect continuity across a staff person's memberships (ADR 21).
-- Connections approved under portable sign-in authority record the portable
-- identity_id; tenant-SSO and company-provider connections keep NULL and remain
-- strictly tenant-bound.
ALTER TABLE core_agent_authorization_codes
    ADD COLUMN identity_id bigint REFERENCES user_identities(id) ON DELETE CASCADE;

ALTER TABLE core_agent_connections
    ADD COLUMN identity_id bigint REFERENCES user_identities(id) ON DELETE CASCADE;

UPDATE core_agent_connections c
SET identity_id = u.identity_id
FROM users u
JOIN user_identities i ON i.id = u.identity_id
WHERE c.tenant_id = u.tenant_id
  AND c.user_id = u.id
  AND c.provider_token_hash IS NULL
  AND u.kind = 'staff'
  AND i.kind = 'staff';

ALTER TABLE core_agent_connections
    ADD CONSTRAINT core_agent_connections_portable_provider_check
        CHECK (identity_id IS NULL OR provider_token_hash IS NULL);

CREATE INDEX core_agent_connections_identity_idx
    ON core_agent_connections (identity_id, enabled_session_id)
    WHERE identity_id IS NOT NULL;
