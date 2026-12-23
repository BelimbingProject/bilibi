-- Which named system principal filed an activity (`core/activity`), so that
-- principal alone can close it again (`close_system_task`). Empty for one a
-- person made: `created_by` names an account either way.
ALTER TABLE core_activities
    ADD COLUMN filed_by_principal text
        CHECK (filed_by_principal IS NULL OR length(filed_by_principal) BETWEEN 1 AND 120);

-- Work still open keeps its filer, read from the audited creation. Where that
-- evidence is gone the column stays empty, and only a person closes it.
UPDATE core_activities a
SET filed_by_principal = m.system_principal
FROM base_audit_mutations m
WHERE a.closed_at IS NULL AND a.deleted_at IS NULL
  AND m.tenant_id = a.tenant_id
  AND m.auditable_type = 'core.activity.activity'
  AND m.auditable_id = a.id::text
  AND m.event = 'created'
  AND m.system_principal IS NOT NULL
  AND length(m.system_principal) BETWEEN 1 AND 120;
