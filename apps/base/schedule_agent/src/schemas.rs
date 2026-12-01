//! JSON input and output schemas for `base/schedule_agent` operations.
use bilibi_schedule::{KEEP_DAYS_MAX, KEEP_DAYS_MIN, RUN_STATUSES, TASK_STATUSES};
use serde_json::{json, Value};

pub(crate) fn empty_schema() -> Value {
    json!({"type": "object", "properties": {}})
}

pub(crate) fn task_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "search": {
                "type": "string",
                "maxLength": 255,
                "description": "Filter tasks by display label."
            },
            "status": {
                "type": "string",
                "enum": TASK_STATUSES,
                "description": "Filter by current task status."
            }
        }
    })
}

pub(crate) fn run_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "search": { "type": "string", "maxLength": 255, "description": "Filter by task label or key." },
            "tenant_id": { "type": "integer", "minimum": 1, "description": "Filter by tenant ID." },
            "status": { "type": "string", "enum": RUN_STATUSES },
            "start_date": { "type": "string", "format": "date", "description": "Start calendar day in the chosen timezone (YYYY-MM-DD)." },
            "end_date": { "type": "string", "format": "date", "description": "End calendar day in the chosen timezone (YYYY-MM-DD)." },
            "timezone": { "type": "string", "maxLength": 64, "description": "IANA timezone for start_date/end_date bounds (defaults to UTC)." },
            "page": { "type": "integer", "minimum": 1, "maximum": 1000000 },
            "page_size": { "type": "integer", "minimum": 1, "maximum": 100 }
        }
    })
}

pub(crate) fn tenant_run_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "search": { "type": "string", "maxLength": 255, "description": "Filter by task label or key." },
            "status": { "type": "string", "enum": RUN_STATUSES },
            "start_date": { "type": "string", "format": "date", "description": "Start calendar day in the chosen timezone (YYYY-MM-DD)." },
            "end_date": { "type": "string", "format": "date", "description": "End calendar day in the chosen timezone (YYYY-MM-DD)." },
            "timezone": { "type": "string", "maxLength": 64, "description": "IANA timezone for start_date/end_date bounds (defaults to UTC)." },
            "page": { "type": "integer", "minimum": 1, "maximum": 1000000 },
            "page_size": { "type": "integer", "minimum": 1, "maximum": 100 }
        }
    })
}

pub(crate) fn key_schema() -> Value {
    json!({
        "type": "object",
        "required": ["key"],
        "properties": {
            "key": { "type": "string", "maxLength": 255, "description": "Schedule definition key from task.list." }
        }
    })
}

pub(crate) fn enable_schema() -> Value {
    json!({
        "type": "object",
        "required": ["key", "fingerprint"],
        "properties": {
            "key": { "type": "string", "maxLength": 255, "description": "Schedule definition key from task.list." },
            "fingerprint": { "type": "string", "minLength": 1, "maxLength": 128, "description": "Required reviewed fingerprint from task.list to guard against code changes between read and enable." }
        }
    })
}

pub(crate) fn set_time_schema() -> Value {
    json!({
        "type": "object",
        "required": ["key", "version", "time", "timezone"],
        "properties": {
            "key": { "type": "string", "maxLength": 255, "description": "Fixed-time schedule definition key." },
            "version": { "type": "string", "maxLength": 128, "description": "Latest timing_version from task.list." },
            "time": { "type": "string", "maxLength": 5, "description": "24-hour wall time as HH:MM (for example 09:30)." },
            "timezone": { "type": "string", "maxLength": 64, "description": "IANA timezone name (for example Asia/Kuala_Lumpur or UTC)." }
        }
    })
}

pub(crate) fn reset_time_schema() -> Value {
    json!({
        "type": "object",
        "required": ["key", "version"],
        "properties": {
            "key": { "type": "string", "maxLength": 255, "description": "Schedule definition key." },
            "version": { "type": "string", "maxLength": 128, "description": "Latest timing_version from task.list." }
        }
    })
}

pub(crate) fn retention_set_schema() -> Value {
    json!({
        "type": "object",
        "required": ["days"],
        "properties": {
            "days": {
                "type": "integer",
                "minimum": KEEP_DAYS_MIN,
                "maximum": KEEP_DAYS_MAX,
                "description": "Days to keep finished schedule runs (0 keeps all runs)."
            }
        }
    })
}

pub(crate) fn tasks_output() -> Value {
    json!({"type": "object", "description": "Scheduled tasks with review, pause, effective schedule, timing_version, execution principal and latest run facts."})
}

pub(crate) fn runs_output() -> Value {
    json!({"type": "object", "description": "Paged schedule run history entries and total count."})
}

pub(crate) fn retention_output() -> Value {
    json!({"type": "object", "description": "Current schedule history retention setting in days and allowed bounds."})
}

pub(crate) fn write_output() -> Value {
    json!({"type": "object", "description": "Review summary and outcome of the schedule change."})
}
