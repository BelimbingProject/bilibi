-- Existing answers and pending unbound operations need no conversion.
-- New plans keep only declared owner facts, encrypted until commit or expiry.
ALTER TABLE base_agent_api_commits ADD COLUMN review_bindings jsonb;
