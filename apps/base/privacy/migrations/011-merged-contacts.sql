-- Merged contacts are one person: a request authorises audit erasure of every
-- contact record its person has, the surviving one and those merged into it.
-- Two records are one person when they read as the same survivor, in the
-- request's own tenant. When the request must be running, or owe cleanup, is
-- unchanged. Replaced in place, so base_audit_erasure_causes keeps naming it.
CREATE FUNCTION base_privacy_survivor(p_tenant bigint, p_person bigint) RETURNS text
LANGUAGE sql STABLE AS $$
  SELECT coalesce((SELECT to_id FROM base_records_redirects
                    WHERE tenant_id = p_tenant AND kind = 'person' AND from_id = p_person::text), p_person::text)
$$;
CREATE OR REPLACE FUNCTION base_privacy_erasure_cause(p_tenant bigint, p_request bigint, p_person bigint) RETURNS boolean
LANGUAGE sql STABLE AS $$
  SELECT EXISTS (SELECT 1 FROM base_privacy_requests r
                  WHERE r.tenant_id = p_tenant AND r.id = p_request AND r.kind = 'erasure'
                    AND base_privacy_survivor(p_tenant, r.person_id) = base_privacy_survivor(p_tenant, p_person)
                    AND (r.status = 'running'
                         OR (r.status = 'completed' AND EXISTS (
                               SELECT 1 FROM base_privacy_resumptions o
                                WHERE o.tenant_id = p_tenant AND o.request_id = r.id AND o.done_at IS NULL))))
$$;
