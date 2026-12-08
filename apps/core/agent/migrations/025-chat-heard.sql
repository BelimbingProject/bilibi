-- When this connection last called chat_next. A machine measurement of
-- whether the app is listening, not a business fact, so later polls update
-- the column without an audit row.
ALTER TABLE core_agent_connections
    ADD COLUMN chat_heard_at timestamptz;
