ALTER TABLE users ADD COLUMN work_email text;

UPDATE users u
SET work_email = COALESCE(s.document->'emails'->0->>'value', s.document->>'userName')
FROM user_scim_users s, user_identities i
WHERE s.tenant_id = u.tenant_id AND s.user_id = u.id
  AND i.id = u.identity_id AND i.email LIKE '%.invalid'
  AND u.anonymised_at IS NULL;

ALTER TABLE users ADD COLUMN recovery_email text, ADD COLUMN recovery_verified_at timestamptz,
  ADD COLUMN recovery_providers bigint[] NOT NULL DEFAULT '{}';
CREATE INDEX users_recovery_email ON users (recovery_email) WHERE recovery_email IS NOT NULL;

-- Company sign-ins with no live membership in another tenant. Only these may
-- use a password, or recover through the provider-verified mailbox.
CREATE VIEW user_company_sign_ins AS
SELECT u.identity_id, u.id AS user_id, u.recovery_email
FROM users u
JOIN user_identities i ON i.id = u.identity_id AND i.kind = 'staff' AND i.email LIKE '%.invalid'
WHERE u.deleted_at IS NULL AND NOT EXISTS (
  SELECT 1 FROM users o
  WHERE o.identity_id = u.identity_id AND o.deleted_at IS NULL AND o.tenant_id <> u.tenant_id);

UPDATE base_personal_data_kinds SET fields = fields || ARRAY['work_email', 'recovery_email'] WHERE kind = 'user';
