//! How a recorded action reads on the Actions screen: the plain-language
//! summary, context and outcome per event family, and the one
//! timestamp element every Audit screen uses.
use askama::Template;
use bilibi_audit::{ActionEntry, MutationEntry};
use bilibi_database::{Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_ui::{BadgeKind, Html};
use serde_json::Value;
use std::time::SystemTime;

/// Both server-decidable texts travel with the element,
/// so the shell's display-mode control swaps them without a re-render.
#[derive(Template)]
#[template(
    source = r#"<time id="{{ id }}" datetime="{{ iso }}" data-format="datetime" data-precision="{{ precision }}" data-mode="{{ mode }}" data-text-company="{{ company }}" data-text-utc="{{ utc }}" data-follow-shell="true" data-hook="DateTime" class="tabular-nums{% if !class.is_empty() %} {{ class }}{% endif %}">{{ text }}</time>"#,
    ext = "html"
)]
struct Time<'a> {
    id: &'a str,
    iso: String,
    text: String,
    company: String,
    utc: String,
    mode: &'static str,
    precision: &'static str,
    class: &'a str,
}

/// A recorded time, to the minute: the one treatment every Audit screen gives
/// a row's own timestamp.
pub fn time(display: &DisplayContext, id: &str, at: SystemTime, class: &str) -> Result<Html> {
    let instant = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    time_at(display, id, instant, Precision::Minute, class)
}

/// An instant at the given precision. A value inside a mutation diff shows
/// seconds, so two edits within one minute stay distinguishable.
pub fn time_at(
    display: &DisplayContext,
    id: &str,
    instant: jiff::Timestamp,
    precision: Precision,
    class: &str,
) -> Result<Html> {
    let rendered = display.render(instant, Format::DateTime, precision);
    Html::render(&Time {
        id,
        iso: rendered.iso,
        text: rendered.text,
        company: rendered.company,
        utc: rendered.utc,
        mode: rendered.mode.as_str(),
        precision: match precision {
            Precision::Minute => "minute",
            Precision::Second => "second",
        },
        class,
    })
    .map_err(|_| Error::Internal)
}

/// Who a ledger row attributes itself to, as both ledgers record it.
pub struct Actor<'a> {
    pub kind: &'a str,
    pub id: i64,
    pub role: Option<&'a str>,
    pub impersonator: Option<i64>,
    pub principal: Option<&'a str>,
    /// The operator tenant of a platform operator acting on this tenant's
    /// setup (ADR 36) or reading it under oversight.
    pub from_tenant: Option<i64>,
}
impl<'a> From<&'a ActionEntry> for Actor<'a> {
    fn from(action: &'a ActionEntry) -> Self {
        Self {
            kind: &action.actor_type,
            id: action.actor_id,
            role: action.actor_role.as_deref(),
            impersonator: action.impersonator_id,
            principal: action.system_principal.as_deref(),
            from_tenant: action.actor_tenant_id,
        }
    }
}
impl<'a> From<&'a MutationEntry> for Actor<'a> {
    fn from(mutation: &'a MutationEntry) -> Self {
        Self {
            kind: &mutation.actor_type,
            id: mutation.actor_id,
            role: mutation.actor_role.as_deref(),
            impersonator: mutation.impersonator_id,
            principal: mutation.system_principal.as_deref(),
            from_tenant: mutation.actor_tenant_id,
        }
    }
}

/// A system principal identifier (`invitation-accept`, `domain-events`,
/// `user.sso`) in plain sentence-case words (`Invitation accept`, `Domain
/// events`, `User SSO`).
pub(crate) fn principal_words(name: &str) -> String {
    let mut out = String::new();
    for word in name
        .split(['.', '-', '_', '/'])
        .filter(|word| !word.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }
        if word.eq_ignore_ascii_case("ai") {
            out.push_str("AI");
        } else if word.eq_ignore_ascii_case("sso") {
            out.push_str("SSO");
        } else if word.eq_ignore_ascii_case("id") {
            out.push_str("ID");
        } else if out.is_empty() {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.push_str(chars.as_str());
            }
        } else {
            out.push_str(word);
        }
    }
    out
}

