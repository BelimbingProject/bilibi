-- Persist batch commit progress, record references and privacy erasure state on reviews.
ALTER TABLE base_agent_api_reviews
    ADD COLUMN seq bigint GENERATED ALWAYS AS IDENTITY NOT NULL,
    ADD COLUMN committed_batches jsonb NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN record_refs jsonb NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN erased_at timestamptz;
CREATE UNIQUE INDEX base_agent_api_reviews_seq ON base_agent_api_reviews(tenant_id, seq);
