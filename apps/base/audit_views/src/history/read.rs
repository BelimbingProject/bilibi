//! `base.audit_views.record.history`: the History of a page for AI
//! connections. It takes the page's address, finds the declaration that page's
//! own History uses and asks it the same question, so an AI reads what the
//! person sees there and no more.
use super::{entry, Panels, Source, TRAIL};
use crate::diff::{self, DiffValue};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Handler, Operation, OperationFuture, ReadHandler,
};
use bilibi_authz::history::{PageHistory, Shows};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{Access, Method, Route, ROUTES},
    Catalog, RegistryError,
};
use bilibi_tenancy::{PartyProofs, Scope};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

const KEY: &str = "base.audit_views.record.history";

struct Bound {
    panels: Panels,
    parties: Arc<PartyProofs>,
    /// Every staff page.
    routes: Vec<&'static Route>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();

pub(crate) fn bind(
    catalog: &Catalog,
    panels: Panels,
    parties: Arc<PartyProofs>,
) -> bilibi_module_registry::Result<()> {
    let mut routes = Vec::new();
    for entry in catalog.entries::<Route>(ROUTES)? {
        let route = entry.get::<Route>()?;
        if route.method == Method::Get && !matches!(route.access.base(), Access::Portal(_)) {
            routes.push(route);
        }
    }
    BOUND
        .set(Bound {
            panels,
            parties,
            routes,
        })
        .map_err(|_| RegistryError::Service("duplicate record history binding".into()))
}

/// The route parameters of `path` when `pattern` serves it.
fn matched(pattern: &str, path: &str) -> Option<HashMap<String, String>> {
    let (pattern, path): (Vec<_>, Vec<_>) =
        (pattern.split('/').collect(), path.split('/').collect());
    if pattern.len() != path.len() {
        return None;
    }
    let mut params = HashMap::new();
    for (pattern, value) in pattern.into_iter().zip(path) {
        match pattern
            .strip_prefix('{')
            .and_then(|name| name.strip_suffix('}'))
        {
            Some(name) if !value.is_empty() => {
                params.insert(name.to_owned(), value.to_owned());
            }
            None if pattern == value => {}
            _ => return None,
        }
    }
    Some(params)
}

impl Bound {
    /// The declared page at `address`, its route and what its History reads.
    fn page(&self, address: &str) -> Option<(&'static Route, Source)> {
        let (path, query) = address.split_once('?').unwrap_or((address, ""));
        let (route, params) = self
            .routes
            .iter()
            .filter_map(|route| Some((*route, matched(route.path, path)?)))
            .min_by_key(|(_, params)| params.len())?;
        let page = *self
            .panels
            .declared
            .get(&(route.service, route.operation))
            .filter(|page| page.is_shown())?;
        let query = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        Some((
            route,
            Source::Page {
                page,
                address: page.address(&params, &query),
            },
        ))
    }

    /// Whether the page itself opens for this reader. The audit permission
    /// lists every change in the workspace, so it needs no page.
    async fn opens(
        &self,
        db: &Db,
        scope: &Scope,
        route: &Route,
        page: &PageHistory,
    ) -> Result<bool> {
        if bilibi_authz::history::holds_any(db, scope, &[crate::LIST]).await? {
            return Ok(true);
        }
        let single;
        let keys: &[&str] = match route.access {
            Access::SignedIn => return Ok(true),
            Access::AnyOf(keys) => keys,
            Access::Capability(key) => {
                single = [key];
                &single
            }
            // An owner that works its trail out for the reader also says who
            // the page is for: a company's manager on the settings page.
            Access::OperatorCapability(_) if matches!(page.shows, Shows::Owner { .. }) => {
                return Ok(true)
            }
            Access::OperatorCapability(key) => {
                let client = db.get().await?;
                return match bilibi_tenancy::prove_operator(&**client, scope).await {
                    Ok(_) => bilibi_authz::holds(&**client, scope, key).await,
                    Err(Error::Forbidden | Error::Unauthorized) => Ok(false),
                    Err(error) => Err(error),
                };
            }
            Access::Operator | Access::Owner | Access::Portal(_) | Access::StepUp { .. } => {
                return Ok(false)
            }
        };
        if bilibi_authz::history::holds_any(db, scope, keys).await? {
            return Ok(true);
        }
        let client = db.get().await?;
        Ok(!self
            .parties
            .work_organisations(&**client, scope, keys)
            .await?
            .is_empty())
    }

