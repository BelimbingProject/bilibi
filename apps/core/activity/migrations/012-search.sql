-- Global search (Base Search) finds activities by what they are called
-- (issue #1226): a call whose subject says "quotation follow-up" is found by
-- `quotation`, through the search box, `/search` and `base.search.records`
-- alike. The vector is derived from the row's own subject, so it changes in the
-- same transaction as the row. Visibility stays the Grid source's: a reader
-- only ever searches the activities they take part in.
ALTER TABLE core_activities ADD COLUMN search_vector tsvector
    GENERATED ALWAYS AS (to_tsvector('simple', bilibi_searchable(subject))) STORED;
CREATE INDEX core_activities_search ON core_activities USING gin (search_vector);