/// The actor label, shared by every Audit surface.
/// `name` is the principal directory's name for the account. Without one, the
/// label is the directory's durable form (`User 7`, `Customer 9`, `Employee 3`),
/// a principal word, or `System · Name`. An account of another tenant (the
/// platform operator on this tenant's setup, ADR 36, or a parent under
/// oversight) keeps the existing `of tenant #1` suffix.
pub fn actor_label(actor: &Actor<'_>, name: Option<&str>) -> String {
    let id = actor.id;
    let named = name.filter(|text| !text.is_empty());
    if let Some(tenant) = actor.from_tenant.filter(|_| id > 0) {
        let word = named.map(str::to_owned).unwrap_or_else(|| {
            let title = if actor.kind == "agent" {
                "Employee"
            } else {
                "User"
            };
            format!("{title} {id}")
        });
        return format!("{word} of tenant #{tenant}");
    }
    if let Some(name) = named {
        return name.to_owned();
    }
    match actor.kind {
        "user" if id > 0 && actor.role == Some("customer") => format!("Customer {id}"),
        "user" if id > 0 => format!("User {id}"),
        "agent" if id > 0 => format!("Employee {id}"),
        "guest" => "Guest".into(),
        "console" => "Console".into(),
        "scheduler" => "Scheduler".into(),
        "queue" => "Queue".into(),
        "system" if actor.principal.is_some() => {
            format!(
                "System · {}",
                principal_words(actor.principal.unwrap_or_default())
            )
        }
        other if !other.is_empty() => {
            let mut word = other.chars();
            let word: String = word
                .next()
                .map(|first| {
                    first
                        .to_uppercase()
                        .chain(word.flat_map(char::to_lowercase))
                        .collect()
                })
                .unwrap_or_default();
            if id > 0 {
                format!("{word} {id}")
            } else {
                word
            }
        }
        _ => "—".into(),
    }
}

/// The operator behind an impersonated session, as the suffix both lists
/// append: ` · impersonated by {name}`, or nothing. `name` is that operator's
/// directory name; without one the suffix uses the durable `User {id}` label.
pub fn impersonated_suffix(actor: &Actor<'_>, name: Option<&str>) -> String {
    match actor.impersonator {
        Some(id) if id > 0 => {
            let who = name
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("User {id}"));
            format!(" · impersonated by {who}")
        }
        _ => String::new(),
    }
}

/// The line under the actor label on the lists: the recorded role, else the
/// principal kind (with the system principal key when named), then the
/// impersonation suffix.
pub fn actor_sub(actor: &Actor<'_>, impersonator: Option<&str>) -> String {
    let base = match actor.role.filter(|role| !role.is_empty()) {
        Some(role) => role.to_owned(),
        None if actor.kind == "system" => match actor.principal.filter(|p| !p.is_empty()) {
            Some(principal) => format!("system · {principal}"),
            None => "system".to_owned(),
        },
        None => actor.kind.to_owned(),
    };
    format!("{base}{}", impersonated_suffix(actor, impersonator))
}

/// A write or action that carries an AI connection ID, an AI Connect
/// permission, a client identity or a self-report. The actor type `agent` is
/// an employee, not this.
pub fn acted_through_ai(
    connection: Option<i64>,
    permission: Option<&str>,
    client: Option<&str>,
    report: Option<&str>,
) -> bool {
    connection.is_some() || permission.is_some() || client.is_some() || report.is_some()
}

/// Concise AI connection label showing resolved name / `@handle` and `#id`
/// (e.g. `Demo Bot (@demo_bot) #4`), or `AI connection #4` when unresolved.
pub fn connection_label(id: i64, name: Option<&str>) -> String {
    match name.map(str::trim).filter(|text| !text.is_empty()) {
        Some(label) => format!("{label} #{id}"),
        None => format!("AI connection #{id}"),
    }
}

