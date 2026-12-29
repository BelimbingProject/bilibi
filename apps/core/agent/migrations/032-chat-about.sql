-- The record a chat message is about, taken from the page the person had open
-- when they sent it. A reply is about the same record as the message it
-- answers, so both are found, exported and erased with that record.
ALTER TABLE core_agent_chat_messages
    ADD COLUMN about_kind text,
    ADD COLUMN about_id text,
    ADD CONSTRAINT core_agent_chat_messages_about_pair
        CHECK ((about_kind IS NULL) = (about_id IS NULL));

UPDATE core_agent_chat_messages
   SET about_kind = page_context->>'record_kind',
       about_id = page_context->>'record_id'
 WHERE page_context->>'record_kind' IS NOT NULL
   AND page_context->>'record_id' IS NOT NULL;

UPDATE core_agent_chat_messages reply
   SET about_kind = sent.about_kind,
       about_id = sent.about_id
  FROM core_agent_chat_messages sent
 WHERE sent.id = reply.in_reply_to_id
   AND sent.tenant_id = reply.tenant_id
   AND sent.about_kind IS NOT NULL
   AND reply.erased_at IS NULL;

CREATE INDEX core_agent_chat_messages_about_idx
    ON core_agent_chat_messages(tenant_id, about_kind, about_id, user_id, seq DESC)
    WHERE about_kind IS NOT NULL;
