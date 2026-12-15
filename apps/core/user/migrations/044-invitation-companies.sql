-- Multi-company desk selection on staff invitations (BelimbingProject/bilibi#1600).
-- Keeps user_invitations.company_id as the primary company and stores all
-- selected operating companies so acceptance assigns every chosen desk.
CREATE TABLE user_invitation_companies (
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    invitation_id bigint NOT NULL REFERENCES user_invitations(id) ON DELETE CASCADE,
    company_id bigint NOT NULL,
    PRIMARY KEY (tenant_id, invitation_id, company_id),
    FOREIGN KEY (tenant_id, company_id) REFERENCES companies(tenant_id, id)
);

CREATE INDEX user_invitation_companies_invitation_idx
    ON user_invitation_companies (invitation_id);

INSERT INTO user_invitation_companies (tenant_id, invitation_id, company_id)
SELECT tenant_id, id, company_id
FROM user_invitations
WHERE company_id IS NOT NULL
ON CONFLICT DO NOTHING;
