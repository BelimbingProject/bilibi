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
