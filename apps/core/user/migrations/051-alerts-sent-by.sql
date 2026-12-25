-- Who sent an alert (an AI bot acting for a person); null for every notice a
-- module wrote. The hourly limit counts these rows.
ALTER TABLE notifications
 ADD COLUMN sent_by bigint,
 ADD FOREIGN KEY(tenant_id,sent_by) REFERENCES users(tenant_id,id) ON DELETE SET NULL (sent_by);
CREATE INDEX notifications_sent_by_idx ON notifications(tenant_id,sent_by,created_at DESC) WHERE sent_by IS NOT NULL;
