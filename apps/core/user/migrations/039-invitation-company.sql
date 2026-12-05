-- The company a membership invitation seats the new member at when they
-- accept. Null seats nobody: an invitation sent before this column, or sent
-- with no company, still accepts and leaves them with no desk.
ALTER TABLE user_invitations
    ADD COLUMN company_id bigint,
    ADD FOREIGN KEY (tenant_id, company_id) REFERENCES companies (tenant_id, id);
