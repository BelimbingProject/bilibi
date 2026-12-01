-- Bilibi has no production data yet. Replace the former timed auto-save
-- switch with one durable per-connection permission and discard old requests.
DELETE FROM core_agent_confirmations;

ALTER TABLE core_agent_connections
    DROP COLUMN save_without_asking,
    DROP COLUMN save_without_asking_until,
    ADD COLUMN permission_level text NOT NULL DEFAULT 'review'
        CHECK (permission_level IN ('review', 'skip_review', 'full')),
    ADD COLUMN display_label varchar(255);

ALTER TABLE core_agent_confirmations
    DROP CONSTRAINT core_agent_confirmations_kind_check,
    DROP COLUMN save_without_asking_until,
    ADD COLUMN requested_permission text
        CHECK (requested_permission IN ('skip_review', 'full')),
    ADD CONSTRAINT core_agent_confirmations_kind_check
        CHECK (kind IN ('permission', 'step_up')),
    ADD CONSTRAINT core_agent_confirmations_permission_check
        CHECK ((kind = 'permission') = (requested_permission IS NOT NULL));
