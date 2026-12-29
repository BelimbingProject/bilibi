-- Companies archived before this release: the roles their sign-in providers
-- gave stay only with people who hold a desk there. Archiving applies the same
-- rule from now on, and an archived company is never reopened.
DELETE FROM authz_identity_roles r
USING authz_identity_policies p, companies c
WHERE p.tenant_id=r.tenant_id AND p.source=r.source
  AND c.tenant_id=p.tenant_id AND c.id=p.company_id AND c.status='archived'
  AND NOT EXISTS(SELECT 1 FROM user_desks d
    WHERE d.tenant_id=r.tenant_id AND d.company_id=p.company_id AND d.user_id=r.user_id);
