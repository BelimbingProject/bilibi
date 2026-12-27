-- Explicit all-desks grant on a staff account: false by default (no backfill).
-- A person with all_desks = true reaches every live operating company of their
-- tenant (never trading partners), still bounded by their role and SSO policy.
ALTER TABLE users
    ADD COLUMN all_desks boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT users_all_desks_staff_only CHECK (kind = 'staff' OR NOT all_desks);
