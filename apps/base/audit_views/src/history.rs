//! The record-history embed (`record.history`): a demoted labelled "History" disclosure a
//! record page places in its header row, opening the record's latest five
//! mutations with their field diffs.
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
//! The trigger's `aria-expanded` is the single record of open, written by the
//! shared `DisclosureDismiss` hook on every path (click toggles; Escape, a
//! click outside and focus leaving close) and kept by the patcher through the
//! wrapper's `data-live-expanded`; the panel shows while it says so. The server does not
//! track open: every click reaches it as `toggle` and every host update as a
//! refresh, and each re-reads the trail, so what the reader sees on opening is
//! the record's history as of that moment, and an open panel follows an
//! in-page edit. Values the record's owner withholds from this reader render
//! the restricted marker; capture-time redaction stays "redacted".
use crate::{diff, mutations, present};
use askama::Template;
use bilibi_audit::MutationEntry;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy};
use bilibi_locale::Locales;
use bilibi_tenancy::{ClientIdentity, Scope, SelfReport};
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageFuture,
        PageRequest,
    },
    BadgeKind, Html, DEMOTED_ACTION_CLASS,
};
use serde_json::Value;
use std::sync::Arc;

const TRAIL: i64 = 5;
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
    /// `None` reads every record under `kinds`.
    record: Option<String>,
    /// What the page's kinds hold; empty for one record.
    records: Vec<RecordSet>,
    title: String,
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

struct Entry {
    id: i64,
    /// What changed, on a panel that lists several records; empty for one.
    subject: String,
    badge: BadgeKind,
    event: String,
    when: Html,
    ai: bool,
    ai_permission: Option<&'static str>,
    actor: String,
    meta: String,
    lines: Vec<mutations::DiffLine>,
}
#[derive(Template)]
#[template(path = "history.html")]
struct History<'a> {
    id: &'a str,
    title: &'a str,
    trigger_class: &'static str,
    count: String,
    entries: Vec<Entry>,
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
                .unwrap_or_else(|| "Record History".into());
            let records = match request.query.get("records") {
                Some(text) if record.is_none() => records(text, &kinds)?,
                Some(_) => return Err(Error::Invalid),
                None => Vec::new(),
            };
            if request.path.len() != 2 + usize::from(record.is_some())
                || request.query.len()
                    > usize::from(title != "Record History")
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
                record,
                records,
                title,
            });
            Ok(Some(state))
        })
    }
}

fn history_count(entries: &[MutationEntry]) -> String {
    match entries.len() {
        0 => "No recent mutations".into(),
        1 => "1 recent mutation".into(),
        n => format!("{n} recent mutations"),
    }
}

/// The panel paints Updated neutral.
fn event_badge(event: &str) -> (BadgeKind, String) {
    match event {
        "created" => (BadgeKind::Success, "Created".into()),
        "deleted" => (BadgeKind::Danger, "Deleted".into()),
        "updated" => (BadgeKind::Neutral, "Updated".into()),
        other => (BadgeKind::Neutral, mutations::capitalize(other)),
    }
}

impl Panel {
    async fn read(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        let (display, trail, names) = self.trail(db, scope).await?;
        // After the trail's connection is back: names take their own.
        let references = diff::References::read(
            &self.pages.records,
            self.pages.settings.clone(),
            &names,
            db,
            scope,
            trail.iter(),
        )
        .await;
        let mut entries = Vec::new();
        for entry in &trail {
            entries.push(self.entry(&display, &names, &references, entry)?);
        }
        History {
            id: &self.id,
            title: &self.title,
            trigger_class: DEMOTED_ACTION_CLASS,
            count: history_count(&trail),
            entries,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    /// The reader's clock, the trail with the reader's withheld fields taken
    /// out, and the actors' names, on one connection given back at the end.
    async fn trail(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> Result<(DisplayContext, Vec<MutationEntry>, crate::names::Names)> {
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
                bilibi_audit::subject_history(&**client, scope, &self.kinds, record, TRAIL).await?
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
                bilibi_audit::kinds_history(&**client, scope, &self.kinds, &filters, TRAIL).await?
            }
        };
        crate::withhold::withhold(&**client, scope, &mut trail).await?;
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
        Ok((display, trail, names))
    }

    /// One drawn entry of the trail.
    fn entry(
        &self,
        display: &DisplayContext,
        names: &crate::names::Names,
        references: &diff::References,
        entry: &MutationEntry,
    ) -> Result<Entry> {
        let prefix = format!("{}-entry-{}", self.id, entry.id);
        let (badge, event) = event_badge(&entry.event);
        let actor_ref: present::Actor<'_> = entry.into();
        let user_label = present::actor_with_id(
            &actor_ref,
            names.user(&entry.actor_type, entry.actor_id, entry.agent_connection_id),
            entry.impersonator_id.and_then(|id| names.get(id)),
        );
        let ai_permission = crate::permission_label(entry.agent_permission.as_deref());
        let ai = present::acted_through_ai(
            entry.agent_connection_id,
            entry.agent_permission.as_deref(),
            entry.client_identity.as_deref(),
            entry.agent_self_report.as_deref(),
        );
        let actor = if ai {
            match entry.agent_connection_id {
                Some(conn_id) => format!(
                    "{} · on behalf of {user_label}",
                    present::connection_label(conn_id, names.connection(conn_id))
                ),
                None => format!("on behalf of {user_label}"),
            }
        } else {
            user_label
        };
        let mut meta_parts = Vec::new();
        if let Some(client) = &entry.client_identity {
            meta_parts.push(format!("{}: {client}", ClientIdentity::LABEL));
        }
        if let Some(report) = &entry.agent_self_report {
            meta_parts.push(format!("{}: {report}", SelfReport::LABEL));
        }
        let meta = meta_parts.join(" · ");
        Ok(Entry {
            id: entry.id,
            subject: self
                .records
                .iter()
                .find(|set| set.holds(entry))
                .map(|set| set.heading(entry))
                .unwrap_or_default(),
            badge,
            event,
            when: present::time(
                display,
                &format!("{prefix}-occurred"),
                entry.occurred_at,
                "text-xs text-ink-muted",
            )?,
            ai,
            ai_permission,
            actor,
            meta,
            lines: mutations::diff_lines(
                display,
                &prefix,
                entry,
                (&self.pages.records, references),
                "text-danger-ink",
                "text-success-ink",
            )?,
        })
    }
}

impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Event(event) => {
                    if event.get("type").and_then(Value::as_str) != Some("toggle") {
                        return Err(Error::Invalid);
                    }
                }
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
