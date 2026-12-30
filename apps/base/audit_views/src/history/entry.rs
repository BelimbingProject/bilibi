use super::{Panel, Trail};
use crate::{diff, mutations, present};
use bilibi_audit::MutationEntry;
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ClientIdentity, SelfReport};
use bilibi_ui::{
    history::{Circle, Details, Diff, Event, Person, RecordChange, RecordEvent},
    Html,
};
use serde_json::{Map, Value};

/// Rows the record's owner wrote for one save: it may record a change per field.
pub(super) fn same_save(a: &MutationEntry, b: &MutationEntry) -> bool {
    a.event == "updated"
        && b.event == "updated"
        && a.trace_id.is_some()
        && a.trace_id == b.trace_id
        && a.auditable_type == b.auditable_type
        && a.auditable_id == b.auditable_id
}

/// One entry per save and record, holding only what the page shows as
/// fields. `rows` are newest first and already withheld for this reader.
pub(super) fn by_save(rows: Vec<MutationEntry>) -> Vec<MutationEntry> {
    let mut saves: Vec<MutationEntry> = Vec::with_capacity(rows.len());
    for row in rows {
        match saves.iter_mut().find(|save| same_save(save, &row)) {
            Some(save) => add_earlier(save, row),
            None => saves.push(row),
        }
    }
    for save in &mut saves {
        let blank = save.event != "updated";
        for values in [&mut save.old_values, &mut save.new_values] {
            if let Value::Object(fields) = values {
                for bookkeeping in ["id", "tenant_id", "version", "created_at", "updated_at"] {
                    fields.remove(bookkeeping);
                }
                if blank {
                    drop_blank(fields);
                }
            }
        }
    }
    saves
}

/// The earlier row's old values win; the later row's new values stay.
fn add_earlier(save: &mut MutationEntry, earlier: MutationEntry) {
    if let (Value::Object(old), Value::Object(before)) = (&mut save.old_values, earlier.old_values)
    {
        old.extend(before);
    }
    if let (Value::Object(new), Value::Object(before)) = (&mut save.new_values, earlier.new_values)
    {
        for (field, value) in before {
            new.entry(field).or_insert(value);
        }
    }
    for (fields, earlier) in [
        (&mut save.withheld, earlier.withheld),
        (&mut save.masked, earlier.masked),
    ] {
        for field in earlier {
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
    }
}

/// A creation or deletion has nothing to say about a field that holds nothing.
/// An empty `company_ids` means all companies, so it stays.
fn drop_blank(fields: &mut Map<String, Value>) {
    fields.retain(|field, value| match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty() || field == "company_ids",
        Value::Object(inner) => {
            drop_blank(inner);
            true
        }
        _ => true,
    });
}

#[derive(Clone)]
pub(super) struct Actor {
    pub(super) key: String,
    pub(super) label: String,
    is_ai: bool,
    is_import: bool,
}

impl Actor {
    pub(super) fn new(entry: &MutationEntry, trail: &Trail) -> Self {
        let is_import = entry
            .trace_id
            .as_ref()
            .is_some_and(|trace| trail.import_traces.contains(trace));
        let is_ai = present::acted_through_ai(
            entry.agent_connection_id,
            entry.agent_permission.as_deref(),
            entry.client_identity.as_deref(),
            entry.agent_self_report.as_deref(),
        );
        let label = if is_import {
            "System · Import".into()
        } else if is_ai {
            let name = entry
                .agent_connection_id
                .and_then(|id| trail.names.connection(id));
            Person::ai(name.and_then(connection_handle)).name
        } else {
            present::actor_label(
                &entry.into(),
                trail
                    .names
                    .user(&entry.actor_type, entry.actor_id, entry.agent_connection_id),
            )
        };
        let key = if is_import {
            "import".into()
        } else {
            format!(
                "{}/{}/{}/{}/{}",
                entry.actor_tenant_id.unwrap_or_default(),
                entry.actor_type,
                entry.actor_id,
                entry.agent_connection_id.unwrap_or_default(),
                entry.system_principal.as_deref().unwrap_or_default()
            )
        };
        Self {
            key,
            label,
            is_ai,
            is_import,
        }
    }
}

