-- Uniform events (`core/activity`): an activity's kind becomes one more tag,
-- and the four fixed kinds leave the table. What an event is is read from its
-- tags (`core.activity.tags`), so every field is optional and the shape rules
-- live in the model, not in per-kind CHECKs.
--
-- Nothing is lost: each row keeps its kind as a tag membership, and only the
-- column that held the same fact is dropped.
--
-- The old `kind` column is the truth for what a row is, and a row carries
-- exactly one of the four shape codes afterwards. Free tags were tenant data
-- and could already be named `call`, `meeting`, `task` or `note` (a meeting
-- tagged "call" was still a meeting). Such a tag would now read as a second
-- shape and change the row, so it moves to the code `<code>-tag` with the same
-- label: the picklist value is copied under the new code (labels, hint and
-- retirement kept, a missing one made from the code), the membership follows,
-- and the row keeps what it was tagged with and what it is.
INSERT INTO base_picklist_values (tenant_id, list, code, label, labels, hint, position, retired_on)
SELECT t.tenant_id, 'core.activity.tags', t.code || '-tag',
       COALESCE(v.label, initcap(t.code)), COALESCE(v.labels, '{}'::jsonb), v.hint,
       COALESCE((SELECT max(m.position) FROM base_picklist_values m
                 WHERE m.tenant_id = t.tenant_id AND m.list = 'core.activity.tags'), 0) + 1
         + (row_number() OVER (PARTITION BY t.tenant_id ORDER BY t.code))::integer,
       v.retired_on
FROM (SELECT DISTINCT tenant_id, code FROM core_activity_tags
      WHERE code IN ('call','meeting','task','note')) t
LEFT JOIN base_picklist_values v
       ON v.tenant_id = t.tenant_id AND v.list = 'core.activity.tags' AND v.code = t.code
ON CONFLICT (tenant_id, list, code) DO NOTHING;

INSERT INTO core_activity_tags (tenant_id, activity_id, code, created_at)
SELECT tenant_id, activity_id, code || '-tag', created_at FROM core_activity_tags
WHERE code IN ('call','meeting','task','note')
ON CONFLICT (tenant_id, activity_id, code) DO NOTHING;
DELETE FROM core_activity_tags WHERE code IN ('call','meeting','task','note');

INSERT INTO core_activity_tags (tenant_id, activity_id, code)
SELECT tenant_id, id, kind FROM core_activities
ON CONFLICT (tenant_id, activity_id, code) DO NOTHING;

-- The checks that name `kind` go; the ones about values, references,
-- sharing and closed_at stay. Matched by definition, not by the generated
-- name, so no constraint is guessed.
DO $$
DECLARE c record;
BEGIN
    FOR c IN
        SELECT conname FROM pg_constraint
        WHERE conrelid = 'core_activities'::regclass AND contype = 'c'
          AND pg_get_constraintdef(oid) ~ '\mkind\M'
    LOOP
        EXECUTE format('ALTER TABLE core_activities DROP CONSTRAINT %I', c.conname);
    END LOOP;
END $$;

ALTER TABLE core_activities DROP COLUMN kind;

-- One status vocabulary for every event; which statuses a shape offers is the
-- model's rule. A span is ordered, and a note-like event may have no status.
ALTER TABLE core_activities
    ADD CONSTRAINT core_activities_status_check CHECK (
        status IS NULL OR status IN (
            'scheduled','held','not_held','canceled',
            'not_started','in_progress','pending_input','completed','deferred'
        )
    ),
    ADD CONSTRAINT core_activities_span_check CHECK (
        starts_at IS NULL OR ends_at IS NULL OR starts_at < ends_at
    );

-- The reminder and To do indexes read open work by time; a note-like event
-- (no status) is not work. The column drop removed both indexes.
CREATE INDEX core_activities_remind_idx
    ON core_activities (tenant_id, (COALESCE(starts_at, due_at)))
    WHERE deleted_at IS NULL AND closed_at IS NULL AND reminded_at IS NULL AND status IS NOT NULL;
CREATE INDEX core_activities_todo_idx
    ON core_activities (tenant_id, assignee_user_id, (COALESCE(starts_at, due_at)))
    WHERE deleted_at IS NULL AND closed_at IS NULL AND status IS NOT NULL;
