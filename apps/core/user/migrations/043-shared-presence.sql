-- Issue cx2027/bilibi-dom-cx#719: whether one person is occupied in each tenant.
-- One row per portable staff identity and tenant while that membership is away,
-- busy or in after-call work, so a person who works in several tenants is
-- offered no work in another tenant meanwhile. A row holds the membership and
-- nothing about the work or what the person is doing.
CREATE TABLE user_shared_presence (
 identity_id bigint NOT NULL REFERENCES user_identities(id) ON DELETE CASCADE,
 tenant_id bigint NOT NULL,
 user_id bigint NOT NULL,
 changed_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (identity_id, tenant_id),
 FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id)
);
