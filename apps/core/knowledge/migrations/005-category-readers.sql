-- Who may read a category's articles. A category is open to all staff who may
-- read Knowledge until someone limits it; every existing one stays open.
-- The flag, not the rows, closes it: deleting the last chosen role or company
-- must leave the category closed, never open it to everyone.
ALTER TABLE core_knowledge_categories ADD COLUMN limited boolean NOT NULL DEFAULT false;
CREATE INDEX core_knowledge_categories_limited_idx
    ON core_knowledge_categories(tenant_id, id) WHERE limited;

CREATE TABLE core_knowledge_category_readers (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    category_id bigint NOT NULL,
    company_id bigint,
    role_id bigint,
    CHECK (num_nonnulls(company_id, role_id) = 1),
    UNIQUE NULLS NOT DISTINCT (tenant_id, category_id, company_id, role_id),
    FOREIGN KEY (tenant_id, category_id)
        REFERENCES core_knowledge_categories(tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, company_id) REFERENCES companies(tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, role_id) REFERENCES roles(tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX core_knowledge_category_readers_company_idx
    ON core_knowledge_category_readers(tenant_id, company_id) WHERE company_id IS NOT NULL;
CREATE INDEX core_knowledge_category_readers_role_idx
    ON core_knowledge_category_readers(tenant_id, role_id) WHERE role_id IS NOT NULL;

-- The categories one reader may not open: each limited category that names
-- neither a company the reader works in nor a role the reader holds, and
-- everything under it. User 0 (customers, bots and jobs) opens no limited
-- category. This is the one rule every read path uses.
CREATE FUNCTION core_knowledge_closed_categories(
    reader_tenant bigint, reader_user bigint, reader_companies bigint[]
) RETURNS SETOF bigint LANGUAGE sql STABLE AS $$
    WITH RECURSIVE closed(id) AS (
        SELECT c.id FROM core_knowledge_categories c
        WHERE c.tenant_id = reader_tenant AND c.limited
          AND NOT (reader_user > 0 AND EXISTS (
              SELECT 1 FROM core_knowledge_category_readers x
              WHERE x.tenant_id = c.tenant_id AND x.category_id = c.id
                AND (x.company_id = ANY(reader_companies) OR EXISTS (
                    SELECT 1 FROM effective_principal_roles p
                    WHERE p.tenant_id = x.tenant_id AND p.user_id = reader_user
                      AND p.role_id = x.role_id
                      AND (p.company_id IS NULL OR p.company_id = ANY(reader_companies))
                ))
          ))
        UNION
        SELECT c.id FROM core_knowledge_categories c
        JOIN closed ON c.parent_id = closed.id
        WHERE c.tenant_id = reader_tenant
    )
    SELECT id FROM closed
$$;
