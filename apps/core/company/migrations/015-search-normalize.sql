-- Matching ignores accents and the punctuation people type inside names
-- (issue #1226): `muller` finds Jürgen Müller, `bb plastics` finds
-- B.B. Plastics. The vector is derived from the row's own columns, so
-- dropping and rebuilding it keeps every company; the new expression is the
-- only change.
DROP INDEX IF EXISTS companies_search;
ALTER TABLE companies DROP COLUMN IF EXISTS search_vector;
ALTER TABLE companies ADD COLUMN search_vector tsvector
    GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', bilibi_searchable(name)), 'A')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(code, ''))), 'A')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(legal_name, ''))), 'B')
    ) STORED;
CREATE INDEX companies_search ON companies USING gin (search_vector);

-- The prefix fields (email, phone) match without accents too; these indexes
-- keep that lookup from reading every company.
DROP INDEX IF EXISTS companies_email_prefix;
DROP INDEX IF EXISTS companies_phone_prefix;
CREATE INDEX companies_email_prefix ON companies (tenant_id, lower(bilibi_unaccent(email)) text_pattern_ops) WHERE email IS NOT NULL;
CREATE INDEX companies_phone_prefix ON companies (tenant_id, lower(bilibi_unaccent(phone)) text_pattern_ops) WHERE phone IS NOT NULL;

DROP INDEX IF EXISTS companies_custom_search;
ALTER TABLE companies DROP COLUMN IF EXISTS custom_search_vector;
ALTER TABLE companies ADD COLUMN custom_search_vector tsvector
    GENERATED ALWAYS AS (jsonb_to_tsvector('simple', bilibi_searchable_json(custom_fields), '["string"]')) STORED;
CREATE INDEX companies_custom_search ON companies USING gin (custom_search_vector);

-- Base Search's close and partial title matches compare the same folded name.
DROP INDEX IF EXISTS companies_name_searchable_trgm;
CREATE INDEX companies_name_searchable_trgm ON companies USING gin (lower(bilibi_searchable(name)) gin_trgm_ops) WHERE deleted_at IS NULL;
