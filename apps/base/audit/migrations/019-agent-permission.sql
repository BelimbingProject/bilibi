-- Name the AI Connect permission used by each direct save. Bilibi has no
-- production data yet, so replace the obsolete facet instead of converting it.
-- Migration 018's evidence function names the old column explicitly. Recreate
-- the same function body first; PL/pgSQL resolves trigger row fields at use.
DO $$
DECLARE
  definition text;
BEGIN
  SELECT pg_get_functiondef('base_audit_evidence_v1()'::regprocedure) INTO definition;
  EXECUTE replace(definition, 'saved_without_review', 'agent_permission');
END;
$$;

ALTER TABLE base_audit_mutations
    DROP COLUMN saved_without_review,
    ADD COLUMN agent_permission text
        CHECK (agent_permission IN ('skip_review', 'full'));

ALTER TABLE base_audit_actions
    DROP COLUMN saved_without_review,
    ADD COLUMN agent_permission text
        CHECK (agent_permission IN ('skip_review', 'full'));
