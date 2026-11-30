-- ADR 36: the platform operator runs a customer tenant's setup from the
-- operator console. Those writes land in the customer tenant's ledger with the
-- operator as the actor; the operator's own tenant is recorded beside it, as
-- actions already record it (010-actor-tenant).
ALTER TABLE base_audit_mutations ADD COLUMN actor_tenant_id bigint;
ALTER TABLE base_audit_mutations ADD CONSTRAINT base_audit_mutation_actor_tenant CHECK
    (actor_tenant_id IS NULL OR (actor_type IN ('user','agent') AND actor_id>0 AND actor_tenant_id<>tenant_id));
