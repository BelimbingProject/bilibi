ALTER TABLE users ADD COLUMN work_email text;

UPDATE users u
SET work_email = COALESCE(s.document->'emails'->0->>'value', s.document->>'userName')
FROM user_scim_users s, user_identities i
WHERE s.tenant_id = u.tenant_id AND s.user_id = u.id
  AND i.id = u.identity_id AND i.email LIKE '%.invalid'
  AND u.anonymised_at IS NULL;

ALTER TABLE users ADD COLUMN recovery_email text, ADD COLUMN recovery_verified_at timestamptz;
CREATE INDEX users_recovery_email ON users (recovery_email) WHERE recovery_email IS NOT NULL;

UPDATE base_personal_data_kinds SET fields = fields || ARRAY['work_email', 'recovery_email'] WHERE kind = 'user';
