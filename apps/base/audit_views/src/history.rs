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
mod shown;
mod source;

pub(crate) use read::{bind, RECORD_HISTORY};
use shown::Shown;
use source::Source;

use crate::{diff, extensions::Extensions, names::Names, withhold::Masks};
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
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const TRAIL: i64 = 50;
/// How many times a trail reads on past saves that show nothing.
const ROUNDS: usize = 4;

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
    entries: Vec<Shown>,
    names: Names,
    masks: Masks,
    import_traces: BTreeSet<String>,
    custom_labels: Vec<bilibi_grid::CustomTable>,
    more: bool,
}

impl Trail {
    /// Which record of the page's sets the change is to; empty for one record.
    fn heading(
        &self,
        records: &bilibi_records::Records,
        references: &diff::References,
        shown: &Shown,
    ) -> String {
        let Some((title, named)) = &shown.title else {
            return String::new();
        };
        std::iter::once(title.clone())
            .chain(named.iter().filter_map(|(field, value)| {
                references.heading(records, &shown.entry, field, value, &self.display)
            }))
            .collect::<Vec<_>>()
            .join(" · ")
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
        let count = format!(
            "{}{}",
            trail.entries.len(),
            if trail.more && !trail.entries.is_empty() {
                "+"
            } else {
                ""
            }
        );
        let records = &self.pages.records;
        let mut fields = BTreeSet::new();
        let mut people = BTreeMap::new();
        let mut matches = Vec::new();
        for shown in &trail.entries {
            let entry = &shown.entry;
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
                matches.push((shown, actor.clone()));
            }
            people.entry(actor.key).or_insert(actor.label);
        }

        // The trail's connection is back. Resolve references for matching entries only.
        let shown: Vec<&Shown> = matches.iter().map(|(shown, _)| *shown).collect();
        let references = self.pages.references(db, scope, &trail.names, &shown).await;
        let events = matches
            .into_iter()
            .map(|(shown, actor)| self.record_event(&trail, &references, shown, actor))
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
    /// The names behind the ids `shown` stores. The trail's connection is back.
    async fn references(
        &self,
        db: &mut Db,
        scope: &Scope,
        names: &Names,
        shown: &[&Shown],
    ) -> diff::References {
        let mut wanted = diff::Wanted::default();
        for row in shown {
            wanted.entry(&self.records, &row.entry);
            for (field, value) in row.title.iter().flat_map(|(_, named)| named) {
                wanted.heading(&self.records, &row.entry, field, value);
            }
        }
        diff::References::read(
            &self.records,
            self.settings.clone(),
            names,
            db,
            scope,
            wanted,
        )
        .await
    }

    /// The reader's clock, the trail with the reader's withheld fields taken
    /// out, and the actors' names, on one connection given back at the end.
    async fn trail(&self, db: &Db, scope: &Scope, source: &Source) -> Result<Trail> {
        let listed = source
            .listed(db, scope, &self.settings, &self.extensions)
            .await?;
        let client = db.get().await?;
        let locale = self.locales.resolve(&**client, scope, None).await?.locale;
        let display = self.display.display(&**client, scope, None, locale).await?;
        let parts = listed.parts();
        let mut shown = Vec::new();
        let mut before = None;
        let mut more = false;
        // Saves that show this reader nothing do not use up the limit.
        for _ in 0..ROUNDS {
            let read = bilibi_audit::trail(&**client, scope, &parts, before, TRAIL + 1).await?;
            before = read.last().map(|entry| (entry.occurred_at, entry.id));
            more = read.len() > TRAIL as usize;
            shown.extend(read.into_iter().filter_map(|entry| listed.shown(entry)));
            if !more || shown.len() > TRAIL as usize {
                break;
            }
        }
        more |= shown.len() > TRAIL as usize;
        // A save the limit cuts in two is left out rather than shown in part.
        let cut = shown.split_off(shown.len().min(TRAIL as usize));
        if let Some(next) = cut.first() {
            let whole = shown
                .iter()
                .rposition(|row| !entry::same_save(&row.entry, &next.entry));
            if let Some(last) = whole {
                shown.truncate(last + 1);
            }
        }
        let masks = crate::withhold::withhold(
            &**client,
            scope,
            shown.iter_mut().map(|row| &mut row.entry).collect(),
        )
        .await?;
        let shown = listed.by_save(shown);
        let trail: Vec<&MutationEntry> = shown.iter().map(|row| &row.entry).collect();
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
        let extra_users =
            crate::subjects::referenced_user_ids(&self.records, trail.iter().copied())
                .into_iter()
                .chain(shown.iter().flat_map(|row| {
                    let named = row.title.iter().flat_map(|(_, named)| named);
                    named.flat_map(|(field, value)| {
                        diff::user_ids_in(&self.records, &row.entry, field, value)
                    })
                }))
                .collect::<Vec<_>>();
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
            display,
            entries: shown,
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
