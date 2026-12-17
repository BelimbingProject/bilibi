-- Whether an invitation's email was accepted by the mail transport, so a page
-- can show a pending or failed delivery and offer to send it again instead of
-- claiming it was sent. NULL is an invitation from before this record.
ALTER TABLE user_invitations
 ADD COLUMN delivery text CHECK (delivery IN ('pending','sent','failed')),
 ADD COLUMN delivery_at timestamptz;

-- An open invitation from before this record was emailed by the old path,
-- which could not report a failure. Leave its delivery unknown (NULL) rather
-- than claim either outcome; the page still offers to send it again.