    async fn read(
        &self,
        db: &mut Db,
        scope: &Scope,
        route: &Route,
        source: &Source,
    ) -> Result<Value> {
        if let Source::Page { page, .. } = source {
            if !self.opens(db, scope, route, page).await? {
                return Err(Error::Forbidden);
            }
        }
        let panels = &self.panels;
        let trail = panels.trail(db, scope, source).await?;
        let shown: Vec<&super::Shown> = trail.entries.iter().collect();
        let references = panels.references(db, scope, &trail.names, &shown).await;
        let changes = trail
            .entries
            .iter()
            .map(|shown| {
                let entry = &shown.entry;
                let at =
                    jiff::Timestamp::try_from(entry.occurred_at).map_err(|_| Error::Internal)?;
                let fields: Vec<Value> = diff::rows(entry)
                    .into_iter()
                    .map(|mut row| {
                        references.apply(&panels.records, entry, &mut row, None);
                        let field = trail.field_label(&panels.records, entry, &row.field);
                        if row.withheld {
                            json!({"field": field, "restricted": true})
                        } else if row.sensitive {
                            json!({"field": field, "redacted": true})
                        } else {
                            json!({"field": field, "from": plain(&row.old), "to": plain(&row.new)})
                        }
                    })
                    .collect();
                Ok(json!({
                    "at": at.to_string(),
                    "event": entry.event,
                    "by": entry::Actor::new(entry, &trail).label,
                    "record": trail.heading(&panels.records, &references, shown),
                    "fields": fields,
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"changes": changes, "more": trail.more}))
    }
}

fn plain(value: &DiffValue) -> Value {
    match value {
        DiffValue::Absent => Value::Null,
        DiffValue::Instant(at) => json!(at.to_string()),
        DiffValue::Date(date) => json!(date.to_string()),
        DiffValue::Text(text) => json!(text),
    }
}

struct Read;
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = BOUND.get().ok_or(Error::Internal)?;
            let address = input["page"].as_str().unwrap_or_default();
            let Some((route, source)) = bound.page(address) else {
                return Err(bilibi_agent_api::invalid(
                    "page",
                    "is not a page with a history. Use the path of the record's own page, such as /companies/5.",
                ));
            };
            let value = bound.read(db, scope, route, &source).await?;
            Ok(Output::Data(Data::Json(value)))
        })
    }
}

fn input() -> Value {
    json!({"type":"object","required":["page"],"properties":{
        "page":{"type":"string","maxLength":2048,"description":"The path of the page in Bilibi, such as /companies/5. Reads return it as path; leave out the host."}
    }})
}
fn output() -> Value {
    json!({"type":"object","description":format!("changes, newest first, at most {TRAIL}: each {{at (UTC), event, by, record (which record, on a page that edits several), fields: [{{field, from, to}}]}}; a field you may not see is {{field, restricted: true}}. more: older changes exist.")})
}

pub(crate) const RECORD_HISTORY: Operation = Operation {
    key: KEY,
    title: "Read the history of a page",
    summary: "The latest changes to the record or settings a page edits: who changed what, from what, to what. Open to you when you may edit there or may read the audit log.",
    keywords: &["history", "changes", "who changed", "audit", "previous value"],
    capability: bilibi_agent_api::SIGNED_IN,
    input,
    output,
    handler: Handler::Read(&Read),
    channels: Channels::Every,
    step_up: &[],
};
