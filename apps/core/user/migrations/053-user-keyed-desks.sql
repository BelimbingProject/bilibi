-- Key staff desks by user instead of contact. Existing desks move to every
-- non-deleted staff account linked to that contact; contacts with no such
-- account hold no desk, and accounts without a desk are not backfilled.
CREATE TABLE user_desks_next (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    user_id bigint NOT NULL,
    company_id bigint NOT NULL,
    UNIQUE(tenant_id, user_id, company_id),
    FOREIGN KEY(tenant_id, user_id) REFERENCES users(tenant_id, id),
    FOREIGN KEY(tenant_id, company_id) REFERENCES companies(tenant_id, id)
);

INSERT INTO user_desks_next (tenant_id, user_id, company_id)
SELECT d.tenant_id, u.id, d.company_id
FROM user_desks d
JOIN users u
  ON u.tenant_id = d.tenant_id
 AND u.person_id = d.person_id
 AND u.kind = 'staff'
 AND u.deleted_at IS NULL
GROUP BY d.tenant_id, u.id, d.company_id
ORDER BY min(d.id), u.id;

DROP TABLE user_desks;
ALTER TABLE user_desks_next RENAME TO user_desks;
ALTER SEQUENCE user_desks_next_id_seq RENAME TO user_desks_id_seq;
ALTER INDEX user_desks_next_pkey RENAME TO user_desks_pkey;
ALTER INDEX user_desks_next_tenant_id_user_id_company_id_key RENAME TO user_desks_tenant_id_user_id_company_id_key;
ALTER TABLE user_desks RENAME CONSTRAINT user_desks_next_tenant_id_fkey TO user_desks_tenant_id_fkey;
ALTER TABLE user_desks RENAME CONSTRAINT user_desks_next_tenant_id_user_id_fkey TO user_desks_tenant_id_user_id_fkey;
ALTER TABLE user_desks RENAME CONSTRAINT user_desks_next_tenant_id_company_id_fkey TO user_desks_tenant_id_company_id_fkey;
CREATE INDEX user_desks_company ON user_desks(tenant_id, company_id, user_id);
