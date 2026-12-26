ALTER TABLE core_activity_guests ADD COLUMN invite_sent_for_at timestamptz;

UPDATE core_activity_guests
SET invite_sent_for_at = least(invited_at, invite_sent_at)
WHERE invite_sent_at IS NOT NULL;
