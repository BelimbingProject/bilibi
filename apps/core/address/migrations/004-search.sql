-- Global search over addresses by label, street lines, locality, postcode
-- and country (issue #1568). Phone is restrictable, so it is never in the
-- stored vector and is matched only via Search's prefix and digits rules
-- for readers who see it unmasked.
CREATE EXTENSION IF NOT EXISTS pg_trgm;
ALTER TABLE addresses ADD COLUMN display_name text
    GENERATED ALWAYS AS (
        COALESCE(label, line1, locality, postcode, 'Unlabeled')
    ) STORED;
ALTER TABLE addresses ADD COLUMN search_vector tsvector
    GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', bilibi_searchable(coalesce(label, ''))), 'A')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(line1, ''))), 'A')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(line2, ''))), 'B')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(locality, ''))), 'B')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(postcode, ''))), 'B')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(country_iso, ''))), 'B')
    ) STORED;
CREATE INDEX addresses_search ON addresses USING gin (search_vector);
CREATE INDEX addresses_phone_prefix
    ON addresses (tenant_id, lower(bilibi_unaccent(phone)) text_pattern_ops)
    WHERE deleted_at IS NULL AND phone IS NOT NULL;
CREATE INDEX addresses_display_name_searchable_trgm
    ON addresses USING gin (lower(bilibi_searchable(display_name)) gin_trgm_ops)
    WHERE deleted_at IS NULL;
