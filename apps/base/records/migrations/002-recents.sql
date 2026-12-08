-- Records a person opened or changed, so the home page can offer them again.
-- A page view is navigation state, like a session touch: the host upserts the
-- row directly and does not write an audit action for it.
CREATE TABLE record_recents (
 tenant_id bigint NOT NULL REFERENCES tenants(id),
 user_id bigint NOT NULL,
 record_kind text NOT NULL,
 record_id text NOT NULL,
 opened_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (tenant_id, user_id, record_kind, record_id),
 CONSTRAINT record_recents_kind_len CHECK (char_length(record_kind) BETWEEN 1 AND 100),
 CONSTRAINT record_recents_id_len CHECK (char_length(record_id) BETWEEN 1 AND 128),
 CONSTRAINT record_recents_id_shape CHECK (position('/' IN record_id) = 0)
);
CREATE INDEX record_recents_opened_idx ON record_recents (tenant_id, user_id, opened_at DESC);
