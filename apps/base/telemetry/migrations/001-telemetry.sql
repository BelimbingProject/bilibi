-- Machine telemetry received over MQTT (Sparkplug B).
CREATE TABLE base_telemetry_brokers (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL,
    name text NOT NULL,
    host text NOT NULL,
    port integer NOT NULL CHECK (port BETWEEN 1 AND 65535),
    tls boolean NOT NULL,
    username text NOT NULL DEFAULT '',
    password_sealed jsonb,
    host_id text NOT NULL,
    history_days integer NOT NULL CHECK (history_days BETWEEN 1 AND 3650),
    enabled boolean NOT NULL DEFAULT true,
    -- Removed brokers stay hidden while their listener deletes their history.
    removed_at timestamptz,
    version bigint NOT NULL DEFAULT 1,
    -- What the listener last saw; not part of the version.
    connected boolean NOT NULL DEFAULT false,
    heard_at timestamptz,
    last_message_at timestamptz,
    last_error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX base_telemetry_brokers_name
    ON base_telemetry_brokers (tenant_id, lower(name)) WHERE removed_at IS NULL;

-- One Sparkplug edge node (device_id '') or one device under it.
CREATE TABLE base_telemetry_machines (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL,
    broker_id bigint NOT NULL REFERENCES base_telemetry_brokers (id) ON DELETE CASCADE,
    group_id text NOT NULL,
    node_id text NOT NULL,
    device_id text NOT NULL DEFAULT '',
    online boolean NOT NULL,
    born_at timestamptz,
    died_at timestamptz,
    last_seen_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (broker_id, group_id, node_id, device_id)
);
CREATE INDEX base_telemetry_machines_tenant
    ON base_telemetry_machines (tenant_id, group_id, node_id, device_id);

CREATE TABLE base_telemetry_metrics (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL,
    machine_id bigint NOT NULL REFERENCES base_telemetry_machines (id) ON DELETE CASCADE,
    name text NOT NULL,
    datatype integer NOT NULL,
    unit text NOT NULL DEFAULT '',
    -- The latest value: its exact text, and a number when it has one.
    value text,
    number double precision,
    at timestamptz,
    UNIQUE (machine_id, name)
);

-- History. No foreign key: a row per reading is checked by its writer, and
-- history is deleted in batches by broker.
CREATE TABLE base_telemetry_readings (
    tenant_id bigint NOT NULL,
    broker_id bigint NOT NULL,
    metric_id bigint NOT NULL,
    at timestamptz NOT NULL,
    value text,
    number double precision,
    PRIMARY KEY (metric_id, at)
);
CREATE INDEX base_telemetry_readings_age ON base_telemetry_readings (broker_id, at);
