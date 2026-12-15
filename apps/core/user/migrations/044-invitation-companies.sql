-- Multi-company desk selection on staff invitations (BelimbingProject/bilibi#1600).
-- Keeps user_invitations.company_id as the primary company and stores all
-- selected operating companies so acceptance assigns every chosen desk.
ALTER TABLE user_invitations
    ADD CONSTRAINT user_invitations_tenant_id_unique UNIQUE (tenant_id, id);

CREATE TABLE user_invitation_companies (
    tenant_id bigint NOT NULL,
    invitation_id bigint NOT NULL,
    company_id bigint NOT NULL,
    PRIMARY KEY (tenant_id, invitation_id, company_id),
    FOREIGN KEY (tenant_id, invitation_id) REFERENCES user_invitations (tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, company_id) REFERENCES companies (tenant_id, id)
);

INSERT INTO user_invitation_companies (tenant_id, invitation_id, company_id)
SELECT tenant_id, id, company_id
FROM user_invitations
WHERE company_id IS NOT NULL
ON CONFLICT DO NOTHING;
