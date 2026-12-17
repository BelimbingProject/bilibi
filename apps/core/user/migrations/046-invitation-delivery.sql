-- Whether an invitation's email was accepted by the mail transport, so a page
-- can show a pending or failed delivery and offer to send it again instead of
-- claiming it was sent. Every open invitation has an answer: pending until the
-- transport answers. A row from before this record reads as pending, since the
-- old path could not confirm its send either.
ALTER TABLE user_invitations
 ADD COLUMN delivery text NOT NULL DEFAULT 'pending' CHECK (delivery IN ('pending','sent','failed')),
 ADD COLUMN delivery_at timestamptz;
