CREATE INDEX sessions_active_fingerprint_idx ON sessions (sha256(id::bytea))
    WHERE ended_reason IS NULL;
CREATE INDEX sessions_active_key_idx ON sessions (left(encode(sha256(id::bytea), 'hex'), 24))
    WHERE ended_reason IS NULL;
