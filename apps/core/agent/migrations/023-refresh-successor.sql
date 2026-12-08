-- The successor pair issued by a rotation, sealed, so a reuse inside the
-- 10-second grace window returns the same grant instead of starting a second
-- chain. The expiry lets readers ignore and housekeeping clear it afterwards.
ALTER TABLE core_agent_tokens
 ADD COLUMN successor_sealed jsonb,
 ADD COLUMN successor_expires_at timestamptz;
CREATE INDEX core_agent_tokens_successor_expiry_idx
 ON core_agent_tokens(successor_expires_at)
 WHERE successor_sealed IS NOT NULL;
