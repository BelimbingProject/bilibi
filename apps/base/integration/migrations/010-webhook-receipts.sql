-- Bind reference webhook replay receipts to the public site's tenant and give
-- each receipt a non-sensitive audit identity. Existing specimen rows remain
-- as tenant 0 evidence; new rows keep only the nonce needed to spot a repeat.
ALTER TABLE base_integration_reference_webhook
 ADD COLUMN tenant_id bigint,
 ADD COLUMN audit_id bigint GENERATED ALWAYS AS IDENTITY,
 ALTER COLUMN signed_at DROP NOT NULL,
 ALTER COLUMN body_bytes DROP NOT NULL,
 ALTER COLUMN body_sha256 DROP NOT NULL;

UPDATE base_integration_reference_webhook
SET tenant_id=0, signed_at=NULL, body_bytes=NULL, body_sha256=NULL
WHERE tenant_id IS NULL;

ALTER TABLE base_integration_reference_webhook
 ALTER COLUMN tenant_id SET NOT NULL,
 DROP CONSTRAINT base_integration_reference_webhook_pkey,
 ADD PRIMARY KEY (tenant_id, nonce),
 ADD UNIQUE (audit_id);
