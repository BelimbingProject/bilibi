-- The Malware scan page and `base.media.quarantine.list` match part of a file
-- name (`original_filename ILIKE '%term%'`), over clean files too since 008.
-- A trigram index serves that match, so a search reads the files that match
-- instead of every file of the tenant. pg_trgm is decided in ADR 29.
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE INDEX base_media_assets_filename_trgm ON base_media_assets USING gin (original_filename gin_trgm_ops) WHERE disk <> 'external';
