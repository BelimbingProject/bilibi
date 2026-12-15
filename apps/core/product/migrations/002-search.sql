-- Global search over products by name, code and category (issue #1568).
-- Matching ignores accents and the punctuation people type inside names.
CREATE EXTENSION IF NOT EXISTS pg_trgm;
ALTER TABLE core_products ADD COLUMN search_vector tsvector
    GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', bilibi_searchable(name)), 'A')
        || setweight(to_tsvector('simple', bilibi_searchable(code)), 'A')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(category, ''))), 'B')
    ) STORED;
CREATE INDEX core_products_search ON core_products USING gin (search_vector);
CREATE INDEX core_products_code_prefix ON core_products (tenant_id, lower(bilibi_unaccent(code)) text_pattern_ops);
CREATE INDEX core_products_name_searchable_trgm ON core_products USING gin (lower(bilibi_searchable(name)) gin_trgm_ops);
