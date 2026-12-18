//! Plain-language Audit Actions presentation for sign-in, sign-out, SCIM,
//! agent edge and visitor session rows.
use crate::present::{humanize, integer, plain, text, Presentation};
use bilibi_ui::BadgeKind;
use serde_json::Value;

pub(crate) fn present(event: &str, payload: &Value) -> Option<Presentation> {
    match event {
        "user.sign_in.refused" => Some(sign_in_refused(payload)),
        "session.sign_out" => Some(sign_out(payload)),
        "user.scim.refused" => Some(scim_refused(payload)),
        "agent_edge.refused" => Some(agent_edge_refused(payload)),
        "visitor.session.opened"
        | "visitor.session.renewed"
        | "visitor.session.ended"
        | "visitor.session.revoked" => Some(visitor_session(event, payload)),
        _ => None,
    }
}

fn sign_in_kind(kind: &str) -> String {
    match kind {
        "sign-in" => "Sign-in".into(),
        "portal-sign-in" => "Portal sign-in".into(),
        "recovery" => "Password recovery".into(),
        "sso_start" => "Company sign-in start".into(),
        "sso_callback" => "Company sign-in callback".into(),
        other => humanize(other),
    }
}

fn sign_in_reason(reason: &str) -> String {
    match reason {
        "company_archived" => "Company archived".into(),
        "workspace_unavailable" => "Workspace unavailable".into(),
        "company_sign_in_required" => "Company sign-in required".into(),
        "credential_changed" => "Password changed during sign-in".into(),
        "locked" => "Account locked".into(),
        "throttled" => "Rate limited".into(),
        "pending_rejected" => "Pending sign-in rejected".into(),
        "unknown_address" => "Unknown address".into(),
        "password_too_long" => "Password too long".into(),
        other => humanize(other),
    }
}

fn sign_in_refused(payload: &Value) -> Presentation {
    let reason = text(payload, "reason").map(|r| sign_in_reason(&r));
    let kind = text(payload, "kind").map(|k| sign_in_kind(&k));
    let context = match (kind, reason) {
        (Some(kind), Some(reason)) => format!("{kind} · {reason}"),
        (None, Some(reason)) => reason,
        (Some(kind), None) => kind,
        (None, None) => "—".into(),
    };
    let result = match integer(payload, "count") {
        Some(count) => format!("Refused · {count}"),
        None => "Refused".into(),
    };
    plain(
        "Auth",
        "Sign-in refused".into(),
        context,
        &result,
        BadgeKind::Warning,
    )
}

fn sign_out(payload: &Value) -> Presentation {
    if text(payload, "result").as_deref() == Some("refused") {
        let context = match text(payload, "reason").as_deref() {
            Some("csrf_mismatch") => "CSRF mismatch".into(),
            Some(other) => humanize(other),
            None => "—".into(),
        };
        plain(
            "Auth",
            "Sign-out refused".into(),
            context,
            "Refused",
            BadgeKind::Warning,
        )
    } else {
        plain(
            "Auth",
            "Sign out".into(),
            "—".into(),
            "Completed",
            BadgeKind::Neutral,
        )
    }
}

fn scim_class_label(class: &str) -> String {
    match class {
        "unauthorized" => "Unauthorized".into(),
        "forbidden" => "Forbidden".into(),
        "missing" => "Resource not found".into(),
        "filter" => "Invalid filter".into(),
        "conflict" => "Duplicate resource".into(),
        "invalid" => "Invalid request".into(),
        "unavailable" => "Temporarily unavailable".into(),
        other => humanize(other),
    }
}

fn scim_host_reason(reason: &str) -> String {
    match reason {
        "unauthorized" => "Unauthorized".into(),
        "throttled" => "Rate limited".into(),
        "unsupported_media_type" => "Unsupported media type".into(),
        "body_too_large" => "Request too large".into(),
        "invalid_json" => "Invalid JSON".into(),
        other => humanize(other),
    }
}

fn scim_refused(payload: &Value) -> Presentation {
    if let Some(count) = integer(payload, "count") {
        let reason = text(payload, "reason").map(|r| scim_host_reason(&r));
        let status = integer(payload, "status");
        let context = match (status, reason) {
            (Some(status), Some(reason)) => format!("{status} · {reason}"),
            (None, Some(reason)) => reason,
            (Some(status), None) => status.to_string(),
            (None, None) => "—".into(),
        };
        return plain(
            "SCIM",
            "SCIM request refused".into(),
            context,
            &format!("Refused · {count}"),
            BadgeKind::Warning,
        );
    }
    let class = text(payload, "class").map(|c| scim_class_label(&c));
    let provider = integer(payload, "provider").map(|id| format!("Provider #{id}"));
    let context = match (class, provider) {
        (Some(class), Some(provider)) => format!("{class} · {provider}"),
        (Some(class), None) => class,
        (None, Some(provider)) => provider,
        (None, None) => "—".into(),
    };
    let failed = text(payload, "result").as_deref() == Some("failed");
    plain(
        "SCIM",
        "SCIM request refused".into(),
        context,
        if failed { "Failed" } else { "Refused" },
        if failed {
            BadgeKind::Danger
        } else {
            BadgeKind::Warning
        },
    )
}

fn agent_edge_refused(payload: &Value) -> Presentation {
    let endpoint = text(payload, "endpoint").unwrap_or_else(|| "Edge".into());
    let status = integer(payload, "status");
    let context = match status {
        Some(status) => format!("{endpoint} · {status}"),
        None => endpoint,
    };
    let result = match integer(payload, "count") {
        Some(count) => format!("Refused · {count}"),
        None => "Refused".into(),
    };
    plain(
        "AI and API",
        "Unauthenticated edge request refused".into(),
        context,
        &result,
        BadgeKind::Warning,
    )
}

fn visitor_session(event: &str, payload: &Value) -> Presentation {
    let summary = match event {
        "visitor.session.opened" => "Visitor session opened",
        "visitor.session.renewed" => "Visitor session renewed",
        "visitor.session.ended" => "Visitor session ended",
        "visitor.session.revoked" => "Visitor session revoked",
        _ => "Visitor session",
    };
    let site = text(payload, "site");
    let channel = text(payload, "channel");
    let context = match (site, channel) {
        (Some(site), Some(channel)) => format!("{site} · {channel}"),
        (Some(site), None) => site,
        (None, Some(channel)) => channel,
        (None, None) => "—".into(),
    };
    plain(
        "Visitor",
        summary.into(),
        context,
        "Recorded",
        BadgeKind::Neutral,
    )
}
