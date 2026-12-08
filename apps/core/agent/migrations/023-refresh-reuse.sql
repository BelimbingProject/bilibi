-- One reuse per spent refresh token inside the rotation grace window. The
-- marker keeps the window anchored on used_at, so a reuse never extends it,
-- and a second reuse is treated as a replay.
ALTER TABLE core_agent_tokens ADD COLUMN reused_at timestamptz;
