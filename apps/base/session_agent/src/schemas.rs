//! JSON input and output schemas for `base/session_agent` operations.
use serde_json::{json, Value};

pub(crate) const MAX_PAGE: u64 = i64::MAX as u64;

pub(crate) fn empty_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

pub(crate) fn session_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "search": {
                "type": "string",
                "maxLength": 255,
                "description": "Filter by IP address, place, or user agent."
            },
            "sort_by": {
                "type": "string",
                "enum": ["last_activity", "user_id", "ip_address", "user_agent"],
                "description": "Column to sort by (defaults to 'last_activity')."
            },
            "sort_dir": {
                "type": "string",
                "enum": ["asc", "desc"],
                "description": "Sort direction (defaults to 'desc')."
            },
            "page": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_PAGE,
                "description": "1-based page number (defaults to 1)."
            },
            "page_size": {
                "type": "integer",
                "minimum": 25,
                "maximum": 300,
                "description": "Page size: 25, 50, 100, or 300 (defaults to 25)."
            }
        },
        "additionalProperties": false
    })
}

pub(crate) fn session_list_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "total_entries": { "type": "integer" },
            "page": { "type": "integer" },
            "page_size": { "type": "integer" },
            "entries": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "session_key": { "type": "string" },
                        "user_id": { "type": "integer" },
                        "user_label": { "type": "string" },
                        "device": { "type": "string" },
                        "ip_address": { "type": ["string", "null"] },
                        "place": { "type": ["string", "null"] },
                        "user_agent": { "type": ["string", "null"] },
                        "idle_seconds": { "type": "integer" },
                        "is_current": { "type": "boolean" }
                    },
                    "required": ["session_key", "user_id", "user_label", "device", "idle_seconds", "is_current"]
                }
            }
        },
        "required": ["total_entries", "page", "page_size", "entries"]
    })
}

pub(crate) fn session_key_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "session_key": {
                "type": "string",
                "maxLength": 24,
                "description": "24-character lowercase hexadecimal session key returned by session.list or own.list (never a token or cookie)."
            }
        },
        "required": ["session_key"],
        "additionalProperties": false
    })
}

pub(crate) fn session_terminate_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "terminated": { "type": "boolean" },
            "session_key": { "type": "string" },
            "user_id": { "type": "integer" },
            "ip_address": { "type": ["string", "null"] }
        },
        "required": ["terminated", "session_key", "user_id"]
    })
}

pub(crate) fn own_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "search": {
                "type": "string",
                "maxLength": 255,
                "description": "Filter own active sessions by device, IP address, or place."
            },
            "sort_by": {
                "type": "string",
                "enum": ["last_activity", "device", "ip_address", "signed_in"],
                "description": "Column to sort by (defaults to 'last_activity')."
            },
            "sort_dir": {
                "type": "string",
                "enum": ["asc", "desc"],
                "description": "Sort direction (defaults to 'desc')."
            },
            "page": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_PAGE,
                "description": "1-based page number (defaults to 1)."
            },
            "page_size": {
                "type": "integer",
                "minimum": 25,
                "maximum": 300,
                "description": "Page size: 25, 50, 100, or 300 (defaults to 25)."
            }
        },
        "additionalProperties": false
    })
}

pub(crate) fn own_list_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "total_entries": { "type": "integer" },
            "page": { "type": "integer" },
            "page_size": { "type": "integer" },
            "other_count": { "type": "integer" },
            "entries": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "session_key": { "type": "string" },
                        "device": { "type": "string" },
                        "ip_address": { "type": ["string", "null"] },
                        "place": { "type": ["string", "null"] },
                        "signed_in_at": { "type": "string" },
                        "last_activity": { "type": "string" },
                        "is_current": { "type": "boolean" }
                    },
                    "required": ["session_key", "device", "signed_in_at", "last_activity", "is_current"]
                }
            }
        },
        "required": ["total_entries", "page", "page_size", "other_count", "entries"]
    })
}

pub(crate) fn own_sign_out_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "signed_out": { "type": "boolean" },
            "session_key": { "type": "string" },
            "device": { "type": "string" }
        },
        "required": ["signed_out", "session_key", "device"]
    })
}

pub(crate) fn own_sign_out_others_output() -> Value {
    json!({
        "type": "object",
        "properties": {
            "signed_out_count": { "type": "integer" }
        },
        "required": ["signed_out_count"]
    })
}
