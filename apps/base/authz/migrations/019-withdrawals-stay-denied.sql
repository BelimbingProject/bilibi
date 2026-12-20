-- A system principal now holds its declared permissions unless a saved deny
-- (ADR 47). Before this, withdrawing a grant deleted its row, so an
-- administrator's withdrawal would turn back on. Where the latest audited
-- change of a (tenant, principal, capability) removed an allow and no row has
-- replaced it, save that withdrawal as a deny. The principals named below held
-- their permissions without a stored grant already, so removing an allow from
-- one of them returned it to "on" and is not a withdrawal.
INSERT INTO authz_system_grants (tenant_id, principal, capability, is_allowed)
SELECT latest.tenant_id, latest.principal, latest.capability, false
FROM (
 SELECT DISTINCT ON (m.tenant_id, m.new_values->>'principal', m.new_values->>'capability')
        m.tenant_id,
        m.new_values->>'principal' AS principal,
        m.new_values->>'capability' AS capability,
        m.old_values->'allowed' AS old_allowed,
        m.new_values->'allowed' AS new_allowed
 FROM base_audit_mutations m
 WHERE m.tenant_id IS NOT NULL
   AND m.auditable_type = 'authz.system_principal'
 ORDER BY m.tenant_id, m.new_values->>'principal', m.new_values->>'capability', m.occurred_at DESC, m.id DESC
) AS latest
JOIN tenants t ON t.id = latest.tenant_id
WHERE latest.old_allowed = 'true'::jsonb
  AND latest.new_allowed = 'null'::jsonb
  AND latest.principal IS NOT NULL
  AND latest.capability IS NOT NULL
  AND latest.principal NOT IN (
    'activity-mail-monitor', 'agent-chat-push', 'ai-gateway', 'artifacts-sweeper', 'document-deleter',
    'document-file-cleaner', 'document-monitor', 'document-scanner', 'domain-events', 'events-monitor',
    'integration-reference', 'media-purger', 'media-scanner', 'privacy-monitor', 'reports-monitor',
    'work-calendar-publisher', 'workflow-delivery'
  )
  -- Watchers held only its own settling key that way.
  AND NOT (latest.principal = 'watchers' AND latest.capability = 'watchers.run.settle')
ON CONFLICT (tenant_id, principal, capability) DO NOTHING;
