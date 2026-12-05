-- The mapping that produced each pass, so a later mapping cannot reveal a
-- source key that the original mapping treated as restricted.
ALTER TABLE base_bulk_data_runs
    ADD COLUMN pass_mappings jsonb NOT NULL DEFAULT '{}';
