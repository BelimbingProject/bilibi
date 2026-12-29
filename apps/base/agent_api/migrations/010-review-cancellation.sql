-- A connection can work in several memberships. Only pending reviews need
-- to be found when the owner permanently revokes the connection.
CREATE INDEX base_agent_api_reviews_pending_connection
    ON base_agent_api_reviews(connection_id) WHERE status IN ('open','refused');

-- Older batches may have saved positions without a record reference.
CREATE FUNCTION base_agent_api_saved_refs(refs jsonb, batches jsonb)
RETURNS jsonb LANGUAGE sql IMMUTABLE AS $$
    SELECT refs || COALESCE((
        SELECT jsonb_agg(jsonb_build_object('step', position_id))
        FROM (
            SELECT jsonb_path_query(batches, '$[*].rows[*]') AS position_id
            EXCEPT SELECT jsonb_path_query(refs, '$[*].step')
        ) missing
    ), '[]'::jsonb);
$$;

-- Used both by connection shutdown and by the upgrade for grants already revoked.
CREATE FUNCTION base_agent_api_end_reviews(connections bigint[], reason text)
RETURNS void LANGUAGE sql AS $$
    UPDATE base_agent_api_reviews
    SET status='cancelled', ended_at=clock_timestamp(),
        outcome=jsonb_build_object('reason',reason),
        record_refs=base_agent_api_saved_refs(record_refs, committed_batches),
        card='{}', original_operations='[]', committed_batches='[]'
    WHERE connection_id=ANY(connections) AND status IN ('open','refused');
$$;

-- Some callers (credential resets and personal-data handlers) have only
-- the SQL transaction. PostgreSQL delivers the wake only after commit.
CREATE FUNCTION base_agent_api_review_removed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('bilibi_review_removed', json_build_array(NEW.tenant_id, NEW.user_id, NEW.id)::text);
    RETURN NULL;
END
$$;
CREATE TRIGGER base_agent_api_review_removed AFTER UPDATE OF status, erased_at ON base_agent_api_reviews
FOR EACH ROW WHEN ((NEW.status='cancelled' AND OLD.status<>'cancelled')
    OR (OLD.erased_at IS NULL AND NEW.erased_at IS NOT NULL))
EXECUTE FUNCTION base_agent_api_review_removed();
