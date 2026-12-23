//! The exact filters both Audit lists share: one actor by its stable identity
//! (actor type and actor ID) and, on Data Mutations, one record by its recorded
//! kind and ID. Free-text search matches parts of words, so searching for `4`
//! also finds job 4 and record 14; these match whole values only.
//!
//! An ID without the type or kind that makes it one identity lists nothing and
//! says why: ignoring it would list other actors' or records' rows.
use bilibi_audit::ACTOR_TYPES;
use bilibi_ui::{choices, Choice, ToolbarControl};

const ACTOR_NEEDS_TYPE: &str = "Choose an actor type to filter by actor ID.";
const ACTOR_ID_NUMBER: &str = "Actor ID must be a whole number.";
const RECORD_NEEDS_KIND: &str = "Enter the record kind to filter by record ID.";
const RECORD_ID_NUMBER: &str = "Record ID must be a whole number.";

/// The URL and form keys.
pub(crate) const ACTOR_TYPE: &str = "actor_type";
pub(crate) const ACTOR_ID: &str = "actor_id";
pub(crate) const RECORD_KIND: &str = "record_kind";
pub(crate) const RECORD_ID: &str = "record_id";

/// The actor ID the reader typed, as the read takes it. `actor_type` is the
/// list's actor type filter; the ID needs one of [`ACTOR_TYPES`] beside it.
pub(crate) fn actor_id(actor_type: &str, typed: &str) -> Result<Option<i64>, &'static str> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Ok(None);
    }
    let id = typed
        .parse::<i64>()
        .ok()
        .filter(|id| *id >= 0)
        .ok_or(ACTOR_ID_NUMBER)?;
    if !ACTOR_TYPES.contains(&actor_type) {
        return Err(ACTOR_NEEDS_TYPE);
    }
    Ok(Some(id))
}

/// The record kind and ID the reader typed, trimmed; an ID must be a whole
/// number and needs a kind.
pub(crate) fn record(kind: &str, id: &str) -> Result<(String, String), &'static str> {
    let (kind, id) = (kind.trim(), id.trim());
    if id.is_empty() {
        return Ok((kind.to_owned(), String::new()));
    }
    let parsed = id
        .parse::<i64>()
        .ok()
        .filter(|parsed| *parsed >= 0)
        .ok_or(RECORD_ID_NUMBER)?;
    if kind.is_empty() {
        return Err(RECORD_NEEDS_KIND);
    }
    Ok((kind.to_owned(), parsed.to_string()))
}

/// The actor type choices, `extra` (Actions' AI Connect) last.
pub(crate) fn actor_types(extra: &[(&'static str, &'static str)]) -> Vec<Choice> {
    let mut all = vec![
        ("All actor types", ""),
        ("User", "user"),
        ("Employee", "agent"),
        ("Guest", "guest"),
        ("Console", "console"),
        ("Scheduler", "scheduler"),
        ("Queue", "queue"),
        ("System", "system"),
        ("Unknown", "unknown"),
    ];
    all.extend_from_slice(extra);
    choices(&all)
}

/// The actor ID box, `prefix` naming the list (`actions`, `mutations`).
pub(crate) fn actor_id_control(prefix: &str, value: &str) -> ToolbarControl {
    ToolbarControl::text(&format!("{prefix}-actor-id"), ACTOR_ID, "Actor ID", value)
        .numeric()
        .hint("With an actor type: the number after the actor's name, such as 2 for User 2.")
}
