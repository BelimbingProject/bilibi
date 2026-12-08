-- Import runs are the tenant's (ADR 19): everyone holding the import
-- capability sees every run, so a saved mapping is shared in the tenant
-- instead of one company. Every saved mapping is kept. When two companies
-- saved the same name for one record type, the newest keeps the name and
-- each older one gets its company and id appended, so names stay unique.
UPDATE base_bulk_data_mappings m
   SET name = left(m.name, 90) || ' (company ' || m.company_id || ', ' || m.id || ')',
       version = m.version + 1,
       updated_at = clock_timestamp()
 WHERE EXISTS (
        SELECT 1 FROM base_bulk_data_mappings newer
         WHERE newer.tenant_id = m.tenant_id
           AND newer.record_type = m.record_type
           AND lower(newer.name) = lower(m.name)
           AND newer.id > m.id);
ALTER TABLE base_bulk_data_mappings DROP COLUMN company_id;
CREATE UNIQUE INDEX base_bulk_data_mappings_name_idx
    ON base_bulk_data_mappings (tenant_id, record_type, lower(name));
