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
//! is then the latest changes to every record under `kinds`. Such a page may
//! narrow a kind it shares with other records with a `filters` query, a JSON
//! object from a kind in `kinds` to a list of objects: a change of that kind
//! is in the trail only when its values before or after contain one of them
//! (`{"base/settings":[{"scope":"tenant"}]}`). The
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
use crate::{mutations, present};
use askama::Template;
use bilibi_audit::MutationEntry;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayPolicy;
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
const MAX_FILTERS: usize = 2048;

pub(crate) struct Panels {
    pub db: Db,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    /// Other modules' kinds that extend a record kind (`HISTORY_KINDS`).
    pub extensions: Arc<std::collections::BTreeMap<&'static str, Vec<&'static str>>>,
}

struct Panel {
    pages: Panels,
    id: String,
    kinds: Vec<String>,
    /// `None` reads every record under `kinds`.
    record: Option<String>,
    /// The kinds narrowed to the changes containing one of their filters.
    filters: Vec<(String, Value)>,
    title: String,
}

/// The `filters` query: each kind must be one of the panel's, with one or more
/// non-empty objects.
fn filters(text: &str, kinds: &[String]) -> Result<Vec<(String, Value)>> {
    if text.len() > MAX_FILTERS {
        return Err(Error::Invalid);
    }
    let Ok(Value::Object(by_kind)) = serde_json::from_str(text) else {
        return Err(Error::Invalid);
    };
    let mut filters = Vec::new();
    for (kind, alternatives) in by_kind {
        let alternatives = alternatives
            .as_array()
            .filter(|alternatives| !alternatives.is_empty() && kinds.contains(&kind))
            .ok_or(Error::Invalid)?;
        for filter in alternatives {
            if !filter.as_object().is_some_and(|fields| !fields.is_empty()) {
                return Err(Error::Invalid);
            }
            filters.push((kind.clone(), filter.clone()));
        }
    }
    Ok(filters)
}

struct Entry {
    id: i64,
    badge: BadgeKind,
    event: String,
    when: Html,
    actor: String,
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
            let filters = match request.query.get("filters") {
                Some(text) if record.is_none() => filters(text, &kinds)?,
                Some(_) => return Err(Error::Invalid),
                None => Vec::new(),
            };
            if request.path.len() != 2 + usize::from(record.is_some())
                || request.query.len()
                    > usize::from(title != "Record History")
                        + usize::from(request.query.contains_key("filters"))
            {
                return Err(Error::Invalid);
            }
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(Panel {
                pages: Panels {
                    db: self.db.clone(),
                    display: self.display.clone(),
                    locales: self.locales.clone(),
                    extensions: self.extensions.clone(),
                },
                id,
                kinds,
                record,
                filters,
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
    async fn read(&self, scope: &Scope) -> Result<String> {
        let client = self.pages.db.get().await?;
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
                bilibi_audit::kinds_history(&**client, scope, &self.kinds, &self.filters, TRAIL)
                    .await?
            }
        };
        mutations::withhold(&**client, scope, &mut trail).await?;
        let mut entries = Vec::new();
        for entry in &trail {
            let prefix = format!("{}-entry-{}", self.id, entry.id);
            let (badge, event) = event_badge(&entry.event);
            let mut actor = format!(
                "{}{}",
                present::actor_label(&entry.into()),
                present::impersonated_suffix(&entry.into())
            );
            if let Some(client) = &entry.client_identity {
                actor.push_str(&format!(" · {}: {client}", ClientIdentity::LABEL));
            }
            if let Some(report) = &entry.agent_self_report {
                actor.push_str(&format!(" · {}: {report}", SelfReport::LABEL));
            }
            entries.push(Entry {
                id: entry.id,
                badge,
                event,
                when: present::time(
                    &display,
                    &format!("{prefix}-occurred"),
                    entry.occurred_at,
                    "text-xs text-ink-muted",
                )?,
                actor,
                lines: mutations::diff_lines(
                    &display,
                    &prefix,
                    entry,
                    "text-danger-ink",
                    "text-success-ink",
                )?,
            });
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
            let html = self.read(request.scope).await?;
            Ok(LiveBody {
                html,
                ..LiveBody::default()
            })
        })
    }
}
