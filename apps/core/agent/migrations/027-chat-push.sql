-- Optional signed push webhook delivery and page context for AI Chat (ADR 40).
-- Signing secrets are sealed with BILIBI_SETTINGS_KEY (Settings::seal_owned)
-- and never returned after creation or rotation.

ALTER TABLE core_agent_connections
    ADD COLUMN chat_push_url text
        CHECK (chat_push_url IS NULL OR length(chat_push_url) BETWEEN 8 AND 2048),
    ADD COLUMN chat_push_secret bytea,
    ADD COLUMN chat_app_url text
        CHECK (chat_app_url IS NULL OR length(chat_app_url) BETWEEN 8 AND 2048),
    ADD COLUMN chat_push_last_status smallint,
    ADD COLUMN chat_push_last_error text,
    ADD COLUMN chat_push_last_at timestamptz,
    ADD CONSTRAINT core_agent_connections_chat_push_pair
        CHECK ((chat_push_url IS NULL) = (chat_push_secret IS NULL));

ALTER TABLE core_agent_chat_messages
    ADD COLUMN page_context jsonb,
    ADD COLUMN push_dispatched_at timestamptz;
