-- Distinguishes self-service portal submissions from staff-entered requests so
-- due-date handler notices never route to customers and per-customer portal
-- rate limits count only self-service submissions.
ALTER TABLE base_privacy_requests
    ADD COLUMN source text NOT NULL DEFAULT 'staff' CHECK (source IN ('staff', 'portal'));
