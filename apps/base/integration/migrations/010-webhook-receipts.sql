-- Give each reference webhook replay receipt a non-sensitive audit identity
-- and record the tenant that accepted it. A nonce stays single-use across all
-- tenants, because one secret signs for every hostname. Earlier rows keep
-- their values and have no tenant; new rows keep only what spots a repeat.
ALTER TABLE base_integration_reference_webhook
 ADD COLUMN tenant_id bigint,
 ADD COLUMN audit_id bigint GENERATED ALWAYS AS IDENTITY,
 ALTER COLUMN signed_at DROP NOT NULL,
 ALTER COLUMN body_bytes DROP NOT NULL,
 ALTER COLUMN body_sha256 DROP NOT NULL,
 ADD UNIQUE (audit_id);
