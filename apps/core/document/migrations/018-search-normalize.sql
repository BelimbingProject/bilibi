-- Matching ignores accents and the punctuation people type inside names
-- (issue #1226). The vector is derived from the row's own columns, so
-- dropping and rebuilding it keeps every document; the new expression is the
-- only change.
DROP INDEX IF EXISTS core_documents_search_idx;
ALTER TABLE core_documents DROP COLUMN IF EXISTS search_vector;
ALTER TABLE core_documents ADD COLUMN search_vector tsvector GENERATED ALWAYS AS (
    setweight(to_tsvector('simple', bilibi_searchable(name)), 'A') ||
    setweight(to_tsvector('simple', bilibi_searchable(coalesce(sync_id, ''))), 'B')
) STORED;
CREATE INDEX core_documents_search_idx ON core_documents USING gin (search_vector);

DROP INDEX IF EXISTS core_documents_custom_search;
ALTER TABLE core_documents DROP COLUMN IF EXISTS custom_search_vector;
ALTER TABLE core_documents ADD COLUMN custom_search_vector tsvector
    GENERATED ALWAYS AS (jsonb_to_tsvector('simple', bilibi_searchable_json(custom_fields), '["string"]')) STORED;
CREATE INDEX core_documents_custom_search ON core_documents USING gin (custom_search_vector);

-- Base Search's close and partial title matches compare the same folded name.
DROP INDEX IF EXISTS core_documents_name_searchable_trgm;
CREATE INDEX core_documents_name_searchable_trgm ON core_documents USING gin (lower(bilibi_searchable(name)) gin_trgm_ops) WHERE deleting_at IS NULL;

-- Activities about a document are found by its name (activity migration 012
-- adds the column; Document's tables do not exist yet when that one runs).
UPDATE core_activities a SET related_label = d.name
FROM core_documents d
WHERE a.related_kind = 'core.document.document' AND d.tenant_id = a.tenant_id
    AND d.id::text = a.related_id AND d.deleting_at IS NULL;
