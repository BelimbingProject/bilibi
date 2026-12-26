//! The record-history embed (`record.history`): a demoted labelled "History" disclosure a
//! record page places in its header row, opening the record's recent mutations with their field diffs.
//!
//! A host page mounts it as a panel: `PanelSpec { id: "company-record-history",
//! embed: "audit.record-history", path: {"panel": "company-record-history",
//! "kinds": "company", "id": "<record id>"}, query: {} }`, with `kinds` the
//! comma-separated audit record kinds the record is written under (its current
//! one and a legacy one), `panel` the spec's own element id, which a panel is
//! not told otherwise, and an optional `title` query. Leave `id` out for a
//! page that lists a whole set of records (Company customisations): the trail
//! is then the latest changes to every record under `kinds`. Such a page says
//! what its kinds hold with a `records` query, a JSON list of
//! `{"kind","title","name","filter"}` (`RecordSet`): each entry of the trail is
//! headed by the title and the entry's values for the `name` fields, and a
//! kind whose every set has a `filter` lists only the changes whose values
//! before or after hold one of them
//! (`[{"kind":"base/settings","title":"Company settings","name":["key"],"filter":{"scope":"tenant"}}]`). The
//! embed's access is `admin.audit.log.list`, so a reader without it gets an
//! empty anchor and no control.
//!
//! The shared History panel keeps the disclosure open across live replies.
//! Every read reapplies the record owner's field policy before presentation.
mod entry;

use crate::{diff, names::Names, withhold::Masks};
use askama::Template;
use bilibi_audit::MutationEntry;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy};
use bilibi_locale::Locales;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    history::History,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageFuture,
        PageRequest,
    },
    ButtonVariant, Choice, EmptyState, Field, Html, InputKind,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const TRAIL: i64 = 50;
const MAX_KINDS: usize = 16;
const MAX_RECORDS: usize = 8192;

pub(crate) struct Panels {
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    pub directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    /// Names the records a change's stored ids point at.
    pub records: Arc<bilibi_records::Records>,
    pub settings: Arc<bilibi_settings::Settings>,
    /// Other modules' kinds that extend a record kind (`HISTORY_KINDS`).
    pub extensions: Arc<std::collections::BTreeMap<&'static str, Vec<&'static str>>>,
}

struct Panel {
    pages: Panels,
    id: String,
    kinds: Vec<String>,
    own_kind_count: usize,
    /// `None` reads every record under `kinds`.
    record: Option<String>,
    /// What the page's kinds hold; empty for one record.
    records: Vec<RecordSet>,
    title: String,
    field: String,
    person: String,
}

/// One set of records among a page's kinds: the changes of `kind` that hold
/// `filter` (all of them without one), headed by `title` and the values of
/// the `name` fields.
struct RecordSet {
    kind: String,
    title: String,
    name: Vec<String>,
    filter: Option<serde_json::Map<String, Value>>,
}

impl RecordSet {
    fn holds(&self, entry: &MutationEntry) -> bool {
        self.kind == entry.auditable_type
            && self.filter.as_ref().is_none_or(|filter| {
                [&entry.old_values, &entry.new_values].iter().any(|values| {
                    filter
                        .iter()
                        .all(|(field, value)| values.get(field) == Some(value))
                })
            })
    }