/// Concise actor label with durable `#id` (e.g. `Alex (#1)`, `User #1`,
/// `Alex (#1) · impersonated by Pat (#2)`).
pub fn actor_with_id(actor: &Actor<'_>, name: Option<&str>, impersonator: Option<&str>) -> String {
    let id = actor.id;
    let named = name.map(str::trim).filter(|text| !text.is_empty());
    let base = if let Some(tenant) = actor.from_tenant.filter(|_| id > 0) {
        let word = match named {
            Some(name) => format!("{name} (#{id})"),
            None => {
                let title = if actor.kind == "agent" {
                    "Employee"
                } else {
                    "User"
                };
                format!("{title} #{id}")
            }
        };
        format!("{word} of tenant #{tenant}")
    } else if let Some(name) = named.filter(|_| id > 0) {
        format!("{name} (#{id})")
    } else if id > 0 {
        match actor.kind {
            "user" if actor.role == Some("customer") => format!("Customer #{id}"),
            "user" => format!("User #{id}"),
            "agent" => format!("Employee #{id}"),
            _ => actor_label(actor, named),
        }
    } else {
        actor_label(actor, named)
    };
    match actor.impersonator.filter(|id| *id > 0) {
        Some(imp_id) => {
            let who = match impersonator.map(str::trim).filter(|text| !text.is_empty()) {
                Some(name) => format!("{name} (#{imp_id})"),
                None => format!("User #{imp_id}"),
            };
            format!("{base} · impersonated by {who}")
        }
        None => base,
    }
}

/// Shared Actor cell view model for Data Mutations and Audit Actions.
pub(crate) struct ActorCell {
    pub label: String,
    pub sub: String,
    pub sub_mono: bool,
    pub permission: Option<&'static str>,
    pub ai: bool,
}

/// Builds the Actor cell shared by Data Mutations and Audit Actions.
pub(crate) fn actor_cell(
    actor: &Actor<'_>,
    names: &crate::names::Names,
    connection_id: Option<i64>,
    permission: Option<&str>,
    client: Option<&str>,
    report: Option<&str>,
) -> ActorCell {
    let ai = acted_through_ai(connection_id, permission, client, report);
    let user_name = names.user(actor.kind, actor.id, connection_id);
    let imp_name = actor.impersonator.and_then(|id| names.get(id));
    let (label, sub, sub_mono) = match connection_id.filter(|_| ai) {
        Some(conn_id) => (
            connection_label(conn_id, names.connection(conn_id)),
            format!("on behalf of {}", actor_with_id(actor, user_name, imp_name)),
            false,
        ),
        None => (
            actor_label(actor, user_name),
            actor_sub(actor, imp_name),
            true,
        ),
    };
    ActorCell {
        label,
        sub,
        sub_mono,
        permission: crate::permission_label(permission),
        ai,
    }
}

/// TODO(copy): this line is the recorded event word (`Created`,
/// `Updated`, `Deleted`, or the event key passed through `humanize`), the
/// record kind's plain singular noun, and the resolved record name when
/// available. Omits the noun when the name already starts with it on a word
/// boundary (e.g. `Created Case #12` rather than `Created case Case #12`).
/// It is not a written sentence.
pub fn activity_line(event: &str, noun: &str, name: Option<&str>) -> String {
    let noun = noun.trim();
    let verb = match event {
        "created" => "Created",
        "updated" => "Updated",
        "deleted" => "Deleted",
        other => return humanize(other),
    };
    match name.map(str::trim).filter(|text| !text.is_empty()) {
        Some(name) if starts_with_word_ci(name, noun) => format!("{verb} {name}"),
        Some(name) if !noun.is_empty() => format!("{verb} {noun} {name}"),
        Some(name) => format!("{verb} {name}"),
        None if !noun.is_empty() => format!("{verb} {noun}"),
        None => verb.to_owned(),
    }
}

