ALTER TABLE base_step_up_agent_windows ADD COLUMN fresh_target text
    CHECK (fresh_target IS NULL OR fresh_operation IS NOT NULL);
