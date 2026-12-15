//! JSON input and output schemas for `base/system_agent` operations.
use serde_json::{json, Value};

pub(crate) fn empty_schema() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": false})
}

pub(crate) fn locale_read_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "locale": { "type": "string" },
            "label": { "type": "string" },
            "language": { "type": "string" },
            "source": { "type": "string" },
            "inferred_country": { "type": ["string", "null"] },
            "supported": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "code": { "type": "string" },
                        "label": { "type": "string" }
                    },
                    "required": ["code", "label"]
                }
            }
        },
        "required": ["locale", "label", "language", "source", "supported"]
    })
}

pub(crate) fn locale_set_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "locale": {
                "type": "string",
                "maxLength": 32,
                "description": "Supported BCP 47 locale code from base.system_agent.locale.read."
            }
        },
        "required": ["locale"],
        "additionalProperties": false
    })
}

pub(crate) fn locale_set_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "locale": { "type": "string" },
            "label": { "type": "string" },
            "language": { "type": "string" },
            "source": { "type": "string" }
        },
        "required": ["locale", "label", "language", "source"]
    })
}

pub(crate) fn instance_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "origin": { "type": "string" },
            "role": { "type": "string", "enum": ["development", "staging", "production"] },
            "step_up_enforced": { "type": "boolean" }
        },
        "required": ["origin", "role", "step_up_enforced"]
    })
}

pub(crate) fn instance_save_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "expected_role": {
                "type": "string",
                "enum": ["development", "staging", "production"],
                "description": "Current server role from base.system_agent.instance.read, fencing stale writes."
            },
            "role": {
                "type": "string",
                "enum": ["development", "staging", "production"],
                "description": "Target server role. Changing role requires a fresh base.system.instance.role.change 2FA code."
            }
        },
        "required": ["expected_role", "role"],
        "additionalProperties": false
    })
}

pub(crate) fn installation_mode_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "mode": { "type": "string", "enum": ["shared", "isolated"] },
            "label": { "type": "string" },
            "customer_extensions": {
                "type": "array",
                "items": { "type": "string" }
            }
        },
        "required": ["mode", "label", "customer_extensions"]
    })
}

pub(crate) fn installation_mode_set_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "expected_mode": {
                "type": "string",
                "enum": ["shared", "isolated"],
                "description": "Current installation mode from base.system_agent.installation_mode.read."
            },
            "mode": {
                "type": "string",
                "enum": ["shared", "isolated"],
                "description": "Target installation mode. Changing mode requires a fresh base.system.installation.mode.change 2FA code."
            }
        },
        "required": ["expected_mode", "mode"],
        "additionalProperties": false
    })
}

pub(crate) fn diagnostics_list_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "errors": { "type": "integer", "minimum": 0 },
            "warnings": { "type": "integer", "minimum": 0 },
            "groups": { "type": "integer", "minimum": 0 },
            "truncated": { "type": "boolean" },
            "unavailable": { "type": "boolean" },
            "rows": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "severity": { "type": "string", "enum": ["error", "warning"] },
                        "source": { "type": "string" },
                        "message": { "type": "string" },
                        "count": { "type": "integer", "minimum": 0 },
                        "first_seen": { "type": "string" },
                        "last_seen": { "type": "string" }
                    },
                    "required": ["severity", "source", "message", "count", "first_seen", "last_seen"]
                }
            }
        },
        "required": ["errors", "warnings", "groups", "truncated", "unavailable", "rows"]
    })
}

pub(crate) fn diagnostics_clear_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "severity": { "type": "string", "description": "Optional: clear only this diagnostic severity (requires source and kind)." },
            "source": { "type": "string", "description": "Optional: clear only this diagnostic source (requires severity and kind)." },
            "kind": { "type": "string", "description": "Optional: clear only this diagnostic kind (requires severity and source)." }
        },
        "additionalProperties": false
    })
}

pub(crate) fn diagnostics_clear_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "cleared_groups": { "type": "integer", "minimum": 0 },
            "cleared_errors": { "type": "integer", "minimum": 0 },
            "cleared_warnings": { "type": "integer", "minimum": 0 }
        },
        "required": ["cleared_groups", "cleared_errors", "cleared_warnings"]
    })
}

pub(crate) fn feedback_submit_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "kind": { "type": "string", "enum": ["bug", "friction", "idea"] },
            "area": { "type": "string", "description": "Optional page path, module, or tool key where the issue happened." },
            "summary": { "type": "string", "description": "Short one-line summary (1 to 200 characters)." },
            "details": { "type": "string", "description": "What you tried, what broke or felt clunky, and any suggested fix. Do not include private customer names or secrets." }
        },
        "required": ["kind", "summary"]
    })
}

pub(crate) fn feedback_submit_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": { "type": "integer", "minimum": 1 },
            "kind": { "type": "string" },
            "summary": { "type": "string" },
            "status": { "type": "string" }
        },
        "required": ["id", "kind", "summary", "status"]
    })
}
