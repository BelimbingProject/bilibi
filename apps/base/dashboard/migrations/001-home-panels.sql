-- A stored arrangement shows only the ids it lists, so the two home panels
-- join the front of every saved grid that has room under the 32 panel limit.
UPDATE base_settings AS layout
SET value = added.ids || layout.value, updated_at = now()
FROM (
    SELECT stored.id, jsonb_agg(panel.id ORDER BY panel.position) AS ids
    FROM base_settings AS stored
    CROSS JOIN (VALUES (1, 'my-work'), (2, 'recently-opened')) AS panel(position, id)
    WHERE stored.key = 'ui.dashboard.layout' AND NOT stored.value ? panel.id
    GROUP BY stored.id
) AS added
WHERE layout.id = added.id
  AND jsonb_array_length(layout.value) + jsonb_array_length(added.ids) + coalesce((
      SELECT jsonb_array_length(sections.value) FROM base_settings AS sections
      WHERE sections.key = 'ui.dashboard.sections' AND sections.tenant_id = layout.tenant_id
        AND sections.scope_type = layout.scope_type AND sections.scope_id = layout.scope_id
  ), 0) <= 32;
