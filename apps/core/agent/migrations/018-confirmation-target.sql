ALTER TABLE core_agent_confirmations ADD COLUMN target_id bigint CHECK (target_id > 0);
