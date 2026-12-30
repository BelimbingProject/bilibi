-- v0.2.0 could create a tenant suspended, before it stored suspension details.
-- 011 is already installed on other sites. Bracket its unchanged constraint
-- with two steps in the migration transaction; no reader can see an active tenant.
LOCK TABLE tenants IN ACCESS EXCLUSIVE MODE;
CREATE TEMP TABLE legacy_suspended_tenants ON COMMIT DROP AS
SELECT id FROM tenants
WHERE status = 'suspended'
  AND NOT EXISTS (SELECT 1 FROM bilibi_migrations WHERE version = 'base-tenancy-011-status');

UPDATE tenants t SET status = 'active'
FROM pg_temp.legacy_suspended_tenants s WHERE t.id = s.id;
