-- Track AI connections that were revoked or switched off so the jobs each one
-- started, with their continuation slices, retries, deferrals and expired
-- leases, follow the worker's OnAiTenantOff policy. A connection can work in
-- more than one tenant, so the marker is keyed by the connection alone
-- (a historical reference, no Core FK).
CREATE TABLE base_queue_ai_connection_holds (
    ai_connection_id bigint PRIMARY KEY CHECK (ai_connection_id > 0),
    hold_reason varchar(64) NOT NULL CHECK (hold_reason ~ '^[a-z][a-z0-9_]{0,63}$'),
    held_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
