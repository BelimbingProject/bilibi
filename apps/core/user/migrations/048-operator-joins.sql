-- An operator who creates a tenant may join it as staff while someone else
-- owns it. The receipt names the operator's own account there and the company
-- it gets a desk in at its first entry. One per tenant: only the transaction
-- that creates a tenant writes it.
CREATE TABLE user_operator_joins (
 tenant_id bigint PRIMARY KEY REFERENCES tenants(id),
 user_id bigint NOT NULL,
 company_id bigint NOT NULL,
 FOREIGN KEY(tenant_id,user_id) REFERENCES users(tenant_id,id),
 FOREIGN KEY(tenant_id,company_id) REFERENCES companies(tenant_id,id)
);