/// The principal directory names AI connections as `@handle` or
/// `Name (@handle)`. Older connections may only have their display label.
fn connection_handle(label: &str) -> Option<&str> {
    label.strip_prefix('@').or_else(|| {
        let (_, handle) = label.rsplit_once(" (@")?;
        handle.strip_suffix(')')
    })
}

impl Panel {
    pub(super) fn record_event(
        &self,
        trail: &Trail,
        references: &diff::References,
        entry: &MutationEntry,
        actor: Actor,
    ) -> Result<RecordEvent<'static>> {
        let id = format!("{}-entry-{}", self.id, entry.id);
        let overridden = trail.overridden(entry);
        let (circle, status) = match entry.event.as_str() {
            "created" if overridden.is_some() => (Circle::Edit, "Set".into()),
            "created" => (Circle::Created, "Created".into()),
            "updated" => (Circle::Edit, "Edited".into()),
            "deleted" => (Circle::Neutral, "Deleted".into()),
            other => (Circle::Neutral, mutations::capitalize(other)),
        };
        let when = jiff::Timestamp::try_from(entry.occurred_at).map_err(|_| Error::Internal)?;
        let records = &self.pages.records;
        let mut lines = mutations::diff_lines(
            &trail.display,
            &id,
            entry,
            (records, references),
            "text-danger-ink",
            "text-success-ink",
        )?;
        if let Some(set) = overridden {
            lines.retain(|line| !set.says(&line.field));
        }
        let masked = trail.masks.get(&entry.auditable_type);
        let sensitive = lines.iter().any(|line| {
            line.sensitive
                || line.masked
                || line.withheld
                || line.capture_redacted
                || masked.is_some_and(|fields| fields.contains_key(&line.field))
        });
        let created = entry.event == "created" && overridden.is_none();
        let count = match lines.len() {
            1 => "1 field".into(),
            n => format!("{n} fields"),
        };
        let mut event = Event::new(id, when, status);
        event.circle = circle;
        event.person = Person::named(actor.label);
        if lines.is_empty() {
            event.comment = Some("No field changes recorded.".into());
        } else if created {
            event.comment = Some(format!("Created with {count}."));
        } else {
            event.tags.push(count);
        }
        if sensitive {
            event.tags.push("Sensitive".into());
        }
        if actor.is_import {
            event.tags.push("Import".into());
        }
        event.details = Some(Details {
            id: entry.id.to_string(),
            facts: facts(entry, trail, actor.is_ai, actor.is_import),
        });
        let changes = lines
            .into_iter()
            .map(|line| RecordChange {
                field: trail.field_label(records, entry, &line.field),
                diff: if line.withheld {
                    Diff::Restricted(line.restricted)
                } else if line.sensitive {
                    Diff::Restricted(Html::text("redacted"))
                } else {
                    Diff::Values {
                        from: line.old,
                        to: line.new,
                    }
                },
            })
            .collect();
        Ok(RecordEvent {
            event,
            title: trail.heading(entry),
            changes,
            collapsed: created,
        })
    }
}

fn facts(
    entry: &MutationEntry,
    trail: &Trail,
    is_ai: bool,
    is_import: bool,
) -> Vec<(String, String)> {
    let actor = present::actor_with_id(
        &entry.into(),
        trail
            .names
            .user(&entry.actor_type, entry.actor_id, entry.agent_connection_id),
        entry.impersonator_id.and_then(|id| trail.names.get(id)),
    );
    let mut facts = vec![(
        if is_import {
            "Started by"
        } else if is_ai {
            "Acting for"
        } else {
            "Actor"
        }
        .into(),
        actor,
    )];
    if let Some(level) = crate::permission_label(entry.agent_permission.as_deref()) {
        facts.push(("AI Connect".into(), level.into()));
    }
    if let Some(client) = &entry.client_identity {
        facts.push((ClientIdentity::LABEL.into(), client.clone()));
    }
    if let Some(report) = &entry.agent_self_report {
        facts.push((SelfReport::LABEL.into(), report.clone()));
    }
    facts
}
