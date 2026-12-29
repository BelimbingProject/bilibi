-- What a tenant sees about each provider callback address: when the provider
-- last checked it, when the last verified delivery was accepted, and why the
-- latest refused attempt was refused. One row per tenant and registered
-- receiver; never a body, header, sender or signature.
CREATE TABLE base_integration_callback_status (
 tenant_id bigint NOT NULL,
 identifier varchar(64) NOT NULL CHECK (btrim(identifier) <> ''),
 checked_at timestamptz,
 received_at timestamptz,
 refused_at timestamptz,
 refusal varchar(32),
 PRIMARY KEY (tenant_id, identifier),
 CHECK ((refused_at IS NULL) = (refusal IS NULL))
);
