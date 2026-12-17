-- A system principal files a document under a company its grant names. The
-- row records that principal, never account 0: exactly one of the account
-- and the principal is set, on the document, its revisions, the links it
-- adds and a revision it protects. A share the principal gives records the
-- principal as grantor the same way. Access stays an explicit user grant;
-- the principal itself has no access row.
ALTER TABLE core_documents
    ALTER COLUMN created_by DROP NOT NULL,
    ADD COLUMN created_by_principal text CHECK (length(created_by_principal) BETWEEN 1 AND 100),
    ADD CONSTRAINT core_documents_filer CHECK (
        (created_by IS NOT NULL AND created_by_principal IS NULL)
        OR (created_by IS NULL AND created_by_principal IS NOT NULL));
ALTER TABLE core_document_revisions
    ALTER COLUMN created_by DROP NOT NULL,
    ADD COLUMN created_by_principal text CHECK (length(created_by_principal) BETWEEN 1 AND 100),
    ADD CONSTRAINT core_document_revisions_filer CHECK (
        (created_by IS NOT NULL AND created_by_principal IS NULL)
        OR (created_by IS NULL AND created_by_principal IS NOT NULL));
ALTER TABLE core_document_links
    ALTER COLUMN linked_by DROP NOT NULL,
    ADD COLUMN linked_by_principal text CHECK (length(linked_by_principal) BETWEEN 1 AND 100),
    ADD CONSTRAINT core_document_links_filer CHECK (
        (linked_by IS NOT NULL AND linked_by_principal IS NULL)
        OR (linked_by IS NULL AND linked_by_principal IS NOT NULL));
ALTER TABLE core_document_revision_protections
    ALTER COLUMN protected_by DROP NOT NULL,
    ADD COLUMN protected_by_principal text CHECK (length(protected_by_principal) BETWEEN 1 AND 100),
    ADD CONSTRAINT core_document_revision_protections_filer CHECK (
        (protected_by IS NOT NULL AND protected_by_principal IS NULL)
        OR (protected_by IS NULL AND protected_by_principal IS NOT NULL));
ALTER TABLE core_document_access
    ALTER COLUMN granted_by DROP NOT NULL,
    ADD COLUMN granted_by_principal text CHECK (length(granted_by_principal) BETWEEN 1 AND 100),
    ADD CONSTRAINT core_document_access_grantor CHECK (
        (granted_by IS NOT NULL AND granted_by_principal IS NULL)
        OR (granted_by IS NULL AND granted_by_principal IS NOT NULL));
ALTER TABLE core_document_files
    ALTER COLUMN stored_by DROP NOT NULL,
    ADD COLUMN stored_by_principal text CHECK (length(stored_by_principal) BETWEEN 1 AND 100),
    ADD CONSTRAINT core_document_files_storer CHECK (
        (stored_by IS NOT NULL AND stored_by_principal IS NULL)
        OR (stored_by IS NULL AND stored_by_principal IS NOT NULL));
