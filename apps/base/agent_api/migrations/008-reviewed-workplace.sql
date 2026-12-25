-- Existing completed receipts remain readable. A pending plan without
-- a recorded workplace needs a fresh preview.
ALTER TABLE base_agent_api_commits ADD COLUMN workplace jsonb;
