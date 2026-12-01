-- Optional revision-level target alongside document-level lineage.
ALTER TABLE core_document_revisions
 ADD CONSTRAINT core_document_revisions_tenant_document_id_unique UNIQUE (tenant_id, document_id, id);
ALTER TABLE core_documents ADD COLUMN related_revision_id bigint;
ALTER TABLE core_documents
 ADD CONSTRAINT core_documents_related_revision_requires_document CHECK (related_revision_id IS NULL OR related_document_id IS NOT NULL);
ALTER TABLE core_documents
 ADD CONSTRAINT core_documents_related_revision_fk FOREIGN KEY (tenant_id, related_document_id, related_revision_id) REFERENCES core_document_revisions(tenant_id, document_id, id) DEFERRABLE INITIALLY DEFERRED;
CREATE INDEX core_documents_related_revision_idx ON core_documents(tenant_id, related_revision_id) WHERE related_revision_id IS NOT NULL;
