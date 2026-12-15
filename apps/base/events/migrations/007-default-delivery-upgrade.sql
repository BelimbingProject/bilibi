-- Default-enabled cross-domain event delivery upgrade:
-- 1. Add `held_at` so pre-upgrade pending deliveries on previously ungranted
--    tenants stay held until an operator explicitly replays them, while new
--    events on the same subject flow normally.
-- 2. Preserve prior withdrawals of `domain-events` delivery as explicit denies
--    before the standing grant takes effect (withdraw previously deleted the
--    `authz_system_grants` row, leaving `allowed = null` in the audit ledger).
-- 3. Mark pre-upgrade pending deliveries as held for every tenant that did not
--    hold an explicit allow grant (`is_allowed = true`) at upgrade time.
ALTER TABLE base_events_deliveries ADD COLUMN held_at timestamptz;

CREATE INDEX base_events_failing ON base_events_deliveries (subscriber, event_id)
 WHERE delivered_at IS NULL AND held_at IS NULL AND last_error IS NOT NULL;

INSERT INTO authz_system_grants (tenant_id, principal, capability, is_allowed)
SELECT latest.tenant_id, 'domain-events', 'events.delivery.deliver', false
FROM (
 SELECT DISTINCT ON (m.tenant_id) m.tenant_id, m.new_values->'allowed' AS allowed
 FROM base_audit_mutations m
 WHERE m.tenant_id IS NOT NULL
   AND m.auditable_type = 'authz.system_principal'
   AND m.new_values->>'principal' = 'domain-events'
   AND m.new_values->>'capability' = 'events.delivery.deliver'
 ORDER BY m.tenant_id, m.occurred_at DESC, m.id DESC
) AS latest
JOIN tenants t ON t.id = latest.tenant_id
WHERE latest.allowed = 'null'::jsonb
ON CONFLICT (tenant_id, principal, capability) DO NOTHING;

UPDATE base_events_deliveries d
SET held_at = clock_timestamp()
FROM base_events e
WHERE e.id = d.event_id
  AND d.delivered_at IS NULL
  AND d.held_at IS NULL
  AND NOT EXISTS (
    SELECT 1
    FROM authz_system_grants g
    WHERE g.tenant_id = e.tenant_id
      AND g.principal = 'domain-events'
      AND g.capability = 'events.delivery.deliver'
      AND g.is_allowed = true
  );
