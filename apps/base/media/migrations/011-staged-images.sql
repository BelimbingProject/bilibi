-- Staged AI Connect image uploads, active destination ownership slots, and the
-- retired image cleanup queue. Bytes live as a `base_media_assets` original
-- under the destination's directory (`private = true` while staged, promoted to
-- `private = false` when claimed into a slot, and deleted after the signed
-- stream lifetime once replaced or cleared with no remaining slot references).
CREATE TABLE base_media_staged_images (
 media_asset_id bigint PRIMARY KEY,
 tenant_id bigint NOT NULL REFERENCES tenants(id),
 uploaded_by_id bigint NOT NULL CHECK (uploaded_by_id > 0),
 destination_kind text NOT NULL CHECK (length(destination_kind) BETWEEN 1 AND 64),
 target_key text NOT NULL CHECK (length(target_key) <= 512),
 request_key text NOT NULL CHECK (length(request_key) BETWEEN 1 AND 132),
 content_sha256 text NOT NULL CHECK (content_sha256 ~ '^[0-9a-f]{64}$'),
 expires_at timestamptz NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(),
 UNIQUE (tenant_id, uploaded_by_id, destination_kind, target_key, request_key),
 FOREIGN KEY (tenant_id, media_asset_id) REFERENCES base_media_assets (tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX base_media_staged_images_uploader_idx
 ON base_media_staged_images (tenant_id, uploaded_by_id, expires_at, media_asset_id);
CREATE INDEX base_media_staged_images_tenant_expiry_idx
 ON base_media_staged_images (tenant_id, expires_at, media_asset_id);

CREATE TABLE base_media_image_slots (
 tenant_id bigint NOT NULL REFERENCES tenants(id),
 destination_kind text NOT NULL CHECK (length(destination_kind) BETWEEN 1 AND 64),
 target_key text NOT NULL CHECK (length(target_key) <= 512),
 media_asset_id bigint NOT NULL,
 uploaded_by_id bigint CHECK (uploaded_by_id IS NULL OR uploaded_by_id > 0),
 claimed_at timestamptz NOT NULL DEFAULT now(),
 PRIMARY KEY (tenant_id, destination_kind, target_key),
 FOREIGN KEY (tenant_id, media_asset_id) REFERENCES base_media_assets (tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX base_media_image_slots_asset_idx
 ON base_media_image_slots (tenant_id, media_asset_id);
CREATE INDEX base_media_image_slots_uploader_idx
 ON base_media_image_slots (tenant_id, uploaded_by_id, media_asset_id)
 WHERE uploaded_by_id IS NOT NULL;

CREATE TABLE base_media_retired_images (
 media_asset_id bigint PRIMARY KEY,
 tenant_id bigint NOT NULL REFERENCES tenants(id),
 uploaded_by_id bigint CHECK (uploaded_by_id IS NULL OR uploaded_by_id > 0),
 delete_after timestamptz NOT NULL,
 created_at timestamptz NOT NULL DEFAULT now(),
 FOREIGN KEY (tenant_id, media_asset_id) REFERENCES base_media_assets (tenant_id, id) ON DELETE CASCADE
);
CREATE INDEX base_media_retired_images_tenant_due_idx
 ON base_media_retired_images (tenant_id, delete_after, media_asset_id);
CREATE INDEX base_media_retired_images_uploader_idx
 ON base_media_retired_images (tenant_id, uploaded_by_id, delete_after, media_asset_id)
 WHERE uploaded_by_id IS NOT NULL;
