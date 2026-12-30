-- Close reviews whose original entries have all been saved. Keep the saved
-- references for the receipt, as the normal review outcome does.
UPDATE base_agent_api_reviews r
SET record_refs = base_agent_api_saved_refs(record_refs, committed_batches),
    status = CASE WHEN EXISTS (
        SELECT FROM jsonb_array_elements(committed_batches) b
        WHERE b->>'edited' IS DISTINCT FROM 'false'
    ) THEN 'edited_and_saved' ELSE 'saved' END,
    outcome = '{}'::jsonb, ended_at = clock_timestamp(), card = '{}'::jsonb,
    original_operations = '[]'::jsonb, committed_batches = '[]'::jsonb
WHERE status IN ('open', 'refused')
  AND jsonb_array_length(original_operations) > 0
  AND (SELECT count(DISTINCT v::integer)
       FROM jsonb_array_elements(committed_batches) b
       CROSS JOIN LATERAL jsonb_array_elements_text(b->'rows') v
       WHERE v::integer >= 0 AND v::integer < jsonb_array_length(original_operations))
      = jsonb_array_length(original_operations);
