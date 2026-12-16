-- Adopt existing company identity image setting references into
-- base_media_image_slots so pre-upgrade assets count toward stored-image
-- quotas and participate in slot replacement and removal.
WITH parsed AS (
 SELECT
  key,
  tenant_id,
  scope_type,
  scope_id,
  CASE
   WHEN jsonb_typeof(value) = 'number' AND value::text ~ '^[1-9][0-9]{0,18}$'
   THEN (value::text)::bigint
  END AS asset_id
 FROM base_settings
 WHERE key = 'company.identity_image_asset_id'
  AND scope_type IN ('global', 'tenant', 'company')
  AND NOT is_encrypted
)
INSERT INTO base_media_image_slots (tenant_id, destination_kind, target_key, media_asset_id, uploaded_by_id)
SELECT
 a.tenant_id,
 'setting',
 CASE p.scope_type
  WHEN 'company' THEN 'company:' || p.scope_id::text || ':' || p.key
  ELSE p.scope_type || ':0:' || p.key
 END,
 a.id,
 CASE WHEN a.created_by_id IS NOT NULL AND a.created_by_id > 0 THEN a.created_by_id END
FROM parsed p
JOIN base_media_assets a
 ON a.id = p.asset_id
 AND (p.scope_type = 'global' OR a.tenant_id = p.tenant_id)
WHERE p.asset_id IS NOT NULL
 AND NOT a.private
ON CONFLICT (tenant_id, destination_kind, target_key) DO NOTHING;