fn starts_with_word_ci(text: &str, prefix: &str) -> bool {
    if prefix.is_empty() || text.len() < prefix.len() {
        return false;
    }
    let Some(head) = text.get(..prefix.len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case(prefix) {
        return false;
    }
    text[prefix.len()..]
        .chars()
        .next()
        .is_none_or(|ch| !ch.is_alphanumeric())
}

/// A same-origin staff path recorded on an action, or nothing.
pub fn internal_path(url: Option<&str>) -> Option<String> {
    let path = path_from_url(url)?;
    if path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains("..")
        && !path.contains('\\')
    {
        Some(path)
    } else {
        None
    }
}

pub struct Presentation {
    pub source: &'static str,
    pub summary: String,
    pub context: String,
    pub result: String,
    pub variant: BadgeKind,
    pub diagnostic: bool,
}

/// `Map.get(payload, key)` read the way Elixir's `to_string/1` reads it.
pub(crate) fn text(payload: &Value, key: &str) -> Option<String> {
    match payload.get(key)? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Why a refused action was refused: its sentence, else the fields it names,
/// a plan's step by step.
fn refused_context(payload: &Value) -> String {
    let parts: Vec<String> = std::iter::once(payload)
        .chain(payload["steps"].as_array().into_iter().flatten())
        .filter_map(|part| {
            text(part, "reason").or_else(|| {
                let fields: Vec<&str> = part["fields"]
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                (!fields.is_empty()).then(|| format!("Fields: {}", fields.join(", ")))
            })
        })
        .collect();
    if parts.is_empty() {
        "—".to_owned()
    } else {
        parts.join("; ")
    }
}

pub(crate) fn integer(payload: &Value, key: &str) -> Option<i64> {
    match payload.get(key)? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// Splits on `.`, `_` and `-` and capitalizes each word.
pub(crate) fn humanize(text: &str) -> String {
    text.split(['.', '_', '-'])
        .map(capitalize)
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalize(word: &str) -> String {
    let mut characters = word.chars();
    match characters.next() {
        Some(first) => first
            .to_uppercase()
            .chain(characters.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

/// The path of a recorded URL, or the URL itself when it has none.
fn path_from_url(url: Option<&str>) -> Option<String> {
    let url = url.filter(|url| !url.is_empty())?;
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("", |slash| &rest[slash..]),
        None => url,
    };
    let path = rest.split(['?', '#']).next().unwrap_or_default();
    Some(if path.is_empty() { url } else { path }.to_owned())
}

fn diagnostic_http(url: Option<&str>, route: Option<&str>) -> bool {
    let (url, route) = (url.unwrap_or_default(), route.unwrap_or_default());
    matches!(
        route,
        "default-livewire.update" | "ai.chat.turn.events" | "media.assets.stream"
    ) || ["/livewire", "/api/ai/chat/turns/", "/media/assets/"]
        .iter()
        .any(|needle| url.contains(needle))
}

/// The AI Connect sign-in steps `core/agent` records, in words.
fn connect_step(step: &str) -> Option<&'static str> {
    Some(match step {
        "client.register" => "App registration",
        "client.fetch" => "App metadata fetch",
        "consent.show" => "Connection request shown",
        "consent.deny" => "Connection refused by the person",
        "connection.authorize" => "Connection approval",
        "device.start" => "Device code request",
        "device.decide" => "Device code decision",
        "device.exchange" => "Tokens by device code",
        "code.exchange" => "Tokens by authorization code",
        "token.refresh" => "Token renewal",
        "token.request" => "Token request",
        "connection.end" => "Connection ended after reuse",
        _ => return None,
    })
}

pub(crate) fn plain(
    source: &'static str,
    summary: String,
    context: String,
    result: &str,
    variant: BadgeKind,
) -> Presentation {
    Presentation {
        source,
        summary,
        context,
        result: result.into(),
        variant,
        diagnostic: false,
    }
}

pub fn present(action: &ActionEntry) -> Presentation {
    let payload = &action.payload;
    let event = action.event.as_str();
    let dash = || "—".to_owned();
    if matches!(event, "tenancy.oversight.read" | "tenancy.oversight.query") {
        let reader = text(payload, "reader_name").unwrap_or_else(dash);
        let table = text(payload, "table").unwrap_or_else(dash);
        let summary = if event == "tenancy.oversight.read" {
            format!("Parent oversight: {reader} read {table}")
        } else {
            format!("Oversight query: {reader} read {table}")
        };
        let context = if event == "tenancy.oversight.read" {
            format!(
                "Parent: {} · grant version {} · {} rows",
                text(payload, "parent_name").unwrap_or_else(dash),
                integer(payload, "grant_version").unwrap_or(0),
                integer(payload, "row_count").unwrap_or(0)
            )
        } else {
            format!(
                "{} children · {} excluded · {} rows",
                payload["children"].as_array().map_or(0, Vec::len),
                integer(payload, "excluded").unwrap_or(0),
                integer(payload, "row_count").unwrap_or(0)
            )
        };
        return plain(
            "Oversight",
            summary,
            context,
            "Recorded",
            BadgeKind::Neutral,
        );
    }
    if let Some(summary) = event.strip_prefix("agent_access.").and_then(connect_step) {
        let refused = text(payload, "result").as_deref() == Some("refused");
        let app = text(payload, "client_name").or_else(|| text(payload, "client_id"));
        let context = if refused {
            text(payload, "reason")
        } else {
            app
        };
        let (result, variant) = if refused {
            ("Refused", BadgeKind::Warning)
        } else {
            ("Done", BadgeKind::Success)
        };
        return plain(
            "AI Connect",
            summary.into(),
            context.unwrap_or_else(dash),
            result,
            variant,
        );
    }
    if event == "http.request" {
        let method = text(payload, "method")
            .unwrap_or_else(|| "HTTP".into())
            .to_uppercase();
        let route = text(payload, "route");
        let status = integer(payload, "status");
        let duration = payload.get("duration_ms").filter(|value| !value.is_null());
        let path = path_from_url(action.url.as_deref());
        let display_route = match (route.as_deref(), &path) {
            (Some("default-livewire.update"), _) => "Livewire update".to_owned(),
            (Some(route), _) if !route.is_empty() => route.to_owned(),
            (_, Some(path)) => path.clone(),
            _ => "Request".to_owned(),
        };
        let result = match (status, duration) {
            (Some(status), Some(duration)) => {
                let milliseconds = match duration {
                    Value::Number(number) => number
                        .as_f64()
                        // money-rounding: a float to a whole number, not money
                        .map_or(0, |value| value.round() as i64)
                        .to_string(),
                    Value::String(text) => text.clone(),
                    _ => "0".into(),
                };
                format!("{status} · {milliseconds} ms")
            }
            (Some(status), None) => status.to_string(),
            _ => "Completed".into(),
        };
        let variant = match status {
            None => BadgeKind::Neutral,
            Some(status) if status >= 500 => BadgeKind::Danger,
            Some(status) if status >= 400 => BadgeKind::Warning,
            // `info` has no badge style, so a redirect reads as unstyled; the
            // neutral badge is the nearest.
            Some(status) if status >= 300 => BadgeKind::Neutral,
            Some(_) => BadgeKind::Success,
        };
        return Presentation {
            source: "HTTP",
            summary: format!("{method} {display_route}"),
            context: path.or_else(|| action.url.clone()).unwrap_or_else(dash),
            result,
            variant,
            diagnostic: diagnostic_http(action.url.as_deref(), route.as_deref()),
        };
    }
    if event == "console.command" {
        let exit_code = integer(payload, "exit_code");
        return plain(
            "Console",
            text(payload, "command").unwrap_or_else(|| "mix command".into()),
            "CLI".into(),
            &exit_code.map_or_else(|| "Completed".into(), |code| format!("Exit {code}")),
            if matches!(exit_code, None | Some(0)) {
                BadgeKind::Success
            } else {
                BadgeKind::Danger
            },
        );
    }
    // One row per console command, whatever became of it. The context column
    // carries the SQL as typed, so the command a reader is looking for can be
    // found without opening the payload.
    if event.starts_with("database_query.") {
        let (result, variant) = match event {
            "database_query.executed" => (
                format!(
                    "Succeeded · {} rows",
                    text(payload, "row_count").unwrap_or_else(|| "?".into())
                ),
                BadgeKind::Success,
            ),
            "database_query.refused" => (
                format!(
                    "Refused · {}",
                    humanize(&text(payload, "guard").unwrap_or_else(|| "guard".into()))
                ),
                BadgeKind::Danger,
            ),
            "database_query.failed" => ("Failed".into(), BadgeKind::Danger),
            _ => ("Recorded".into(), BadgeKind::Neutral),
        };
        return plain(
            "SQL console",
            text(payload, "name").unwrap_or_else(|| "Console command".into()),
            text(payload, "sql").unwrap_or_else(dash),
            &result,
            variant,
        );
    }
    if let Some(auth) = event.strip_prefix("auth.") {
        let email = text(payload, "email");
        return match auth {
            "login" => plain(
                "Auth",
                "Sign in".into(),
                dash(),
                "Succeeded",
                BadgeKind::Success,
            ),
            "logout" => plain(
                "Auth",
                "Sign out".into(),
                dash(),
                "Completed",
                BadgeKind::Neutral,
            ),
            "login.failed" => plain(
                "Auth",
                "Failed login".into(),
                email.unwrap_or_else(dash),
                "Failed",
                BadgeKind::Danger,
            ),
            _ => plain(
                "Auth",
                humanize(event),
                email.unwrap_or_else(dash),
                "Recorded",
                BadgeKind::Neutral,
            ),
        };
    }
    // A refused or failed action (`bilibi_agent_api::refusal`).
    if matches!(event, "agent_api.refused" | "page.refused") {
        let (source, summary) = if event == "page.refused" {
            (
                "Page",
                format!(
                    "{} · {}",
                    text(payload, "page").unwrap_or_else(dash),
                    text(payload, "event").unwrap_or_else(dash)
                ),
            )
        } else {
            let keys: Vec<&str> = payload["operations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            ("AI and API", keys.join(", "))
        };
        let failed = payload["result"] == "failed";
        let outcome = if failed { "Failed" } else { "Refused" };
        let error = text(payload, "error").unwrap_or_else(dash);
        return plain(
            source,
            summary,
            refused_context(payload),
            &format!("{outcome} · {}", humanize(&error)),
            if failed {
                BadgeKind::Danger
            } else {
                BadgeKind::Warning
            },
        );
    }
    if event == "queue.job.finished" {
        let worker = text(payload, "worker_id").unwrap_or_else(|| "Job".into());
        let state = text(payload, "state").unwrap_or_default();
        let failure = text(payload, "failure_code");
        let mut context = Vec::new();
        if let Some(id) = integer(payload, "job_id") {
            context.push(format!("Job #{id}"));
        }
        if let Some(attempt) = integer(payload, "attempt") {
            context.push(format!("attempt {attempt}"));
        }
        if let Some(code) = failure {
            context.push(humanize(&code));
        }
        let (result, variant) = match state.as_str() {
            "completed" => ("Completed", BadgeKind::Success),
            "cancelled" => ("Cancelled", BadgeKind::Warning),
            "retryable" => ("Retryable", BadgeKind::Warning),
            "discarded" => ("Discarded", BadgeKind::Danger),
            _ => ("Recorded", BadgeKind::Neutral),
        };
        return plain(
            "Queue",
            worker,
            if context.is_empty() {
                dash()
            } else {
                context.join(" · ")
            },
            result,
            variant,
        );
    }
    if event == "schedule.run.skipped" {
        let key = text(payload, "key").unwrap_or_else(|| "Schedule".into());
        let reason = text(payload, "reason").unwrap_or_else(|| "skipped".into());
        let context = match text(payload, "intended_time") {
            Some(at) => format!("{} · {at}", humanize(&reason)),
            None => humanize(&reason),
        };
        return plain("Schedule", key, context, "Skipped", BadgeKind::Warning);
    }
    if event.starts_with("queue.job.") {
        let failed = event == "queue.job.failed";
        return plain(
            "Queue",
            text(payload, "job").unwrap_or_else(|| "Job".into()),
            text(payload, "queue").unwrap_or_else(|| "default".into()),
            if failed { "Failed" } else { "Processed" },
            if failed {
                BadgeKind::Danger
            } else {
                BadgeKind::Success
            },
        );
    }
    if let Some(name) = event.strip_prefix("domain.") {
        let status = text(payload, "status").unwrap_or_else(|| "Recorded".into());
        let failed = status.to_lowercase().contains("fail");
        return plain(
            "Domain",
            format!("Domain {}", humanize(name)),
            text(payload, "domain").unwrap_or_else(dash),
            &status,
            if failed {
                BadgeKind::Danger
            } else {
                BadgeKind::Success
            },
        );
    }
    if let Some(presented) = crate::present_doors::present(event, payload) {
        return presented;
    }
    plain(
        "System",
        humanize(event),
        dash(),
        "Recorded",
        BadgeKind::Neutral,
    )
}
