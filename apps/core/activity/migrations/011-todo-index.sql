-- To do reads open tasks, calls and meetings by assignee, without waiting
-- for a reminder. The old index only matched rows the sweep had already stamped.
CREATE INDEX core_activities_todo_idx
    ON core_activities (tenant_id, assignee_user_id, (COALESCE(starts_at, due_at)))
    WHERE deleted_at IS NULL AND closed_at IS NULL AND kind <> 'note';

DROP INDEX core_activities_reminded_idx;
