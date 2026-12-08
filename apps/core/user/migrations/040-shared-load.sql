-- Issue cx2027/bilibi-dom-cx#560: how much of one person each tenant holds.
-- One row per portable staff identity and tenant, so a person who works in
-- several tenants is not given more than a whole person of work. A row holds
-- only a number and the membership it belongs to, no record of the work.
CREATE TABLE user_shared_load (
 identity_id bigint NOT NULL REFERENCES user_identities(id) ON DELETE CASCADE,
 tenant_id bigint NOT NULL,
 user_id bigint NOT NULL,
 percent integer NOT NULL CONSTRAINT user_shared_load_percent_check CHECK (percent > 0),
 changed_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (identity_id, tenant_id),
 FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id)
);
