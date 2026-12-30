//! The record-history embed (`record.history`): a demoted labelled "History" disclosure a
//! record page places in its header row, opening the record's recent mutations with their field diffs.
//!
//! **A page** gets it from its owner's `bilibi_authz::history::PageHistory`:
//! the host mounts `audit.page-history` with the page's service, operation and
//! address, and every read asks the declaration what this reader may see. A
//! person who may edit the record sees its history, as does one with the audit
//! permission. Nobody else does, whatever the request says.
//!
//! **A host that names the kinds itself** mounts `audit.record-history`:
//! `PanelSpec { id: "company-record-history", embed: "audit.record-history",
//! path: {"panel": "company-record-history", "kinds": "company",
//! "id": "<record id>"}, query: {} }`, with `kinds` comma-separated and an
//! optional `title` query. Leave `id` out for a whole set of records, and say
//! what the kinds hold with a `records` query, a JSON list of
//! `{"kind","title","name","filter"}` (`RecordSet`): each entry of the trail is
//! headed by the title and the entry's values for the `name` fields, and a
//! kind whose every set has a `filter` lists only the changes whose values
//! before or after hold one of them. It opens to the audit permission alone,
//! because no owner said who may edit those records.
//!
//! The shared History panel keeps the disclosure open across live replies.
//! Every read reapplies the record owner's field policy before presentation.
mod entry;
mod read;
mod source;

pub(crate) use read::{bind, RECORD_HISTORY};
use source::{Extensions, Listed, Source};

use crate::{diff, names::Names, withhold::Masks};
use askama::Template;
use bilibi_audit::MutationEntry;
use bilibi_authz::history::PageHistory;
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
/// The kind every setting is written under.
const SETTINGS: &str = "base/settings";

#[derive(Clone)]
pub(crate) struct Panels {
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    pub directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    /// Names the records a change's stored ids point at.
    pub records: Arc<bilibi_records::Records>,
    pub settings: Arc<bilibi_settings::Settings>,
    /// Other modules' kinds that extend a record kind (`HISTORY_KINDS`).
    pub extensions: Arc<Extensions>,
    /// The pages whose owners declared a History.
    pub declared: Arc<BTreeMap<(&'static str, &'static str), &'static PageHistory>>,
}

struct Panel {
    pages: Panels,
    id: String,
    source: Source,
    title: String,
    field: String,
    person: String,
}

/// One set of records among a page's kinds: the changes of `kind` that hold
/// `filter` (all of them without one), headed by `title` and the values of
/// the `name` fields.
#[derive(Clone)]
struct RecordSet {
    kind: String,
    title: String,
    name: Vec<String>,
    /// The one record of the kind, for a kind whose values do not name it.
    id: Option<String>,
    filter: Option<serde_json::Map<String, Value>>,
    /// Each row replaces a default, so the first one is a change.
    overrides: bool,
}

impl RecordSet {
    /// Whether the entry's heading or the setting's own bookkeeping already
    /// says `field`, so the first value of an override leaves it out.
    fn says(&self, field: &str) -> bool {
        self.name.iter().any(|name| name == field)
            || self
                .filter
                .as_ref()
                .is_some_and(|filter| filter.contains_key(field))
            || (self.kind == SETTINGS
                && matches!(field, "key" | "scope" | "scope_id" | "is_encrypted"))
    }

    fn holds(&self, entry: &MutationEntry) -> bool {
        self.kind == entry.auditable_type
            && self.id.as_ref().is_none_or(|id| *id == entry.auditable_id)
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

impl From<bilibi_authz::history::TrailSet> for RecordSet {
    fn from(set: bilibi_authz::history::TrailSet) -> Self {
        Self {
            overrides: set.overrides || set.kind == SETTINGS,
            kind: set.kind,
            title: set.title,
            name: set.name,
            id: set.id,
            filter: (!set.filter.is_empty()).then_some(set.filter),
        }
    }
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
    listed: Listed,
    display: DisplayContext,
    entries: Vec<MutationEntry>,
    names: Names,
    masks: Masks,
    import_traces: BTreeSet<String>,
    custom_labels: Vec<bilibi_grid::CustomTable>,
    more: bool,
}

impl Trail {
    /// Which record of the page's sets the change is to; empty for one record.
    fn heading(&self, entry: &MutationEntry) -> String {
        self.set(entry)
            .map(|set| set.heading(entry))
            .unwrap_or_default()
    }
    fn set(&self, entry: &MutationEntry) -> Option<&RecordSet> {
        self.listed.sets.iter().find(|set| set.holds(entry))
    }
    /// The set whose default the change replaces for the first time.
    fn overridden(&self, entry: &MutationEntry) -> Option<&RecordSet> {
        self.set(entry)
            .filter(|set| set.overrides && entry.event == "created")
    }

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
            let source = Source::mounted(
                &self.declared,
                request.operation,
                request.path,
                request.query,
            )?;
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(Panel {
                pages: self.clone(),
                id,
                source,
                title,
                field: String::new(),
                person: String::new(),
            });
            Ok(Some(state))
        })
    }
}

/// Takes `fields` out of the change; false when nothing else changed.
fn hide(entry: &mut MutationEntry, fields: &[String]) -> bool {
    let mut left = false;
    let mut hidden = false;
    for values in [&mut entry.old_values, &mut entry.new_values] {
        if let Value::Object(values) = values {
            for field in fields {
                hidden |= values.remove(field).is_some();
            }
            left |= !values.is_empty();
        }
    }
    left || !hidden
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
        let trail = self.pages.trail(db, scope, &self.source).await?;
        let listed = &trail.listed;
        let own_kinds = &listed.kinds[..listed.own];
        let changes = trail
            .entries
            .iter()
            .filter(|entry| {
                entry.event != "created"
                    || trail.overridden(entry).is_some()
                    || (listed.record.is_some() && !own_kinds.contains(&entry.auditable_type))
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
}

impl Panels {
    /// The reader's clock, the trail with the reader's withheld fields taken
    /// out, and the actors' names, on one connection given back at the end.
    async fn trail(&self, db: &Db, scope: &Scope, source: &Source) -> Result<Trail> {
        let listed = source
            .listed(db, scope, &self.settings, &self.extensions)
            .await?;
        let client = db.get().await?;
        let locale = self.locales.resolve(&**client, scope, None).await?.locale;
        let display = self.display.display(&**client, scope, None, locale).await?;
        let mut trail = match &listed.record {
            Some(record) => {
                bilibi_audit::subject_history(&**client, scope, &listed.kinds, record, TRAIL + 1)
                    .await?
            }
            None => {
                let filters: Vec<bilibi_audit::KindFilter> = listed
                    .sets
                    .iter()
                    .filter(|set| {
                        listed
                            .sets
                            .iter()
                            .filter(|other| other.kind == set.kind)
                            .all(|other| other.filter.is_some() || other.id.is_some())
                    })
                    .map(|set| bilibi_audit::KindFilter {
                        kind: set.kind.clone(),
                        id: set.id.clone(),
                        holding: Value::Object(set.filter.clone().unwrap_or_default()),
                    })
                    .collect();
                bilibi_audit::kinds_history(&**client, scope, &listed.kinds, &filters, TRAIL + 1)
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
        if !listed.hidden.is_empty() {
            let own = &listed.kinds[..listed.own];
            trail.retain_mut(|entry| {
                !own.contains(&entry.auditable_type) || hide(entry, &listed.hidden)
            });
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
            &self.directory,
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
            listed,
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
