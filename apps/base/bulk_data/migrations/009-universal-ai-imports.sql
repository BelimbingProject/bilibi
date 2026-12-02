-- Universal contract-driven imports, structured JSONL/Tabular JSON loads,
-- and pause/continue controls (ADR 39, issue 1072).
ALTER TABLE base_bulk_data_runs
    ADD COLUMN format text NOT NULL DEFAULT 'csv'
        CHECK (format IN ('csv', 'jsonl'));

ALTER TABLE base_bulk_data_runs DROP CONSTRAINT base_bulk_data_runs_state_check;
ALTER TABLE base_bulk_data_runs ADD CONSTRAINT base_bulk_data_runs_state_check
    CHECK (state IN ('draft', 'previewing', 'previewed', 'running', 'paused', 'completed', 'cancelled', 'undoing', 'undone'));

ALTER TABLE base_bulk_data_runs DROP CONSTRAINT base_bulk_data_runs_pass_state_check;
ALTER TABLE base_bulk_data_runs ADD CONSTRAINT base_bulk_data_runs_pass_state_check
    CHECK ((state IN ('previewing', 'previewed') AND pass = 'preview')
        OR (state IN ('running', 'completed', 'undoing', 'undone') AND pass = 'run')
        OR (state = 'paused' AND pass IN ('preview', 'run'))
        OR state IN ('draft', 'cancelled'));

ALTER TABLE base_bulk_data_rows
    ADD COLUMN row_data jsonb;
