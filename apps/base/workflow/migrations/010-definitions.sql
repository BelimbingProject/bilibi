-- Tenant process definitions (ADR 44): one draft and any number of immutable
-- published versions per definition. A document is saved as canonical JSON
-- text, and a version's fingerprint is the SHA-256 of that text.
CREATE TABLE base_workflow_definitions (
 id bigserial PRIMARY KEY, tenant_id bigint NOT NULL REFERENCES tenants(id),
 key text NOT NULL, kind text NOT NULL DEFAULT 'process' CHECK(kind='process'),
 subject_type text NOT NULL, owner text NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(), updated_at timestamptz NOT NULL DEFAULT now(),
 UNIQUE(tenant_id,key), UNIQUE(id,tenant_id)
);
-- The row stays once made so its fence never goes back; a NULL document means
-- there is no draft.
CREATE TABLE base_workflow_definition_drafts (
 definition_id bigint PRIMARY KEY, tenant_id bigint NOT NULL,
 document text, schema_version integer NOT NULL DEFAULT 1,
 version bigint NOT NULL CHECK(version>=1),
 updated_at timestamptz NOT NULL DEFAULT now(), updated_by bigint,
 FOREIGN KEY(definition_id,tenant_id) REFERENCES base_workflow_definitions(id,tenant_id)
);
CREATE TABLE base_workflow_definition_versions (
 id bigserial PRIMARY KEY, definition_id bigint NOT NULL, tenant_id bigint NOT NULL,
 version integer NOT NULL CHECK(version>=1),
 fingerprint text NOT NULL CHECK(length(fingerprint)=64),
 document text NOT NULL, schema_version integer NOT NULL DEFAULT 1,
 published_at timestamptz NOT NULL DEFAULT now(), published_by bigint,
 UNIQUE(definition_id,version), UNIQUE(id,tenant_id),
 FOREIGN KEY(definition_id,tenant_id) REFERENCES base_workflow_definitions(id,tenant_id)
);
CREATE TRIGGER base_workflow_definition_versions_immutable BEFORE UPDATE OR DELETE ON base_workflow_definition_versions
FOR EACH ROW EXECUTE FUNCTION base_workflow_process_immutable();

-- Additive for runs: every existing run stays 'code' with its saved key,
-- version and fingerprint. A tenant run names its own version row, so only a
-- code run is still held to the code version table.
ALTER TABLE base_workflow_process_runs
 ADD COLUMN definition_source text NOT NULL DEFAULT 'code' CHECK(definition_source IN ('code','tenant')),
 ADD COLUMN definition_version_id bigint,
 ADD COLUMN code_definition_version integer
  GENERATED ALWAYS AS (CASE WHEN definition_source='code' THEN definition_version END) STORED,
 ADD CONSTRAINT base_workflow_process_runs_source CHECK((definition_source='tenant')=(definition_version_id IS NOT NULL)),
 ADD CONSTRAINT base_workflow_process_runs_tenant_version
  FOREIGN KEY(definition_version_id,tenant_id) REFERENCES base_workflow_definition_versions(id,tenant_id),
 ADD CONSTRAINT base_workflow_process_runs_code_version
  FOREIGN KEY(definition_key,code_definition_version) REFERENCES base_workflow_process_versions(definition_key,definition_version);
DO $$
DECLARE previous text;
BEGIN
 SELECT conname INTO STRICT previous FROM pg_constraint
  WHERE conrelid='base_workflow_process_runs'::regclass AND contype='f'
   AND confrelid='base_workflow_process_versions'::regclass
   AND conname<>'base_workflow_process_runs_code_version';
 EXECUTE format('ALTER TABLE base_workflow_process_runs DROP CONSTRAINT %I', previous);
END $$;
