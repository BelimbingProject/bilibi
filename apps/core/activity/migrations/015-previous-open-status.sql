ALTER TABLE core_activities
 ADD COLUMN previous_open_status text
 CHECK (previous_open_status IN ('scheduled','not_started','in_progress','pending_input'));
