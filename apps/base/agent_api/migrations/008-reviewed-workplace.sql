-- Existing completed receipts remain readable. A pending plan without
-- a recorded workplace needs a fresh preview.
ALTER TABLE base_agent_api_commits ADD COLUMN workplace jsonb;
-- Reviews waiting for a decision end here. What they already saved moves to
-- the outcome, as for any ended review.
UPDATE base_agent_api_reviews r
SET status = 'cancelled',
    ended_at = clock_timestamp(),
    outcome = jsonb_build_object(
        'reason', 'This review ended when Bilibi was updated. Anything already saved stays saved. Ask your AI again for the rest.',
        'cancelled_by', 'upgrade'
    ) || COALESCE((
        SELECT jsonb_build_object(
            'final_operations', jsonb_agg(op.value ORDER BY batch.n, op.n),
            'results', jsonb_agg(
                CASE WHEN jsonb_typeof(saved.value->'result') = 'object'
                    THEN (saved.value - 'result') || (saved.value->'result')
                    ELSE saved.value->'result'
                END ORDER BY batch.n, op.n),
            'final_rows', jsonb_agg(batch.value->'rows'->(op.n::int - 1) ORDER BY batch.n, op.n)
        )
        FROM jsonb_array_elements(r.committed_batches) WITH ORDINALITY AS batch(value, n)
        CROSS JOIN LATERAL jsonb_array_elements(batch.value->'operations') WITH ORDINALITY AS op(value, n)
        CROSS JOIN LATERAL (SELECT batch.value->'results'->(op.n::int - 1) AS value) AS saved
        HAVING count(*) > 0
    ), '{}'::jsonb),
    card = '{}'::jsonb,
    original_operations = '[]'::jsonb,
    committed_batches = '[]'::jsonb
WHERE status IN ('open', 'refused');