    fn heading(&self, entry: &MutationEntry) -> String {
        let named = self.name.iter().filter_map(|field| {
            let value = entry
                .new_values
                .get(field)
                .or_else(|| entry.old_values.get(field))?;
            match value {
                Value::String(text) if !text.is_empty() => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            }
        });
        std::iter::once(self.title.clone())
            .chain(named)
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// The `records` query: each set names one of the panel's kinds, a title, the
/// fields that name a record and an optional filter of text values.
fn records(text: &str, kinds: &[String]) -> Result<Vec<RecordSet>> {
    if text.len() > MAX_RECORDS {
        return Err(Error::Invalid);
    }
    let Ok(Value::Array(sets)) = serde_json::from_str(text) else {
        return Err(Error::Invalid);
    };
    sets.iter()
        .map(|set| {
            let kind = set["kind"]
                .as_str()
                .filter(|kind| kinds.iter().any(|k| k == kind));
            let title = set["title"].as_str().filter(|title| !title.is_empty());
            let name = set["name"].as_array().and_then(|fields| {
                fields
                    .iter()
                    .map(|field| field.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            });
            let filter = match &set["filter"] {
                Value::Null => Some(None),
                Value::Object(fields)
                    if !fields.is_empty() && fields.values().all(Value::is_string) =>
                {
                    Some(Some(fields.clone()))
                }
                _ => None,
            };
            Some(RecordSet {
                kind: kind?.to_owned(),
                title: title?.to_owned(),
                name: name?,
                filter: filter?,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(Error::Invalid)
}

#[derive(Template)]
#[template(path = "history.html")]
struct HistoryPanel<'a> {
    id: &'a str,
    title: &'a str,
    count: String,
    limit_note: String,
    field: Field,
    person: Field,
    all: ButtonVariant,
    mine: ButtonVariant,
    history: Html,
}

struct Trail {
    display: DisplayContext,
    entries: Vec<MutationEntry>,
    names: Names,
    masks: Masks,
    import_traces: BTreeSet<String>,
    custom_labels: Vec<bilibi_grid::CustomTable>,
    more: bool,
}

impl Trail {
    fn field_label(
        &self,
        records: &bilibi_records::Records,
        entry: &MutationEntry,
        field: &str,
    ) -> String {
        if let Some(label) = field.strip_prefix("custom_fields.").and_then(|key| {
            let installed = bilibi_grid::installed().ok()?;
            let table = installed.tables().find(|table| {
                table
                    .record_kinds()
                    .any(|kind| kind == entry.auditable_type)
            })?;
            self.custom_labels
                .iter()
                .filter(|custom| custom.table == table.id())
                .flat_map(|custom| &custom.columns)
                .find(|column| column.key == key)
                .map(|column| column.label.clone())
        }) {
            return label;
        }
        diff::field_label(records, entry, field)
    }
}

impl Page<Scope, Error> for Panels {
    fn render<'a>(&'a self, _request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async { Err(Error::NotFound) })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation != "record" {
                return Err(Error::NotFound);
            }
            let mut kinds: Vec<String> = request
                .path
                .get("kinds")
                .map(|kinds| kinds.split(',').map(str::trim).map(str::to_owned).collect())
                .unwrap_or_default();
            let own_kind_count = kinds.len();
            // The kinds other modules write beside these records, under the
            // same id, join the trail.
            let extra: Vec<String> = kinds
                .iter()
                .filter_map(|kind| self.extensions.get(kind.as_str()))
                .flatten()
                .map(|kind| (*kind).to_owned())
                .collect();
            for kind in extra {
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
            if kinds.is_empty()
                || kinds.len() > MAX_KINDS
                || kinds.iter().any(|kind| kind.is_empty() || kind.len() > 255)
            {
                return Err(Error::Invalid);
            }
            let record = match request.path.get("id") {
                Some(id) if !id.is_empty() && id.len() <= 128 => Some(id.clone()),
                Some(_) => return Err(Error::Invalid),
                None => None,
            };
            let id = request
                .path
                .get("panel")
                .filter(|id| !id.is_empty() && id.len() <= 128)
                .ok_or(Error::Invalid)?
                .clone();
            let title = request
                .query
                .get("title")
                .filter(|title| !title.is_empty() && title.len() <= 80)
                .cloned()
                .unwrap_or_else(|| "Record history".into());
            let records = match request.query.get("records") {
                Some(text) if record.is_none() => records(text, &kinds)?,
                Some(_) => return Err(Error::Invalid),
                None => Vec::new(),
            };
            if request.path.len() != 2 + usize::from(record.is_some())
                || request.query.len()
                    > usize::from(title != "Record history")
                        + usize::from(request.query.contains_key("records"))
            {
                return Err(Error::Invalid);
            }
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(Panel {
                pages: Panels {
                    display: self.display.clone(),
                    locales: self.locales.clone(),
                    directory: self.directory.clone(),
                    records: self.records.clone(),
                    settings: self.settings.clone(),
                    extensions: self.extensions.clone(),
                },
                id,
                kinds,
                own_kind_count,
                record,
                records,
                title,
                field: String::new(),
                person: String::new(),
            });
            Ok(Some(state))
        })
    }
}

fn filter_style(active: bool) -> ButtonVariant {
    if active {
        ButtonVariant::Primary
    } else {
        ButtonVariant::Secondary
    }
}

fn filter_field(
    id: &str,
    name: &str,
    label: &str,
    selected: &str,
    mut options: Vec<Choice>,
) -> Field {
    options.sort_by_cached_key(|choice| choice.label.to_lowercase());
    options.insert(0, Choice::new("Any", ""));
    Field::named(name)
        .id(format!("{id}-{name}"))
        .kind(InputKind::Select)
        .label(label)
        .value(selected)
        .options(options)
}

impl Panel {
    async fn read(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        let trail = self.trail(db, scope).await?;
        let own_kinds = &self.kinds[..self.own_kind_count];
        let changes = trail
            .entries
            .iter()
            .filter(|entry| {
                entry.event != "created"
                    || (self.record.is_some() && !own_kinds.contains(&entry.auditable_type))
            })
            .count();
        let count = if trail.more && changes > 0 {
            format!("{changes}+")
        } else {
            changes.to_string()
        };
        let records = &self.pages.records;
        let mut fields = BTreeSet::new();
        let mut people = BTreeMap::new();
        let mut matches = Vec::new();
        for entry in &trail.entries {
            let labels: Vec<_> = diff::changed_fields(entry)
                .iter()
                .map(|field| trail.field_label(records, entry, field))
                .collect();
            let matches_field = self.field.is_empty() || labels.contains(&self.field);
            fields.extend(labels);
            let actor = entry::Actor::new(entry, &trail);
            let mine = entry.actor_tenant_id.is_none()
                && (entry.actor_type == "user"
                    || (entry.actor_type == "agent" && entry.agent_connection_id.is_some()))
                && entry.actor_id == scope.user();
            let matches_person = match self.person.as_str() {
                "" => true,
                "mine" => mine,
                person => person == actor.key,
            };
            if matches_field && matches_person {
                matches.push((entry, actor.clone()));
            }
            people.entry(actor.key).or_insert(actor.label);
        }

        // The trail's connection is back. Resolve references for matching entries only.
        let references = diff::References::read(
            records,
            self.pages.settings.clone(),
            &trail.names,
            db,
            scope,
            matches.iter().map(|(entry, _)| *entry),
        )
        .await;
        let events = matches
            .into_iter()
            .map(|(entry, actor)| self.record_event(&trail, &references, entry, actor))
            .collect::<Result<Vec<_>>>()?;
        let all = self.field.is_empty() && self.person.is_empty();
        let empty = if all {
            EmptyState::missing("No history yet", "Changes appear here after a save.")
        } else {
            EmptyState::missing("No matching changes", "Choose All to clear the filters.")
        };
        HistoryPanel {
            id: &self.id,
            title: &self.title,
            count,
            limit_note: if trail.more {
                format!("Latest {TRAIL} changes")
            } else {
                String::new()
            },
            field: filter_field(
                &self.id,
                "field",
                "Field",
                &self.field,
                fields
                    .into_iter()
                    .map(|label| Choice::new(&label, &label))
                    .collect(),
            ),
            person: filter_field(
                &self.id,
                "person",
                "Person",
                &self.person,
                std::iter::once(Choice::new("Mine", "mine"))
                    .chain(
                        people
                            .into_iter()
                            .map(|(key, label)| Choice::new(label, key)),
                    )
                    .collect(),
            ),
            all: filter_style(all),
            mine: filter_style(self.person == "mine"),
            history: Html::render(
                &History::records(
                    &format!("{}-events", self.id),
                    &self.title,
                    events,
                    &trail.display.timezone,
                    trail.display.mode.as_str(),
                )
                .empty(empty),
            )
            .map_err(|_| Error::Internal)?,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    /// The reader's clock, the trail with the reader's withheld fields taken
    /// out, and the actors' names, on one connection given back at the end.
    async fn trail(&self, db: &Db, scope: &Scope) -> Result<Trail> {
        let client = db.get().await?;
        let locale = self
            .pages
            .locales
            .resolve(&**client, scope, None)
            .await?
            .locale;
        let display = self
            .pages
            .display
            .display(&**client, scope, None, locale)
            .await?;
        let mut trail = match &self.record {
            Some(record) => {
                bilibi_audit::subject_history(&**client, scope, &self.kinds, record, TRAIL + 1)
                    .await?
            }
            None => {
                let filters: Vec<(String, Value)> = self
                    .records
                    .iter()
                    .filter(|set| {
                        self.records
                            .iter()
                            .filter(|other| other.kind == set.kind)
                            .all(|other| other.filter.is_some())
                    })
                    .filter_map(|set| Some((set.kind.clone(), Value::Object(set.filter.clone()?))))
                    .collect();
                bilibi_audit::kinds_history(&**client, scope, &self.kinds, &filters, TRAIL + 1)
                    .await?
            }
        };
        let more = trail.len() > TRAIL as usize;
        // A save the limit cuts in two is left out rather than shown in part.
        let cut = trail.split_off(trail.len().min(TRAIL as usize));
        if let Some(next) = cut.first() {
            let whole = trail
                .iter()
                .rposition(|entry| !entry::same_save(entry, next));
            if let Some(last) = whole {
                trail.truncate(last + 1);
            }
        }
        let masks = crate::withhold::withhold(&**client, scope, &mut trail).await?;
        let trail = entry::by_save(trail);
        let has_custom_fields = trail.iter().any(|entry| {
            entry.old_values.get("custom_fields").is_some()
                || entry.new_values.get("custom_fields").is_some()
                || entry
                    .withheld
                    .iter()
                    .any(|field| field.starts_with("custom_fields."))
        });
        let custom_labels = if has_custom_fields {
            bilibi_grid::custom_tables(&**client, scope).await?
        } else {
            Vec::new()
        };
        let traces: Vec<_> = trail
            .iter()
            .filter_map(|entry| entry.trace_id.as_deref())
            .collect();
        let import_traces = bilibi_audit::action_traces(
            &**client,
            scope,
            &traces,
            "queue.job.finished",
            &json!({"worker_id": "base/bulk_data-import"}),
        )
        .await?;
        let extra_users = crate::subjects::referenced_user_ids(&trail);
        let names = crate::names::Names::read_with_users(
            &self.pages.directory,
            &**client,
            scope,
            trail.iter().map(|entry| {
                (
                    entry.actor_type.as_str(),
                    entry.actor_id,
                    entry.impersonator_id,
                    entry.agent_connection_id,
                )
            }),
            extra_users,
        )
        .await;
        Ok(Trail {
            display,
            entries: trail,
            names,
            masks,
            import_traces,
            custom_labels,
            more,
        })
    }
}

impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Event(event) => match event["type"].as_str() {
                    Some("toggle") => {}
                    Some("history-all") => {
                        self.field.clear();
                        self.person.clear();
                    }
                    Some("history-mine") => self.person = "mine".into(),
                    Some("history-filter") => {
                        let field = event["field"].as_str().ok_or(Error::Invalid)?;
                        let person = event["person"].as_str().ok_or(Error::Invalid)?;
                        if field.len() > 8192 || person.len() > 512 {
                            return Err(Error::Invalid);
                        }
                        self.field = field.into();
                        self.person = person.into();
                    }
                    _ => return Err(Error::Invalid),
                },
                LiveInput::Params(_) => return Err(Error::Invalid),
            }
            let html = self.read(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                ..LiveBody::default()
            })
        })
    }
}
