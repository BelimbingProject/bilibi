-- Every live connection gets an @handle, so AI Chat can address it.
-- Connections approved before migration 020 had none, and AI Chat skipped
-- them. Each gets a handle made from its app name the way a new connection
-- does (`slugify_handle` in src/chat.rs: lowercase ASCII letters and digits,
-- other runs become one dash, at most 55 characters, "ai-app" when nothing
-- is left), with -2, -3, ... added while another live connection of the same
-- account or portable sign-in already uses it. The person can rename it in
-- place on AI Connect. Ended connections keep their empty handle.
DO $$
DECLARE
    conn record;
    base text;
    candidate text;
    n integer;
BEGIN
    FOR conn IN
        SELECT id, tenant_id, user_id, identity_id,
               COALESCE(NULLIF(btrim(display_label), ''), agent_id) AS name
        FROM core_agent_connections
        WHERE revoked_at IS NULL AND handle IS NULL
        ORDER BY id
        FOR UPDATE
    LOOP
        base := btrim(left(regexp_replace(lower(conn.name), '[^a-z0-9]+', '-', 'g'), 55), '-');
        IF base = '' THEN
            base := 'ai-app';
        END IF;
        candidate := base;
        n := 1;
        WHILE EXISTS (
            SELECT 1 FROM core_agent_connections c
            WHERE c.revoked_at IS NULL AND c.handle = candidate
              AND ((c.tenant_id = conn.tenant_id AND c.user_id = conn.user_id)
                   OR (conn.identity_id IS NOT NULL AND c.identity_id = conn.identity_id))
        ) LOOP
            n := n + 1;
            candidate := base || '-' || n;
        END LOOP;
        UPDATE core_agent_connections SET handle = candidate WHERE id = conn.id;
    END LOOP;
END
$$;
