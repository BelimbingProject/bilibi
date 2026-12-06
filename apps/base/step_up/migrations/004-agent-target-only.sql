ALTER TABLE base_step_up_agent_windows
    ALTER COLUMN checked_at DROP NOT NULL,
    ALTER COLUMN used_at DROP NOT NULL,
    ADD CONSTRAINT base_step_up_agent_windows_window_pair_check
        CHECK ((checked_at IS NULL) = (used_at IS NULL));
