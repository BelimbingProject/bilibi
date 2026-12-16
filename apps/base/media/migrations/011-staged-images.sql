-- Staged AI Connect image uploads: bytes live as a private original in
-- `base_media_assets` under the destination's directory until the destination's
-- own save claims it inside its transaction (deleting this row and setting
-- `private = false`). While this row exists the asset is unservable, scoped to
-- its uploader and destination, deduplicated by `request_key`, capped per
-- uploader and tenant, and removed once `expires_at` passes.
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
