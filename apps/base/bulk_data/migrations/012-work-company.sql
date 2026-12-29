ALTER TABLE base_bulk_data_runs
    ADD COLUMN work_company_id bigint CHECK (work_company_id >= 0);
ALTER TABLE base_bulk_data_updates
    ADD COLUMN work_company_id bigint CHECK (work_company_id >= 0);
