-- The Companies list search matches any part of a name, code, legal name,
-- email or jurisdiction. One trigram index over the five serves whichever of
-- them the reader may see, so a search reads the companies that match instead
-- of every one of the tenant. It answers for the name alone too, so it
-- replaces the index that held only the name.
CREATE INDEX companies_list_search_trgm ON companies USING gin (
    lower(name) gin_trgm_ops,
    lower(code) gin_trgm_ops,
    lower(legal_name) gin_trgm_ops,
    lower(email) gin_trgm_ops,
    lower(jurisdiction) gin_trgm_ops
) WHERE deleted_at IS NULL;
DROP INDEX companies_name_trgm;
