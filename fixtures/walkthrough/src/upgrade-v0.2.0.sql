-- Loaded only into the rehearsal's newly created, released Platform database.
-- The released tenant creation flow could create a tenant already suspended.
INSERT INTO tenants(name, status, parent_id, created_at, updated_at)
SELECT 'Dormant branch', 'suspended', tenant_id, now(), now() FROM platform_operator;

INSERT INTO companies(tenant_id, name, code, status, email, tax_id, revenue, metadata)
SELECT t.id, 'Branch ' || n, 'branch_' || n,
       CASE WHEN n % 13 = 0 THEN 'archived' ELSE 'active' END,
       'office' || n || '@example.test', 'T-' || t.id || '-' || n,
       1000000 * t.id + n, jsonb_build_object('district', n % 11)
FROM tenants t CROSS JOIN generate_series(1, 96) n;

INSERT INTO persons(tenant_id, name, kind, email, retired_at)
SELECT t.id, 'Inés Tan ' || ((n + 1) / 2), 'human',
       CASE WHEN n % 7 <> 0 THEN 'contact' || n || '@example.test' END,
       CASE WHEN n % 31 = 0 THEN now() END
FROM tenants t CROSS JOIN generate_series(1, 4096) n;

INSERT INTO person_affiliations(tenant_id, person_id, organisation_id, title, effective_from, effective_to)
SELECT p.tenant_id, p.id, c.id, 'Coordinator', DATE '2024-01-01',
       CASE WHEN p.retired_at IS NOT NULL THEN DATE '2025-12-31' END
FROM persons p JOIN companies c
  ON c.tenant_id = p.tenant_id AND c.code = 'branch_' || (1 + p.id % 96);

INSERT INTO company_relationship_roles(tenant_id, code, name, inverse_name)
SELECT id, 'rehearsal_partner', 'Delivery partner', 'Customer' FROM tenants;

INSERT INTO company_relationships(tenant_id, source_organisation_id, target_person_id, role_id, effective_from)
SELECT a.tenant_id, a.organisation_id, a.person_id, r.id, a.effective_from
FROM person_affiliations a JOIN company_relationship_roles r
  ON r.tenant_id = a.tenant_id AND r.code = 'rehearsal_partner';

INSERT INTO currency_tenant_enabled(tenant_id, code)
SELECT t.id, c.code FROM tenants t CROSS JOIN (VALUES ('MYR'), ('USD')) c(code)
ON CONFLICT (tenant_id, code) DO NOTHING;

INSERT INTO currency_rates(tenant_id, from_code, to_code, effective_on, rate, source_note)
SELECT t.id, 'USD', 'MYR', DATE '2024-01-01' + n,
       4 + (1000 * t.id + n)::numeric / 100000, 'Daily closing rate'
FROM tenants t CROSS JOIN generate_series(0, 729) n;
