-- Import runs are the tenant's (ADR 19): everyone holding the import
-- capability sees every run, so a saved mapping is shared in the tenant
-- instead of one company. Every saved mapping is kept. When companies saved
-- the same name for one record type, the newest keeps the name and each older
-- one gets its company and id appended, plus a counter when even that name is
-- taken, so names stay unique and within 120 characters (the base is cut,
-- never the suffix).
DO $$
DECLARE
    m record;
    suffix text;
    candidate text;
    n integer;
BEGIN
    FOR m IN
        SELECT old.id, old.tenant_id, old.record_type, old.company_id, old.name
          FROM base_bulk_data_mappings old
         WHERE EXISTS (
                SELECT 1 FROM base_bulk_data_mappings newer
                 WHERE newer.tenant_id = old.tenant_id
                   AND newer.record_type = old.record_type
                   AND lower(newer.name) = lower(old.name)
                   AND newer.id > old.id)
         ORDER BY old.id
    LOOP
        n := 1;
        LOOP
            suffix := ' (company ' || m.company_id || ', ' || m.id
                || CASE WHEN n > 1 THEN ', ' || n ELSE '' END || ')';
            candidate := left(m.name, 120 - char_length(suffix)) || suffix;
            EXIT WHEN NOT EXISTS (
                SELECT 1 FROM base_bulk_data_mappings other
                 WHERE other.tenant_id = m.tenant_id
                   AND other.record_type = m.record_type
                   AND other.id <> m.id
                   AND lower(other.name) = lower(candidate));
            n := n + 1;
        END LOOP;
        UPDATE base_bulk_data_mappings
           SET name = candidate, version = version + 1, updated_at = clock_timestamp()
         WHERE id = m.id;
    END LOOP;
END
$$;
ALTER TABLE base_bulk_data_mappings DROP COLUMN company_id;
CREATE UNIQUE INDEX base_bulk_data_mappings_name_idx
    ON base_bulk_data_mappings (tenant_id, record_type, lower(name));
