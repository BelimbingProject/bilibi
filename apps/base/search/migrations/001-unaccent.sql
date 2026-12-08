-- Matching ignores accents and the punctuation people type inside names
-- (issue #1226): Jürgen Müller is found by `muller`, B.B. Plastics by
-- `bb plastics`. The stored vectors and the query both pass through the same
-- functions, so an accented name is found typed with or without its accents.
-- `unaccent` is STABLE (it reads a dictionary), so the wrappers mark it
-- IMMUTABLE for generated columns; the dictionary ships with the extension and
-- does not change.
CREATE EXTENSION IF NOT EXISTS unaccent;

CREATE OR REPLACE FUNCTION bilibi_unaccent(value text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT AS $$
    SELECT public.unaccent('public.unaccent'::regdictionary, value)
$$;

-- What a searchable column is indexed as: accented letters folded to their
-- plain form, and the dots and ampersands people type inside names dropped, so
-- B.B. Plastics indexes as BB Plastics.
CREATE OR REPLACE FUNCTION bilibi_searchable(value text) RETURNS text
    LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT replace(replace(bilibi_unaccent(value), '.', ''), '&', '')
$$;
