-- A role assignment's dates are days where its company works (its tenant's for a
-- tenant-wide one), not UTC days: an assignment from 1 January works from that
-- midnight there, and one until 31 December ends at the next. Only the two date
-- conditions differ from 016. Keep the applied 016 definition frozen.
CREATE OR REPLACE VIEW effective_principal_roles AS
 SELECT p.tenant_id,p.user_id,p.role_id,p.company_id,NULL::text AS via FROM principal_roles p
 JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id
 WHERE (NOT r.requires_engagement OR (p.company_id IS NOT NULL AND length(trim(p.purpose)) > 0))
   AND (valid_from IS NULL OR valid_from <= base_company_today(p.tenant_id,p.company_id))
   AND (valid_until IS NULL OR valid_until >= base_company_today(p.tenant_id,p.company_id))
 UNION SELECT p.tenant_id,p.user_id,p.role_id,NULL::bigint,NULL::text FROM authz_identity_roles p
 JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id WHERE NOT r.requires_engagement
 UNION SELECT m.tenant_id,m.user_id,g.role_id,o.company_id,o.source||':'||o.group_id FROM authz_group_members m
 JOIN authz_groups o ON o.tenant_id=m.tenant_id AND o.source=m.source AND o.group_id=m.group_id
 JOIN authz_group_roles g ON g.tenant_id=m.tenant_id AND g.source=m.source AND g.group_id=m.group_id
 JOIN roles r ON r.tenant_id=g.tenant_id AND r.id=g.role_id WHERE NOT r.requires_engagement AND NOT r.grant_all;
