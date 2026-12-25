-- Cross-tenant staff membership reads (the shell's tenant bar, portable pins,
-- AI Connect memberships and sign-in) join `users` on `identity_id` without a
-- fixed `tenant_id`, and `users_identity_fkey` checks it on identity deletes.
CREATE INDEX users_identity_idx ON users(identity_id, tenant_id, id);
