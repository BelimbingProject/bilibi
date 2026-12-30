-- The released application set suspended status at creation. Some imported
-- rows have no creation time; explain the only date known for those rows.
UPDATE tenants t
SET status = 'suspended',
    suspended_at = COALESCE(t.created_at, transaction_timestamp()),
    suspension_reason = CASE WHEN t.created_at IS NOT NULL
        THEN 'Created suspended. No reason was recorded.'
        ELSE 'Suspended before this upgrade. The date shown is the upgrade date.'
    END
FROM pg_temp.legacy_suspended_tenants s WHERE t.id = s.id;
