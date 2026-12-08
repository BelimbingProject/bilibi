-- Global search (Base Search) finds activities by what they are called and
-- what was written in them (issue #1226): a call whose subject says
-- "quotation follow-up" is found by `quotation`, through the search box,
-- `/search` and `base.search.records` alike. The vector is derived from the
-- row's own columns, including the related record's name, so it changes in the same transaction as the row.
-- Existing activities get that name here; a kind not named below stays NULL.
-- Visibility stays the Grid source's: a reader only ever searches the
-- activities they take part in.
ALTER TABLE core_activities ADD COLUMN related_label text;

WITH related AS (
    SELECT a.id, a.tenant_id, a.related_kind, COALESCE(m.to_id, a.related_id) AS related_id
    FROM core_activities a
    LEFT JOIN base_records_redirects m
        ON m.tenant_id = a.tenant_id AND m.kind = a.related_kind AND m.from_id = a.related_id
    WHERE a.related_kind IN ('company', 'person', 'core.activity.activity')
), named AS (
    SELECT r.id, c.name AS label FROM related r
    JOIN companies c ON c.tenant_id = r.tenant_id AND c.id::text = r.related_id AND c.deleted_at IS NULL
    WHERE r.related_kind = 'company'
    UNION ALL
    SELECT r.id, p.name FROM related r
    JOIN persons p ON p.tenant_id = r.tenant_id AND p.id::text = r.related_id
    WHERE r.related_kind = 'person'
    UNION ALL
    SELECT r.id, o.subject FROM related r
    JOIN core_activities o ON o.tenant_id = r.tenant_id AND o.id::text = r.related_id AND o.deleted_at IS NULL
    WHERE r.related_kind = 'core.activity.activity'
)
UPDATE core_activities a SET related_label = named.label FROM named WHERE a.id = named.id;

ALTER TABLE core_activities ADD COLUMN search_vector tsvector
    GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', bilibi_searchable(subject)), 'A')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(description, ''))), 'B')
        || setweight(to_tsvector('simple', bilibi_searchable(coalesce(related_label, ''))), 'B')
    ) STORED;
CREATE INDEX core_activities_search ON core_activities USING gin (search_vector);
