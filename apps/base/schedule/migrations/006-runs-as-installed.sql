-- An installed job runs (ADR 47), including after an update changes it. What
-- stays is what a person chose, and a choice names no definition version:
-- disabled, or enabled, which also starts a job that waits for a person.
ALTER TABLE base_schedule_definition_reviews DROP COLUMN fingerprint;
ALTER TABLE base_schedule_definition_reviews RENAME COLUMN reviewed_at TO chosen_at;
ALTER TABLE base_schedule_definition_reviews RENAME TO base_schedule_choices;
