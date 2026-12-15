CREATE TABLE base_picklist_lists (
 id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
 tenant_id bigint NOT NULL REFERENCES tenants(id),
 key text NOT NULL CHECK (key ~ '^tenant\.[a-z0-9_-]{1,64}$'),
 label text NOT NULL,
 parent text,
 UNIQUE (tenant_id, key)
);
