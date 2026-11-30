-- The Malware scan page lists clean files too and counts every state. The
-- partial index of 003 skipped clean rows, so a clean listing or count would
-- scan the tenant's whole table. One full index serves a single state read in
-- id order and each count; the all-states listing reads the (tenant_id, id)
-- index of 001.
DROP INDEX base_media_assets_scan_idx;
CREATE INDEX base_media_assets_scan_idx ON base_media_assets (tenant_id, scan_state, id) WHERE disk <> 'external';
