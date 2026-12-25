-- An AI connection keeps the external account link (user_external_identities)
-- the person was signed in with when they approved it, so a company that
-- requires its own sign-in holds the connection to it as it holds a browser
-- session. NULL: not approved through a company sign-in. No foreign key: when
-- the link is removed, the stored id matches nothing and stops counting.
ALTER TABLE core_agent_authorization_codes ADD COLUMN sign_in_link_id bigint;
ALTER TABLE core_agent_connections ADD COLUMN sign_in_link_id bigint;

-- Live connections approved before this rule. Company sign-in approvals are the
-- tenant-bound rows without a portable identity; company-provider rows already
-- keep provider_link. The browser session that approved a connection names the
-- link while that session still exists.
UPDATE core_agent_connections c
SET sign_in_link_id = (
    SELECT i.id
    FROM user_external_sessions e
    JOIN user_external_identities i
      ON i.tenant_id = e.tenant_id AND i.provider_id = e.provider_id
     AND i.user_id = e.user_id AND i.subject = e.subject
    WHERE e.tenant_id = c.tenant_id AND e.user_id = c.user_id
      AND encode(e.session_hash, 'hex') = c.enabled_session_id
    ORDER BY e.id DESC
    LIMIT 1)
WHERE c.revoked_at IS NULL AND c.identity_id IS NULL AND c.provider_link IS NULL;

-- Once that session is gone, the approval is taken to have used the account's
-- only link in the tenant, when that link already existed then. Otherwise the
-- person connects the app again once.
UPDATE core_agent_connections c
SET sign_in_link_id = (
    SELECT min(i.id)
    FROM user_external_identities i
    WHERE i.tenant_id = c.tenant_id AND i.user_id = c.user_id
    HAVING count(*) = 1 AND min(i.created_at) <= c.created_at)
WHERE c.revoked_at IS NULL AND c.identity_id IS NULL AND c.provider_link IS NULL
  AND c.sign_in_link_id IS NULL
  AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = c.enabled_session_id);
