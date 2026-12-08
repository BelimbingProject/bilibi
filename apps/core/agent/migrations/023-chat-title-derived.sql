-- A title made from the first message is message text, so retention and erasure
-- replace it with that message. Names that already exist were typed and stay.
ALTER TABLE core_agent_chat_conversations
    ADD COLUMN title_derived boolean NOT NULL DEFAULT false;
