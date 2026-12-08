-- The successor pair issued by a rotation, sealed, so a reuse inside the
-- 10-second grace window returns the same grant instead of starting a second
-- chain. It is cleared when the window is over and the connection is revoked.
ALTER TABLE core_agent_tokens ADD COLUMN successor_sealed jsonb;
