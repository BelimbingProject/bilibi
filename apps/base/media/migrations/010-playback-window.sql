-- When a reader's delivery of an attachment was last recorded in the audit
-- trail, so one playback (many ranged requests) writes one row per reader and
-- file every ten minutes across every server process, not one per process.
-- `reader` is a SHA-256 of the audit attribution, never a person's ID. Rows are
-- not evidence (the audit action is): one per reader and file stays until the
-- attachment row is deleted.
CREATE TABLE base_media_playback_windows (
 tenant_id bigint NOT NULL REFERENCES tenants(id),
 attachment_public_id text NOT NULL REFERENCES base_media_attachments(public_id) ON DELETE CASCADE,
 reader text NOT NULL CHECK (reader ~ '^[0-9a-f]{64}$'),
 recorded_at timestamptz NOT NULL,
 PRIMARY KEY (tenant_id, attachment_public_id, reader)
);
