-- An installation operator may make their own sign-in the first owner of a
-- tenant with no accounts (the Tenants page or an agent). That owner has no
-- invitation: the receipt names the account and the company it is seated in
-- at its first entry, and invitation_id stays empty.
ALTER TABLE user_tenant_owner_bootstraps ALTER COLUMN invitation_id DROP NOT NULL;
