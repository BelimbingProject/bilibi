-- record_recents is created by base/records, which migrates before users exists.
-- The account it names is a user of that tenant.
ALTER TABLE record_recents
    ADD CONSTRAINT record_recents_user_fkey
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE;
