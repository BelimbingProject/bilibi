-- Durable AI connection attribution for feedback an AI submits.
-- Existing rows stay NULL: no backfill and no data change, so the inbox keeps
-- showing them exactly as before.
ALTER TABLE base_feedback ADD COLUMN actor_connection_id BIGINT;
