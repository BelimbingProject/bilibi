-- Track tenants where AI Connect is off so continuation slices, retries,
-- deferrals and expired leases of AI-started jobs follow the worker's
-- OnAiTenantOff policy immediately, widen the AI-holdable index to include
-- retryable and previously attempted jobs, and keep held heads in the FIFO
-- lane index so followers cannot leapfrog a held head.
CREATE TABLE base_queue_ai_tenant_holds (
    tenant_id bigint PRIMARY KEY CHECK (tenant_id > 0),
    hold_reason varchar(64) NOT NULL CHECK (hold_reason ~ '^[a-z][a-z0-9_]{0,63}$'),
    held_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

DROP INDEX base_queue_ai_holdable;
CREATE INDEX base_queue_ai_holdable ON base_queue_jobs (tenant_id, id)
WHERE ai_connection_id IS NOT NULL
    AND state IN ('available', 'scheduled', 'retryable');

DROP INDEX base_queue_tenant_fifo;
CREATE INDEX base_queue_tenant_fifo ON base_queue_jobs (tenant_id, worker_id, fifo_key, id)
WHERE fifo_key IS NOT NULL
    AND state IN ('available', 'scheduled', 'retryable', 'executing', 'held');
