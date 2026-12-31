-- Merged contacts are one person: a request reaches every contact record its
-- person has, the surviving one and those merged into it. The set is saved on
-- the request when it is sent for approval or approved, the survivor first, so
-- a later merge never widens what was approved. A request sent or approved
-- before this showed only the contact it names, so it keeps to that one.
ALTER TABLE base_privacy_requests ADD COLUMN people bigint[] CHECK (cardinality(people) > 0);
UPDATE base_privacy_requests SET people = ARRAY[person_id]
 WHERE approval_awaiting OR status NOT IN ('received', 'verified');
-- A request authorises audit erasure of exactly its saved records. When the
-- request must be running, or owe cleanup, is unchanged. Replaced in place, so
-- base_audit_erasure_causes keeps naming it.
CREATE OR REPLACE FUNCTION base_privacy_erasure_cause(p_tenant bigint, p_request bigint, p_person bigint) RETURNS boolean
LANGUAGE sql STABLE AS $$
  SELECT EXISTS (SELECT 1 FROM base_privacy_requests r
                  WHERE r.tenant_id = p_tenant AND r.id = p_request AND r.kind = 'erasure'
                    AND p_person = ANY(r.people)
                    AND (r.status = 'running'
                         OR (r.status = 'completed' AND EXISTS (
                               SELECT 1 FROM base_privacy_resumptions o
                                WHERE o.tenant_id = p_tenant AND o.request_id = r.id AND o.done_at IS NULL))))
$$;
