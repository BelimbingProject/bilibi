-- AI Connect Phase 2: per-connection @handle and thin staff-to-AI chat
-- transport (ADR 40). Message text stays out of audit and exchange logs; this
-- table is a personal-data store subject to legal holds and tenant retention.

ALTER TABLE core_agent_connections
    ADD COLUMN handle text
    CHECK (handle IS NULL OR handle ~ '^[a-z0-9][a-z0-9_-]{0,62}$');

CREATE UNIQUE INDEX core_agent_connections_live_handle_tenant_user_idx
    ON core_agent_connections(tenant_id, user_id, handle)
    WHERE revoked_at IS NULL AND handle IS NOT NULL;

CREATE UNIQUE INDEX core_agent_connections_live_handle_identity_idx
    ON core_agent_connections(identity_id, handle)
    WHERE revoked_at IS NULL AND identity_id IS NOT NULL AND handle IS NOT NULL;

CREATE TABLE core_agent_chat_conversations (
    seq bigint GENERATED ALWAYS AS IDENTITY NOT NULL UNIQUE,
    id text PRIMARY KEY CHECK (id ~ '^[0-9a-f]{32}$'),
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    user_id bigint NOT NULL,
    title text NOT NULL CHECK (length(btrim(title)) BETWEEN 1 AND 200),
    last_replied_connection_id bigint REFERENCES core_agent_connections(id) ON DELETE SET NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE
);

CREATE INDEX core_agent_chat_conversations_owner_idx
    ON core_agent_chat_conversations(tenant_id, user_id, updated_at DESC);

CREATE TABLE core_agent_chat_messages (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id text NOT NULL UNIQUE CHECK (id ~ '^[0-9a-f]{32}$'),
    conversation_id text NOT NULL REFERENCES core_agent_chat_conversations(id) ON DELETE CASCADE,
    tenant_id bigint NOT NULL REFERENCES tenants(id),
    user_id bigint NOT NULL,
    direction text NOT NULL CHECK (direction IN ('staff', 'app')),
    connection_id bigint NOT NULL REFERENCES core_agent_connections(id) ON DELETE CASCADE,
    in_reply_to_id text REFERENCES core_agent_chat_messages(id) ON DELETE SET NULL,
    body text NOT NULL CHECK (length(body) <= 4000),
    status text NOT NULL CHECK (status IN ('queued', 'delivered', 'read', 'replied', 'not_delivered', 'sent')),
    failure_reason text,
    delivery_count integer NOT NULL DEFAULT 0 CHECK (delivery_count >= 0),
    delivered_at timestamptz,
    acked_at timestamptz,
    replied_at timestamptz,
    ended_at timestamptz,
    erased_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (tenant_id, user_id) REFERENCES users(tenant_id, id) ON DELETE CASCADE
);

CREATE INDEX core_agent_chat_messages_conv_idx
    ON core_agent_chat_messages(tenant_id, conversation_id, seq ASC);

CREATE INDEX core_agent_chat_messages_deliver_idx
    ON core_agent_chat_messages(connection_id, tenant_id, seq ASC)
    WHERE direction = 'staff' AND status IN ('queued', 'delivered') AND erased_at IS NULL;

CREATE INDEX core_agent_chat_messages_retention_idx
    ON core_agent_chat_messages(tenant_id, created_at ASC);

CREATE INDEX core_agent_chat_messages_reply_to_idx
    ON core_agent_chat_messages(tenant_id, in_reply_to_id)
    WHERE in_reply_to_id IS NOT NULL;
