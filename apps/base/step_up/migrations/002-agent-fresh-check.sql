-- Single-use 5-minute fresh check for an agent connection's "ask every time"
-- step-up operation confirmed in the browser (/ai/confirm/{id}), so the person
-- never has to paste a time-sensitive 2FA code into chat. Consumed once on the
-- matching operation; never covers `require_code` operations such as turning on
-- Save without asking me.
ALTER TABLE base_step_up_agent_windows
    ADD COLUMN fresh_operation text,
    ADD COLUMN fresh_until timestamptz,
    ADD CONSTRAINT base_step_up_agent_windows_fresh_check
        CHECK ((fresh_operation IS NULL) = (fresh_until IS NULL));
