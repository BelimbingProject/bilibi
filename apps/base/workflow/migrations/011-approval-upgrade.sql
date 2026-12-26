-- A null publisher identifies an upgrade, which has no employee or impersonator.
ALTER TABLE base_workflow_approval_policies ALTER COLUMN publisher DROP NOT NULL;
ALTER TABLE base_workflow_approval_policies ADD CONSTRAINT approval_upgrade_actor
    CHECK (publisher IS NOT NULL OR (impersonator IS NULL AND version = 1));

-- Called inside the owning module's cutover migration, once per company
-- selected from its legacy records. No runtime grant or SECURITY DEFINER.
CREATE FUNCTION base_workflow_install_approval_policy(
    tenant bigint, company bigint, approval_case text, permission text,
    reason text, require_reason boolean DEFAULT false
) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    setting_key text := 'workflow.approval.policy.' || approval_case;
    policy_text text;
    publication bigint;
BEGIN
    IF tenant IS NULL OR tenant <= 0 OR company IS NULL OR company <= 0
       OR approval_case IS NULL OR length(setting_key) > 255
       OR approval_case !~ '^[a-z][a-z0-9_-]*([.][a-z][a-z0-9_-]*)*$'
       OR permission IS NULL OR length(permission) > 255
       OR permission !~ '^[a-z][a-z0-9_-]*([.][a-z][a-z0-9_-]*)*$'
       OR require_reason IS NULL OR nullif(btrim(reason), '') IS NULL THEN
        RAISE EXCEPTION 'Invalid approval upgrade';
    END IF;
    PERFORM pg_advisory_xact_lock(hashtextextended(
        format('workflow.approval:%s:%s:%s', tenant, company, approval_case), 0));
    -- A later withdrawal is a choice too. Never reinstate it on a retry.
    IF EXISTS (SELECT 1 FROM base_workflow_approval_policies
               WHERE tenant_id = tenant AND company_id = company AND case_key = approval_case) THEN
        RETURN;
    END IF;

    -- Same sorted, compact encoding as Workflow's canonical policy digest.
    policy_text := format(
        '{"allow_preparer":false,"approval_reason":%s,"distinct_stages":true,"rules":[],'
        '"stages":[{"key":"review","label":"Review","mode":"all","seats":['
        '{"capability":%s,"delegation":false,"escalation":null,"escalation_hours":null,'
        '"key":"reviewer","label":"Reviewer","reminder_hours":null,"selector":{"type":"capability"}}]}]}',
        require_reason::text, to_json(permission));
    INSERT INTO base_workflow_approval_policies
        (tenant_id, company_id, case_key, version, policy, digest, reason, publisher)
    VALUES (tenant, company, approval_case, 1, policy_text::jsonb,
            encode(sha256(convert_to(policy_text, 'UTF8')), 'hex'), btrim(reason), NULL)
    RETURNING id INTO publication;

    INSERT INTO base_settings (key, tenant_id, scope_type, scope_id, value, is_encrypted)
    VALUES (setting_key, tenant, 'company', company, to_jsonb(publication), false);
END;
$$;
REVOKE EXECUTE ON FUNCTION base_workflow_install_approval_policy FROM PUBLIC;
