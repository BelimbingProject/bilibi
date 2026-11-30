-- An AI connection may work in another membership of its person's identity
-- (core.agent.tenant.switch) and in a chosen company (core.agent.company.switch).
-- The connection, its tokens and the browser session that holds its switch
-- stay where they are; every request builds its scope from the acting
-- membership after Core User proves it again. Empty means the connection's
-- own membership and its remembered desk.
--
-- A switch takes effect from the next request: the transaction that writes
-- it (switched_at at or after its start) still reads the previous working
-- place, so the reviewed write's closing re-proof sees the same credential.
ALTER TABLE core_agent_connections
    ADD COLUMN acting_tenant_id bigint,
    ADD COLUMN acting_user_id bigint,
    ADD COLUMN acting_company_id bigint,
    ADD COLUMN previous_tenant_id bigint,
    ADD COLUMN previous_user_id bigint,
    ADD COLUMN previous_company_id bigint,
    ADD COLUMN switched_at timestamptz,
    ADD CONSTRAINT core_agent_connections_acting_member
        FOREIGN KEY (acting_tenant_id, acting_user_id) REFERENCES users(tenant_id, id) ON DELETE SET NULL,
    ADD CONSTRAINT core_agent_connections_previous_member
        FOREIGN KEY (previous_tenant_id, previous_user_id) REFERENCES users(tenant_id, id) ON DELETE SET NULL,
    ADD CONSTRAINT core_agent_connections_acting_pair
        CHECK ((acting_tenant_id IS NULL) = (acting_user_id IS NULL)),
    ADD CONSTRAINT core_agent_connections_previous_pair
        CHECK ((previous_tenant_id IS NULL) = (previous_user_id IS NULL)),
    ADD CONSTRAINT core_agent_connections_acting_elsewhere
        CHECK (acting_tenant_id IS NULL OR acting_tenant_id <> tenant_id),
    ADD CONSTRAINT core_agent_connections_previous_elsewhere
        CHECK (previous_tenant_id IS NULL OR previous_tenant_id <> tenant_id),
    ADD CONSTRAINT core_agent_connections_acting_company_positive
        CHECK (acting_company_id IS NULL OR acting_company_id > 0),
    ADD CONSTRAINT core_agent_connections_previous_company_positive
        CHECK (previous_company_id IS NULL OR previous_company_id > 0);
