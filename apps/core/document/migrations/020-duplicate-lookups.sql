-- The document page's possible duplicates. Each rule (same name, same link)
-- finds its documents through an index, as the same file already does through
-- core_document_revisions_sha_idx, instead of reading every document the
-- reader holds a grant on.
CREATE INDEX core_documents_same_name_idx ON core_documents(tenant_id, lower(btrim(name)));
CREATE INDEX core_documents_same_link_idx ON core_documents(tenant_id, external_url) WHERE external_url IS NOT NULL;
