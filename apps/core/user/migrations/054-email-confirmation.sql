-- One mail budget for the sign-in across all of its memberships.
ALTER TABLE user_identities ADD COLUMN verification_sent_at timestamptz;
