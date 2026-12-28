ALTER TABLE base_bulk_data_runs
    ADD COLUMN work_company_id bigint CHECK (work_company_id >= 0);
ALTER TABLE base_bulk_data_updates
    ADD COLUMN work_company_id bigint CHECK (work_company_id >= 0);

UPDATE base_bulk_data_runs AS run
SET work_company_id = coalesce(job.work_company_id, 0)
FROM base_queue_jobs AS job
WHERE job.tenant_id = run.tenant_id AND job.id = run.job_id
  AND job.worker_id IN ('base/bulk_data-import', 'base/bulk_data-import-undo');

UPDATE base_bulk_data_updates AS run
SET work_company_id = coalesce(job.work_company_id, 0)
FROM base_queue_jobs AS job
WHERE job.tenant_id = run.tenant_id AND job.id = run.job_id
  AND job.worker_id = 'base/bulk_data-update';
