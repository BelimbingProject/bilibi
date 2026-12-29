-- How many history rows each broker holds, so a tenant's history can be held
-- to its limit without counting rows.
ALTER TABLE base_telemetry_brokers ADD COLUMN readings bigint NOT NULL DEFAULT 0;
UPDATE base_telemetry_brokers b SET readings =
    (SELECT count(*) FROM base_telemetry_readings r WHERE r.broker_id = b.id AND r.tenant_id = b.tenant_id);
