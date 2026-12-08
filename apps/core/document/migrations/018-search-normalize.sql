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
