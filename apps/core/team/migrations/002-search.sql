-- Global search over teams by name (issue #1568).
-- Matching ignores accents and the punctuation people type inside names.
CREATE EXTENSION IF NOT EXISTS pg_trgm;
ALTER TABLE core_teams ADD COLUMN search_vector tsvector
    GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', bilibi_searchable(name)), 'A')
    ) STORED;
CREATE INDEX core_teams_search ON core_teams USING gin (search_vector);
CREATE INDEX core_teams_name_searchable_trgm ON core_teams USING gin (lower(bilibi_searchable(name)) gin_trgm_ops);
