-- Matching ignores accents and the punctuation people type inside names
-- (issue #1226): `muller` finds Jürgen Müller. The vector is derived from
-- the row's own columns, so dropping and rebuilding it keeps every contact;
-- the new expression is the only change.
DROP INDEX IF EXISTS persons_search;
ALTER TABLE persons DROP COLUMN IF EXISTS search_vector;
ALTER TABLE persons ADD COLUMN search_vector tsvector
    GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', bilibi_searchable(name || ' ' || code)), 'A')
    ) STORED;
CREATE INDEX persons_search ON persons USING gin (search_vector);

-- The prefix fields (code, email, phone) match without accents too; these
-- indexes keep that lookup from reading every contact.
DROP INDEX IF EXISTS persons_code_prefix;
DROP INDEX IF EXISTS persons_email_prefix;
DROP INDEX IF EXISTS persons_phone_prefix;
CREATE INDEX persons_code_prefix ON persons (tenant_id, lower(bilibi_unaccent(code)) text_pattern_ops);
CREATE INDEX persons_email_prefix ON persons (tenant_id, lower(bilibi_unaccent(email)) text_pattern_ops) WHERE email IS NOT NULL;
CREATE INDEX persons_phone_prefix ON persons (tenant_id, lower(bilibi_unaccent(phone)) text_pattern_ops) WHERE phone IS NOT NULL;

DROP INDEX IF EXISTS persons_custom_search;
ALTER TABLE persons DROP COLUMN IF EXISTS custom_search_vector;
ALTER TABLE persons ADD COLUMN custom_search_vector tsvector
    GENERATED ALWAYS AS (jsonb_to_tsvector('simple', bilibi_searchable_json(custom_fields), '["string"]')) STORED;
CREATE INDEX persons_custom_search ON persons USING gin (custom_search_vector);

-- Base Search's close and partial title matches compare the same folded name.
DROP INDEX IF EXISTS persons_name_searchable_trgm;
CREATE INDEX persons_name_searchable_trgm ON persons USING gin (lower(bilibi_searchable(name)) gin_trgm_ops);
