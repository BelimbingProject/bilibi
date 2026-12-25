-- A write whose owner needs no approval is saved at Ask before saving too.
-- 'review' names that send; approved writes keep the column null.
ALTER TABLE base_audit_mutations
    DROP CONSTRAINT base_audit_mutations_agent_permission_check,
    ADD CONSTRAINT base_audit_mutations_agent_permission_check
        CHECK (agent_permission IN ('review', 'skip_review', 'full'));

ALTER TABLE base_audit_actions
    DROP CONSTRAINT base_audit_actions_agent_permission_check,
    ADD CONSTRAINT base_audit_actions_agent_permission_check
        CHECK (agent_permission IN ('review', 'skip_review', 'full'));
