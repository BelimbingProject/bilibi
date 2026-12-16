-- Adopt existing public site logos into base_media_image_slots so pre-upgrade
-- logos count toward stored-image quotas and participate in slot replacement
-- and removal.
INSERT INTO base_media_image_slots (tenant_id, destination_kind, target_key, media_asset_id, uploaded_by_id)
SELECT
 s.tenant_id,
 'public_site_logo',
 '',
 a.id,
 CASE WHEN a.created_by_id IS NOT NULL AND a.created_by_id > 0 THEN a.created_by_id END
FROM public_sites s
JOIN base_media_assets a
 ON a.tenant_id = s.tenant_id
 AND a.id = s.logo_asset_id
WHERE s.logo_asset_id IS NOT NULL
 AND NOT a.private
ON CONFLICT (tenant_id, destination_kind, target_key) DO NOTHING;
