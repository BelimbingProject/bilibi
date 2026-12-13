-- Make the sole eligible company the first desk for existing staff.
-- Never infer a Person from matching names or email addresses.
DO $$
DECLARE
    account record;
    contact_id bigint;
    contact_code text;
    suffix integer;
BEGIN
    FOR account IN
        WITH sole_companies AS (
            SELECT tenant_id
            FROM companies
            WHERE deleted_at IS NULL AND status <> 'archived'
            GROUP BY tenant_id HAVING count(*) = 1
        )
        SELECT u.tenant_id, u.id, u.name
        FROM users u
        JOIN sole_companies c ON c.tenant_id = u.tenant_id
        WHERE u.kind = 'staff' AND u.status IN ('active', 'disabled')
          AND u.deleted_at IS NULL AND u.identity_id IS NOT NULL
          AND u.person_id IS NULL
        ORDER BY u.tenant_id, u.id
    LOOP
        contact_id := NULL;
        suffix := 0;
        WHILE contact_id IS NULL LOOP
            contact_code := 'staff-' || account.id
                || CASE WHEN suffix = 0 THEN '' ELSE '-' || suffix END;
            INSERT INTO persons (tenant_id, name, kind, code)
            VALUES (account.tenant_id, rtrim(left(btrim(account.name), 160)), 'human', contact_code)
            ON CONFLICT (tenant_id, code) DO NOTHING
            RETURNING id INTO contact_id;
            suffix := suffix + 1;
        END LOOP;
        UPDATE users SET person_id = contact_id, version = version + 1, updated_at = now()
        WHERE tenant_id = account.tenant_id AND id = account.id;
    END LOOP;
END $$;

WITH sole_companies AS (
    SELECT tenant_id, min(id) AS company_id
    FROM companies
    WHERE deleted_at IS NULL AND status <> 'archived'
    GROUP BY tenant_id HAVING count(*) = 1
)
INSERT INTO user_desks (tenant_id, person_id, company_id)
SELECT DISTINCT u.tenant_id, u.person_id, c.company_id
FROM users u
JOIN sole_companies c ON c.tenant_id = u.tenant_id
JOIN persons p ON p.tenant_id = u.tenant_id AND p.id = u.person_id AND p.retired_at IS NULL
WHERE u.kind = 'staff' AND u.status IN ('active', 'disabled')
  AND u.deleted_at IS NULL AND u.identity_id IS NOT NULL
  AND NOT EXISTS (
      SELECT 1 FROM user_desks d
      JOIN companies existing ON existing.tenant_id = d.tenant_id AND existing.id = d.company_id
      WHERE d.tenant_id = u.tenant_id AND d.person_id = u.person_id
        AND existing.deleted_at IS NULL
  )
ON CONFLICT (tenant_id, person_id, company_id) DO NOTHING;
