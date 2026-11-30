-- Per-connection setting allowing plan+commit writes without a review card.
-- Switched on only by the signed-in person in the browser after a fresh 2FA check.
ALTER TABLE core_agent_connections
    ADD COLUMN save_without_asking boolean NOT NULL DEFAULT false,
    ADD COLUMN save_without_asking_until timestamptz,
    ADD CONSTRAINT core_agent_connections_save_without_asking_until_check
        CHECK (save_without_asking OR save_without_asking_until IS NULL);
