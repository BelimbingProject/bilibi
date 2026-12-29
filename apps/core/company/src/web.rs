//! Company owns its page state, Grid arrangement and all business events:
//! the list/create/detail pages here, the two reference catalogs in
//! `reference_types`, a company's departments in `departments` and the
//! relationship-role catalog, relationship page and panel in `relationships`
//! the platform-operator setup page in `setup` and the two dashboard entries
//! in `dashboard`.
mod create;
mod dashboard;
mod departments;
mod detail;
mod detail_facts;
mod detail_tabs;
mod flash;
mod reference_types;
pub(super) mod relationships;
mod setup;
mod views;
use crate::{lifecycle::Operation, list_fields::SearchFields, FieldError, Params};
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_grid::{PageColumns, PageViews};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::*, CommitStates, CommitStatus, Filter, ListColumns, ListSpec, ListState, SortDir,
    StatusKind,
};
pub(crate) use flash::{admin_denied, Flash};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};
pub(crate) use views::{allowed, render};

pub struct Pages {
    pub company: Arc<crate::CompanyService>,
    pub views: Arc<PageViews>,
    pub datetime: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub picklists: Arc<bilibi_picklists::PickLists>,
    /// Where a company may be dropped or added to (issue 265).
    pub records: Arc<bilibi_records::Records>,
    pub contracts: Arc<PageContracts>,
    pub facts: Arc<bilibi_ports::Ports>,
    pub record_panels: Vec<RecordPanel>,
}
/// A panel another module contributes for a company record (Address's
/// `company.addresses`), discovered so Company imports none of them.
#[derive(Clone)]
pub struct RecordPanel {
    anchor: String,
    slot: &'static str,
    embed: &'static str,
    access: bilibi_module_registry::contributions::Access,
}
/// Embeds whose context is `Record { kind: "core/company" }`. The host
/// reauthorizes each on mount, event and refresh; this only decides whether
/// to place its anchor.
pub fn record_panels() -> bilibi_module_registry::Result<Vec<RecordPanel>> {
    use bilibi_module_registry::contributions::{Embed, EmbedContext, EMBEDS};
    let mut panels = Vec::new();
    for entry in inventory::iter::<bilibi_module_registry::Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == EMBEDS)
    {
        let embed = entry.get::<Embed>()?;
        if matches!(
            embed.context,
            EmbedContext::Record {
                kind: "core/company"
            }
        ) {
            panels.push(RecordPanel {
                anchor: format!("company-panel-{}", entry.id.replace(['.', '/'], "-")),
                slot: embed.slot,
                embed: entry.id,
                access: embed.access,
            });
        }
    }
    panels.sort_by(|a, b| a.embed.cmp(b.embed));
    Ok(panels)
}
fn record_id(request: &PageRequest<'_, Scope>) -> Result<i64> {
    request
        .path
        .get("id")
        .and_then(|v| v.parse().ok())
        .filter(|id: &i64| *id > 0)
        .ok_or(Error::NotFound)
}
impl Pages {
    /// The state of a page other than list/create/detail, by operation.
    fn other(
        &self,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Option<Box<dyn LiveState<Scope, Error>>>> {
        Ok(Some(match request.operation {
            "legal_entity_types" => Box::new(reference_types::ReferenceTypes::new(
                self.contracts.clone(),
                self.views.clone(),
                &reference_types::LEGAL_ENTITY_TYPES,
                request.query,
            )?),
            "department_types" => Box::new(reference_types::ReferenceTypes::new(
                self.contracts.clone(),
                self.views.clone(),
                &reference_types::DEPARTMENT_TYPES,
                request.query,
            )?),
            "platform_operator_setup" => Box::new(setup::Setup::new(self.contracts.clone())),
            "dashboard_companies" => Box::new(dashboard::Stats::new(request)?),
            "dashboard_company" => Box::new(dashboard::CurrentCompany::new(request)?),
            "departments" => Box::new(departments::Departments::new(
                self.contracts.clone(),
                self.views.clone(),
                record_id(request)?,
            )?),
            _ => return Ok(None),
        }))
    }
    async fn state(&self, db: &Db, request: &PageRequest<'_, Scope>) -> Result<CompanyPage> {
        let scope = request.scope.ok_or(Error::Unauthorized)?;
        let id = match request.operation {
            "list" | "create" => None,
            "detail" => Some(record_id(request)?),
            _ => return Err(Error::NotFound),
        };
        let client = db.get().await?;
        let masked = list_masked(client, scope).await?;
        let custom = crate::field_contributions::custom_fields()?
            .active(
                &**client,
                scope,
                crate::field_contributions::CUSTOM_RECORD_TYPE,
            )
            .await?;
        let custom_sorts: Vec<String> = custom
            .iter()
            .take(crate::list_fields::MAX_CUSTOM_COLUMNS)
            .filter(|field| crate::list_fields::custom_sortable(field.kind))
            .map(|field| crate::list_fields::custom_id(&field.key))
            .collect();
        let mut columns = views::columns(self.views.clone(), &masked, &custom)?;
        columns.from_params(db, scope, request.query).await?;
        let parent_chosen = request
            .query
            .get("parent_id")
            .filter(|_| request.operation == "create")
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .map(|parent_id| (parent_id, String::new()));
        Ok(CompanyPage {
            company: self.company.clone(),
            contracts: self.contracts.clone(),
            facts: self.facts.clone(),
            datetime: self.datetime.clone(),
            locales: self.locales.clone(),
            picklists: self.picklists.clone(),
            records: self.records.clone(),
            operation: request.operation,
            id,
            tab: detail::parse_tab(request.query),
            params: list_state(request.query, &custom_sorts)?,
            custom_sorts,
            field_filters: filter_drafts(request.query),
            filter_notice: filter_notice(request.query),
            columns,
            framed: request.framed,
            statuses: CommitStates::default(),
            views: self.views.clone(),
            masked: masked.clone(),
            // columns: detail_tabs::DEPARTMENTS
            departments_columns: KeptColumns::later(
                self.views.clone(),
                "core-company-record-departments",
                ListColumns::mount("company-departments-table", views::department_builtins())
                    .map_err(|_| Error::Internal)?,
                &HashMap::new(),
            ),
            // columns: detail_tabs::SUBSIDIARIES
            children_columns: KeptColumns::later(
                self.views.clone(),
                "core-company-subsidiaries",
                ListColumns::mount("company-subsidiaries", views::children_builtins())
                    .map_err(|_| Error::Internal)?,
                &HashMap::new(),
            ),
            form: HashMap::from([("status".into(), "active".into())]),
            code_edited: false,
            errors: Vec::new(),
            duplicate_candidates: Vec::new(),
            duplicate_review_revision: 0,
            duplicate_review_input: None,
            // columns: create::DUPLICATES
            duplicate_columns: KeptColumns::later(
                self.views.clone(),
                "core-company-duplicates",
                ListColumns::mount("company-duplicates", create::duplicate_builtins())
                    .map_err(|_| Error::Internal)?,
                &HashMap::new(),
            ),
            duplicate_reason: String::new(),
            confirming_duplicate: false,
            duplicate_likely: false,
            pending: None,
            pending_activity: None,
            history: false,
            record_panels: self.record_panels.clone(),
            mounted_panels: Vec::new(),
            notice: None,
            live_notice: None,
            landing: Flash::default(),
            parent_query: String::new(),
            parent_hits: Vec::new(),
            parent_chosen,
            parent_changing: false,
            zone_query: String::new(),
            zone_changing: false,
            custom_pickers: views::CustomPickers::default(),
        })
    }
}
impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "platform_operator_setup" => setup::DESCRIPTION,
            _ => return None,
        })
    }
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "list" | "create" => &[
                "add company",
                "new company",
                "create company",
                "organisation",
            ],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "create" => "Create company",
            "detail" => "Company",
            "legal_entity_types" => "Legal entity types",
            "department_types" => "Department types",
            "departments" => "Departments",
            "platform_operator_setup" => "Set up platform operator",
            _ => "Companies",
        })
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if let Some(mut other) = self.other(&request)? {
                let scope = request.scope.ok_or(Error::Unauthorized)?;
                let body = other
                    .update(LiveRequest {
                        db: request.db,
                        scope,
                        credential: "",
                        input: LiveInput::Refresh,
                    })
                    .await?;
                return Ok(PageBody {
                    html: body.html,
                    live: true,
                    title: None,
                });
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = self.state(request.db, &request).await?;
            let body = state.draw(request.db, scope).await?;
            // The detail page is titled by the company it shows, using its trading name.
            let title = if request.operation == "detail" {
                let client = request.db.get().await?;
                let (company, _) = crate::detail(&**client, scope, record_id(&request)?).await?;
                Some(company.trading_name())
            } else {
                None
            };
            Ok(PageBody {
                html: body.html,
                live: true,
                title,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if let Some(other) = self.other(&request)? {
                return Ok(Some(other));
            }
            Ok(Some(Box::new(self.state(request.db, &request).await?)
                as Box<dyn LiveState<Scope, Error>>))
        })
    }
}

static LIST_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    let mut spec = ListSpec {
        sortable: BTreeMap::from([
            ("name".into(), SortDir::Asc),
            ("status".into(), SortDir::Asc),
            ("jurisdiction".into(), SortDir::Asc),
            ("created_at".into(), SortDir::Asc),
        ]),
        default_sort: Some("name".into()),
        page_size_param: "per_page".into(),
        page_size_aliases: vec!["size".into(), "perPage".into()],
        invalid_page_size: bilibi_ui::list_state::InvalidPageSize::Default,
        param_names: bilibi_ui::list_state::ParamNames {
            sort_by: "sort".into(),
            sort_dir: "dir".into(),
            ..Default::default()
        },
        filters: BTreeMap::from([
            (
                "status".into(),
                Filter::one_of(&["", "active", "suspended", "pending", "archived"], ""),
            ),
            ("own".into(), Filter::one_of(&["", "own", "other"], "")),
            ("relationship".into(), Filter::string("")),
        ]),
        omit_defaults: true,
        ..ListSpec::default()
    };
    if let Ok(fields) = crate::field_contributions::definitions() {
        for (_, field) in fields {
            spec.sortable.insert(field.id.into(), SortDir::Asc);
        }
    }
    spec.shared().expect("company list specification")
});
/// The list's state. A tenant's custom fields sort under their own `cf_<key>`
/// names, which differ per tenant, so the specification is the static one plus
/// the keys this tenant currently has.
fn list_state(values: &HashMap<String, String>, custom_sorts: &[String]) -> Result<ListState> {
    let mut values = values.clone();
    if !values.contains_key("search") {
        if let Some(q) = values.get("q").cloned() {
            values.insert("search".into(), q);
        }
    }
    if !values.contains_key("status") {
        if let Some(status) = values.get("status_filter").cloned() {
            values.insert("status".into(), status);
        }
    }
    let spec = if custom_sorts.is_empty() {
        LIST_SPEC.clone()
    } else {
        let mut spec = (**LIST_SPEC).clone();
        for id in custom_sorts {
            spec.sortable.insert(id.clone(), SortDir::Asc);
        }
        spec.shared().map_err(|_| Error::Internal)?
    };
    ListState::parse(&values, spec).map_err(|_| Error::Internal)
}
/// The several-choices fields a form posted (`cf_<key>[]`, one value per
/// tick), each kept as its codes joined by commas (a code never holds one).
fn ticked(payload: &Value, previous: &HashMap<String, String>) -> Vec<(String, String)> {
    payload
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.starts_with("cf_") && key.ends_with("[]"))
        .filter_map(|(key, value)| {
            let codes: Vec<&str> = value
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .filter(|code| !code.is_empty())
                .collect();
            let held: Vec<&str> = previous
                .get(key)
                .map_or("", String::as_str)
                .split(',')
                .filter(|code| !code.is_empty())
                .collect();
            let ordered = if codes.len() > bilibi_picklists::VALUES_MAX {
                codes
            } else {
                held.iter()
                    .filter(|code| codes.contains(code))
                    .chain(codes.iter().filter(|code| !held.contains(code)))
                    .copied()
                    .collect()
            };
            Some((key.clone(), ordered.join(",")))
        })
        .collect()
}
fn bounded_filter(value: &str, max: usize) -> String {
    let mut end = value.len().min(max);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}
fn parse_filters(values: &HashMap<String, String>) -> Option<Vec<crate::FieldFilter>> {
    let Some(raw) = values.get("field_filters") else {
        return Some(Vec::new());
    };
    if raw.len() > crate::list_fields::MAX_FILTER_BYTES {
        return None;
    }
    let filters: Vec<crate::FieldFilter> = serde_json::from_str(raw).ok()?;
    if filters.len() > crate::list_fields::MAX_FILTERS
        || filters.iter().any(|f| {
            f.field.len() > 160
                || f.operator.len() > 20
                || f.value.len() > crate::list_fields::MAX_FILTER_DRAFT_BYTES
        })
    {
        return None;
    }
    Some(filters)
}
fn filter_drafts(values: &HashMap<String, String>) -> Vec<crate::FieldFilter> {
    parse_filters(values).unwrap_or_default()
}
fn filter_notice(values: &HashMap<String, String>) -> String {
    if parse_filters(values).is_none() {
        "The filter link is invalid or exceeds the supported limit. Re-enter the filters.".into()
    } else {
        String::new()
    }
}
fn query_params(state: &ListState) -> Params {
    Params {
        page: state.page as i64,
        size: state.page_size as i64,
        sort: state.sort_by.clone().unwrap_or_else(|| "name".into()),
        dir: state.sort_dir.unwrap_or_default().key().into(),
        q: state.search.clone(),
        status: state.filters.get("status").cloned().unwrap_or_default(),
        own: match state.filters.get("own").map(String::as_str) {
            Some("own") => Some(true),
            Some("other") => Some(false),
            _ => None,
        },
        relationship: state
            .filters
            .get("relationship")
            .cloned()
            .unwrap_or_default(),
        field_filters: Vec::new(),
    }
}
struct Pending {
    operation: Operation,
    version: i64,
    reason: String,
    error: String,
}
struct CompanyPage {
    /// The `cf_<key>` names the list may sort by, as of the last read.
    custom_sorts: Vec<String>,
    company: Arc<crate::CompanyService>,
    contracts: Arc<PageContracts>,
    facts: Arc<bilibi_ports::Ports>,
    datetime: Arc<bilibi_datetime::DisplayPolicy>,
    locales: Arc<bilibi_locale::Locales>,
    picklists: Arc<bilibi_picklists::PickLists>,
    records: Arc<bilibi_records::Records>,
    operation: &'static str,
    id: Option<i64>,
    tab: String,
    params: ListState,
    field_filters: Vec<crate::FieldFilter>,
    filter_notice: String,
    columns: PageColumns,
    framed: bool,
    statuses: CommitStates,
    views: Arc<PageViews>,
    masked: std::collections::HashSet<String>,
    /// The detail page's Departments table arrangement.
    departments_columns: KeptColumns,
    /// The independent `children_grid` of the detail page.
    children_columns: KeptColumns,
    form: HashMap<String, String>,
    code_edited: bool,
    errors: Vec<FieldError>,
    duplicate_candidates: Vec<crate::DuplicateCandidate>,
    duplicate_review_revision: u64,
    duplicate_review_input: Option<Value>,
    duplicate_columns: KeptColumns,
    duplicate_reason: String,
    confirming_duplicate: bool,
    duplicate_likely: bool,
    pending: Option<Pending>,
    pending_activity: Option<(String, i64)>,
    history: bool,
    record_panels: Vec<RecordPanel>,
    mounted_panels: Vec<PanelSpec>,
    notice: Option<(StatusKind, String)>,
    live_notice: Option<(StatusKind, String)>,
    /// What the page a create redirects to shows.
    landing: Flash,
    /// The parent picker: the typed search, its hits, the create form's
    /// chosen parent, and whether the record page is changing its parent.
    parent_query: String,
    parent_hits: Vec<bilibi_records::Hit>,
    parent_chosen: Option<(i64, String)>,
    parent_changing: bool,
    /// The time zone fact's typed search and whether its picker is open.
    zone_query: String,
    zone_changing: bool,
    /// The record fields' pickers, keyed by `cf_<key>`.
    custom_pickers: views::CustomPickers,
}
impl CompanyPage {
    fn close_zone_picker(&mut self) {
        self.zone_changing = false;
        self.zone_query.clear();
    }
    fn close_parent_picker(&mut self) {
        self.parent_changing = false;
        self.parent_query.clear();
        self.parent_hits.clear();
    }
    fn set_status(&mut self, field: impl Into<String>, status: CommitStatus) {
        self.statuses = CommitStates::default();
        self.statuses.put(field, status);
    }
    fn refusal_from_errors(
        label: &str,
        submitted: &str,
        errors: BTreeMap<String, Vec<String>>,
    ) -> CommitStatus {
        let reasons: Vec<String> = errors.into_values().flatten().collect();
        let refs: Vec<&str> = reasons.iter().map(String::as_str).collect();
        CommitStatus::refusal(label, submitted, &refs)
    }
    fn fact_label(field: &str) -> String {
        if let Some(def) = fields::ALL.iter().find(|f| f.id == field) {
            return def.label.to_owned();
        }
        if field == "revenue" {
            return "Revenue".into();
        }
        crate::field_contributions::field(field)
            .ok()
            .flatten()
            .map(|(_, def)| def.label.to_owned())
            .unwrap_or_else(|| field.replace('_', " "))
    }
    fn field_commit_status(
        &mut self,
        label: &str,
        submitted: &str,
        result: bilibi_agent_api::Result<Value>,
    ) -> Result<CommitStatus> {
        Ok(match result {
            Ok(_) => CommitStatus::Saved,
            Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                return Err(Error::Unauthorized);
            }
            Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden | Error::NotFound),
            ) => self.set_edit_denied(),
            Err(bilibi_agent_api::Error::Backend(Error::Conflict | Error::Stale { .. })) => {
                CommitStatus::stale(bilibi_ui::stale_record())
            }
            Err(bilibi_agent_api::Error::InvalidInput(errors)) => {
                Self::refusal_from_errors(label, submitted, errors)
            }
            Err(bilibi_agent_api::Error::Backend(Error::Invalid)) => CommitStatus::refusal(
                label,
                submitted,
                &["is not valid; check its format, length and references"],
            ),
            Err(_) => CommitStatus::failure(),
        })
    }
    fn reconcile_custom(&mut self, definitions: &[bilibi_custom_fields::Definition]) {
        let active: std::collections::BTreeSet<String> = definitions
            .iter()
            .map(|d| format!("cf_{}", d.key))
            .collect();
        self.form.retain(|name, _| {
            let field = name
                .strip_prefix("custom_reference[")
                .or_else(|| name.strip_prefix("custom_reference_search["))
                .and_then(|field| field.strip_suffix(']'))
                .unwrap_or(name);
            !field.starts_with("cf_") || active.contains(field.strip_suffix("[]").unwrap_or(field))
        });
        self.custom_pickers
            .chosen
            .retain(|name, _| active.contains(name));
        self.custom_pickers
            .queries
            .retain(|name, _| active.contains(name));
        self.custom_pickers
            .hits
            .retain(|name, _| active.contains(name));
        self.errors.retain(|error| {
            !error.field.starts_with("cf_") || active.contains(error.field.as_ref())
        });
    }

    /// Companies whose name contains `query`, without this company itself.
    /// On the detail page, an open empty picker shows the first 20 active
    /// companies so the dropdown opens immediately like Jurisdiction.
    async fn search_parents(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        self.parent_hits = if self.parent_query.trim().is_empty() {
            if self.operation == "detail" && self.parent_changing {
                let references = {
                    let client = db.get().await?;
                    client
                        .query(
                            "SELECT id FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL AND status <> 'archived' AND ($2::bigint IS NULL OR id <> $2) ORDER BY name, id LIMIT 20",
                            &[&scope.tenant(), &self.id],
                        )
                        .await?
                        .into_iter()
                        .map(|row| {
                            let id: i64 = row.get(0);
                            bilibi_records::Reference::new("company", id.to_string())
                        })
                        .collect::<Vec<_>>()
                };
                self.records
                    .resolve(db, scope, &references)
                    .await?
                    .into_iter()
                    .filter_map(|record| {
                        Some(bilibi_records::Hit {
                            kind: "company".into(),
                            id: record.id,
                            label: record.label?,
                            path: record.path,
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            let own = self.id.map(|id| id.to_string());
            let mut hits = self
                .records
                .search(db, scope, &["company"], &self.parent_query)
                .await?;
            hits.retain(|hit| hit.kind == "company" && Some(&hit.id) != own.as_ref());
            hits
        };
        Ok(())
    }
    fn parent_picker(&self) -> views::ParentPicker<'_> {
        views::ParentPicker {
            query: &self.parent_query,
            hits: self.records.picker_hits(&self.parent_hits),
            chosen: self
                .parent_chosen
                .as_ref()
                .map(|(id, label)| (*id, label.as_str())),
            changing: self.parent_changing,
        }
    }
    /// The record page saves a new parent (or none) through the same owner
    /// path as every inline fact, at the company's current version.
    async fn save_parent(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &'static str,
        parent: Option<i64>,
    ) -> Result<()> {
        let id = self.id.ok_or(Error::Invalid)?;
        let version = self.current_version(db, scope).await?;
        let call = Call {
            scope,
            credential,
            service: "core/company.pages",
            event,
            contract: "core.company.company.change_parent",
        };
        let input = serde_json::json!({
            "company_id": id,
            "version": version,
            "parent_id": parent,
        });
        let status = match self.contracts.submit(db, &call, input).await {
            Ok(_) => CommitStatus::Saved,
            Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                return Err(Error::Unauthorized);
            }
            Err(bilibi_agent_api::Error::Forbidden) => CommitStatus::Error(
                "You may not set that parent, or this company is archived.".into(),
            ),
            Err(bilibi_agent_api::Error::Backend(Error::Conflict | Error::Stale { .. })) => {
                CommitStatus::Error(bilibi_ui::stale_record().into())
            }
            Err(bilibi_agent_api::Error::InvalidInput(errors)) => {
                Self::refusal_from_errors("Parent company", "", errors)
            }
            Err(_) => CommitStatus::failure(),
        };
        self.close_parent_picker();
        self.set_status("parent_id", status);
        Ok(())
    }
    /// The record page's company at its current version: a picker's pick or
    /// clear saves at once, so it starts from what is stored now.
    async fn current_version(&self, db: &Db, scope: &Scope) -> Result<i64> {
        let id = self.id.ok_or(Error::Invalid)?;
        let client = db.get().await?;
        Ok(client
            .query_one(
                "SELECT version FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                &[&scope.tenant(), &id],
            )
            .await?
            .get(0))
    }
    /// The tenant's active custom field `key`, if it is one.
    async fn custom_definition(
        &self,
        db: &Db,
        scope: &Scope,
        key: &str,
    ) -> Result<Option<bilibi_custom_fields::Definition>> {
        let client = db.get().await?;
        Ok(crate::field_contributions::custom_fields()?
            .active(
                &**client,
                scope,
                crate::field_contributions::CUSTOM_RECORD_TYPE,
            )
            .await?
            .into_iter()
            .find(|definition| definition.key == key))
    }
    async fn read_reference_queries(
        &mut self,
        db: &Db,
        scope: &Scope,
        value: &Value,
    ) -> Result<()> {
        let definitions = {
            let client = db.get().await?;
            crate::field_contributions::custom_fields()?
                .active(
                    &**client,
                    scope,
                    crate::field_contributions::CUSTOM_RECORD_TYPE,
                )
                .await?
        };
        for definition in definitions
            .iter()
            .filter(|definition| definition.kind == bilibi_custom_fields::Kind::Reference)
        {
            let name = format!("cf_{}", definition.key);
            let Some(query) = value
                .get(format!("custom_reference_search[{name}]"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let query: String = query.chars().take(100).collect();
            self.custom_pickers.queries.insert(name.to_owned(), query);
        }
        Ok(())
    }
    /// A record field's hit was chosen: the record page saves it at once
    /// through the update contract; the create form keeps it for the write.
    async fn pick_reference(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        name: &str,
        raised: &str,
    ) -> Result<()> {
        let key = name.strip_prefix("cf_").ok_or(Error::Invalid)?;
        let definition = self
            .custom_definition(db, scope, key)
            .await?
            .filter(|definition| definition.kind == bilibi_custom_fields::Kind::Reference)
            .ok_or(Error::Invalid)?;
        let id = bilibi_custom_fields::picked(&definition, raised).ok_or(Error::Invalid)?;
        self.custom_pickers.queries.remove(name);
        self.custom_pickers.hits.remove(name);
        if self.operation == "detail" {
            let version = self.current_version(db, scope).await?;
            return self
                .save_custom(
                    db,
                    scope,
                    credential,
                    name,
                    &definition.label,
                    &id,
                    serde_json::json!({"key": key, "value": id}),
                    version,
                )
                .await;
        }
        let target = definition.target.as_deref().ok_or(Error::Internal)?;
        match self
            .records
            .resolve(db, scope, &[bilibi_records::Reference::new(target, id)])
            .await?
            .into_iter()
            .next()
        {
            Some(chosen) => {
                self.custom_pickers.chosen.insert(name.to_owned(), chosen);
            }
            None => {
                self.custom_pickers.chosen.remove(name);
                self.form.remove(name);
            }
        }
        self.errors.retain(|error| error.field != name);
        Ok(())
    }
    /// Saves one custom field pair through `core.company.update`, the same
    /// contract, capability, version check and audit as every custom fact.
    /// A refusal stays on the fact (`name`), never as a fatal error.
    async fn save_custom(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        name: &str,
        label: &str,
        submitted: &str,
        pair: Value,
        version: i64,
    ) -> Result<()> {
        let id = self.id.ok_or(Error::Invalid)?;
        let input = serde_json::json!({
            "company_id": id,
            "version": version,
            "fields": {"custom": [pair]},
        });
        let result = self
            .contracts
            .submit(
                db,
                &Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: "save_custom_field",
                    contract: "core.company.update",
                },
                input,
            )
            .await;
        let status = self.field_commit_status(label, submitted, result)?;
        self.set_status(name, status);
        Ok(())
    }
    fn query(&self) -> HashMap<String, String> {
        let mut values = self.params.to_params();
        values.extend(self.columns.params());
        if !self.field_filters.is_empty() {
            values.insert(
                "field_filters".into(),
                serde_json::to_string(&self.field_filters).unwrap_or_default(),
            );
        }
        values
    }
    async fn draw(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.refresh_views(db, scope).await?;
        if self.operation != "list" {
            self.departments_columns.ready(db, scope).await?;
            self.children_columns.ready(db, scope).await?;
            self.duplicate_columns.ready(db, scope).await?;
            let definitions = {
                let client = db.get().await?;
                crate::field_contributions::custom_fields()?
                    .active(
                        &**client,
                        scope,
                        crate::field_contributions::CUSTOM_RECORD_TYPE,
                    )
                    .await?
            };
            if self.operation == "create" {
                self.reconcile_custom(&definitions);
            }
            self.custom_pickers.hits.clear();
            for definition in definitions
                .iter()
                .filter(|d| d.kind == bilibi_custom_fields::Kind::Reference)
            {
                let name = format!("cf_{}", definition.key);
                if let Some(query) = self
                    .custom_pickers
                    .queries
                    .get(&name)
                    .filter(|q| !q.trim().is_empty())
                {
                    let hits = crate::field_contributions::custom_fields()?
                        .reference_hits(db, scope, definition, query)
                        .await?;
                    self.custom_pickers.hits.insert(name, hits);
                }
            }
            self.search_parents(db, scope).await?;
        }
        let mut chosen: Vec<_> = self.custom_pickers.chosen.values_mut().collect();
        for chunk in chosen.chunks_mut(100) {
            let references: Vec<_> = chunk.iter().map(|held| held.reference.clone()).collect();
            let current = self.records.resolve(db, scope, &references).await?;
            for (held, resolved) in chunk.iter_mut().zip(current) {
                **held = resolved;
            }
        }
        if let Some((id, label)) = self.parent_chosen.clone() {
            let current = self
                .records
                .resolve(
                    db,
                    scope,
                    &[bilibi_records::Reference::new("company", id.to_string())],
                )
                .await?;
            match current.into_iter().next().and_then(|r| r.label) {
                Some(resolved) => self.parent_chosen = Some((id, resolved)),
                None if label.is_empty() => self.parent_chosen = None,
                None => self.parent_chosen = Some((id, "Restricted".into())),
            }
        }
        let client = db.get_mut_to_read().await?;
        let masked = list_masked(client, scope).await?;
        let html = match self.operation {
            "list" => {
                // Whoever may not see how companies relate gets neither the
                // filters nor the column, even from an old link.
                let reach = crate::standing::reach(&**client, scope).await?;
                if reach.is_none() {
                    self.params.filters.remove("own");
                }
                let roles = crate::standing::role_choices(&**client, scope, &reach).await?;
                if self
                    .params
                    .filters
                    .get("relationship")
                    .is_some_and(|code| !roles.iter().any(|role| role.code == *code))
                {
                    self.params.filters.remove("relationship");
                }
                let offers_own = reach.is_some();
                let mut query = query_params(&self.params);
                query.field_filters = self.field_filters.clone();
                let mut listed =
                    crate::list_fields::list(&mut *client, scope, &query, SearchFields::All)
                        .await?;
                let page = &listed.page;
                if !page.sort.is_empty() && page.sort != query.sort {
                    self.params.sort_by = Some(page.sort.clone());
                    self.params.sort_dir = Some(SortDir::Asc);
                    query.sort = page.sort.clone();
                    query.dir = "asc".into();
                }
                let last = ((page.total + self.params.page_size as i64 - 1)
                    / self.params.page_size as i64) as u64;
                if !page.limited && self.params.clamp_to_last_page(last, true) {
                    query.page = self.params.page as i64;
                    listed =
                        crate::list_fields::list(&mut *client, scope, &query, SearchFields::All)
                            .await?;
                }
                let crate::list_fields::Listed { page, offers } = listed;
                let (catalog, available) = match offers {
                    Some(offers) => offers,
                    None => {
                        let catalog = bilibi_grid::Catalog::for_scope(&**client, scope).await?;
                        let available =
                            crate::list_fields::available(&**client, scope, &catalog, &masked)
                                .await?;
                        (catalog, available)
                    }
                };
                self.custom_sorts = available
                    .iter()
                    .filter(|field| field.custom.is_some() && field.kind.sortable())
                    .map(|field| field.id.clone())
                    .collect();
                let custom = if masked != self.masked {
                    Some(
                        crate::field_contributions::custom_fields()?
                            .active(
                                &**client,
                                scope,
                                crate::field_contributions::CUSTOM_RECORD_TYPE,
                            )
                            .await?,
                    )
                } else {
                    None
                };
                let locale = self.locales.resolve(&**client, scope, None).await?;
                let display = self
                    .datetime
                    .display(&**client, scope, None, locale.locale)
                    .await?;
                let company_ids = page
                    .rows
                    .iter()
                    .map(|company| company.id)
                    .collect::<Vec<_>>();
                let extension_values =
                    crate::field_contributions::read(&**client, scope, &company_ids).await?;
                let custom_values =
                    crate::field_contributions::custom_read(&**client, scope, &company_ids).await?;
                db.release();
                if let Some(custom) = custom {
                    let query = self.columns.params();
                    self.columns = views::columns(self.views.clone(), &masked, &custom)?;
                    self.columns.from_params(db, scope, &query).await?;
                    self.masked = masked.clone();
                }
                self.columns
                    .load_in(
                        db,
                        scope,
                        catalog,
                        &page
                            .rows
                            .iter()
                            .map(|row| serde_json::json!(row.id))
                            .collect::<Vec<_>>(),
                        &display,
                    )
                    .await?;
                let loaded_columns = std::mem::replace(
                    &mut self.columns,
                    views::columns(self.views.clone(), &masked, &[])?,
                );
                self.columns = loaded_columns
                    .with_record_slots(&views::record_slots(&masked)?)
                    .map_err(|_| Error::Internal)?;
                let add_to = self.records.add_to(db, scope, "company").await?;
                views::list(
                    db,
                    scope,
                    &page,
                    &query,
                    &self.columns,
                    self.framed,
                    views::ExtensionListFields {
                        masked: &masked,
                        values: &extension_values,
                        custom_values: &custom_values,
                        display: &display,
                        picklists: &self.picklists,
                        filters: &self.field_filters,
                        available: &available,
                        filter_notice: &self.filter_notice,
                        roles: &roles,
                        offers_own,
                    },
                    &add_to,
                )
                .await?
            }
            "detail" => {
                self.history =
                    bilibi_authz::holds(&**client, scope, "admin.audit.log.list").await?;
                let id = self.id.ok_or(Error::Invalid)?;
                let locale = self.locales.resolve(&**client, scope, None).await?;
                let display = self
                    .datetime
                    .display(&**client, scope, None, locale.locale)
                    .await?;
                let time_zone = self.company.time_zone(&**client, scope, id).await?;
                let zone_hits = if self.zone_changing {
                    bilibi_datetime::timezone_hits(&self.zone_query, Some(&time_zone.effective))
                } else {
                    Vec::new()
                };
                let allowed_panels =
                    detail_tabs::allowed_panels(&self.record_panels, &**client, scope, id).await?;
                db.release();
                let facts = self
                    .facts
                    .record_facts(db, scope, "core/company", &id.to_string())
                    .await;
                let out = detail::detail(
                    db,
                    scope,
                    id,
                    &self.picklists,
                    detail::DetailState {
                        service: &self.company,
                        tab: &self.tab,
                        history: self.history,
                        allowed_panels: &allowed_panels,
                        facts: &facts,
                        statuses: &self.statuses,
                        pending: self.pending.as_ref(),
                        notice: self.notice.as_ref(),
                        pending_activity: self.pending_activity.as_ref(),
                        departments_columns: &mut self.departments_columns,
                        children_columns: &mut self.children_columns,
                        workspace: self.framed,
                        display: &display,
                        zone: views::ZonePicker {
                            zone: &time_zone,
                            query: &self.zone_query,
                            hits: &zone_hits,
                            changing: self.zone_changing,
                        },
                        parent: views::ParentPicker {
                            query: &self.parent_query,
                            hits: self.records.picker_hits(&self.parent_hits),
                            chosen: None,
                            changing: self.parent_changing,
                        },
                        custom: &self.custom_pickers,
                    },
                )
                .await?;
                self.tab = out.active_tab;
                self.mounted_panels = out.mounted_panels;
                out.html
            }
            "create" => {
                if self.duplicate_likely {
                    let (new, ..) = create::new_company(&self.form);
                    if crate::DuplicateQuery::from(&new).uses_restricted_field(&masked) {
                        self.clear_duplicate_review();
                    } else if !self.duplicate_candidates.is_empty()
                        && !crate::duplicates::can_list(&**client, scope).await?
                    {
                        self.duplicate_candidates.clear();
                        self.duplicate_review_revision += 1;
                    }
                }
                if !self.duplicate_candidates.is_empty() {
                    let ids = self.duplicate_candidates.iter().map(|found| found.id);
                    create::DUPLICATES
                        .load(db, scope, &mut self.duplicate_columns, ids)
                        .await?;
                }
                let client = db.get().await?;
                create::create(
                    &**client,
                    scope,
                    &self.picklists,
                    create::CreateState {
                        values: &self.form,
                        errors: &self.errors,
                        candidates: &self.duplicate_candidates,
                        columns: &self.duplicate_columns,
                        confirming: self.confirming_duplicate,
                        confirm_key: &self.duplicate_review_revision.to_string(),
                        likely: self.duplicate_likely,
                        reason: &self.duplicate_reason,
                        parent: self.parent_picker(),
                        custom: &self.custom_pickers,
                    },
                )
                .await?
            }
            _ => return Err(Error::NotFound),
        };
        Ok(LiveBody {
            html,
            query: match self.operation {
                "list" => self.query(),
                "detail" if self.tab != detail::DEFAULT_TAB => {
                    HashMap::from([("tab".into(), self.tab.clone())])
                }
                _ => HashMap::new(),
            },
            notice: self.live_notice.take(),
            rows: 1,
            ..LiveBody::default()
        })
    }
    /// Takes the field conditions the toolbar posted: a condition whose field
    /// is cleared goes, a changed field starts again on its first comparison,
    /// and a field picked in the "add" box becomes one more condition.
    fn apply_field_filters(&mut self, posted: &Value) {
        let get = |key: String| posted.get(&key).and_then(Value::as_str);
        let mut too_long = false;
        let mut changed = false;
        let mut index = 0;
        self.field_filters.retain_mut(|filter| {
            let row = index;
            let part = |name: &str| get(format!("filters[c{row}_{name}]"));
            index += 1;
            let Some(field) = part("field") else {
                return true;
            };
            let operator = part("operator").unwrap_or_default();
            let value = part("value").unwrap_or_default();
            too_long |= value.len() > crate::list_fields::MAX_FILTER_DRAFT_BYTES
                || field.len() > 160
                || operator.len() > 20;
            let field = bounded_filter(field, 160);
            if field != filter.field {
                filter.value.clear();
                filter.operator = "eq".into();
                filter.field = field;
                changed = true;
            } else {
                let operator = bounded_filter(operator, 20);
                let value = bounded_filter(value, crate::list_fields::MAX_FILTER_DRAFT_BYTES);
                changed |= operator != filter.operator || value != filter.value;
                filter.operator = operator;
                filter.value = value;
            }
            !filter.field.is_empty()
        });
        let added = get("filters[add_field]".into()).unwrap_or_default();
        if !added.is_empty() && self.field_filters.len() < crate::list_fields::MAX_FILTERS {
            self.field_filters.push(crate::FieldFilter {
                field: bounded_filter(added, 160),
                operator: "eq".into(),
                value: String::new(),
            });
            changed = true;
        }
        self.filter_notice = if too_long {
            "This filter draft is too long and was shortened; it was not applied.".into()
        } else {
            String::new()
        };
        if changed {
            self.params.page = 1;
        }
    }
    fn sort(&mut self, field: &str) -> Result<()> {
        if self.operation != "list" || !self.params.next_sort(field) {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    fn create_errors(&mut self, fields: BTreeMap<String, Vec<String>>) {
        if fields.keys().any(|field| field != "create_anyway") {
            self.confirming_duplicate = false;
        }
        self.errors = fields
            .into_iter()
            .flat_map(|(field, messages)| {
                messages
                    .into_iter()
                    .map(move |message| FieldError::new_owned(field.clone(), message))
            })
            .collect();
    }

    fn clear_duplicate_review(&mut self) {
        self.confirming_duplicate = false;
        self.duplicate_candidates.clear();
        self.duplicate_likely = false;
        self.duplicate_review_input = None;
    }

    fn show_duplicate_review(&mut self, review: &Value, input: Value) {
        self.duplicate_review_revision += 1;
        let facts = &review["results"][0]["preview"]["result"];
        self.duplicate_likely = facts["duplicates_likely"].as_bool().unwrap_or(false);
        self.duplicate_review_input = self.duplicate_likely.then_some(input);
        if !self.duplicate_likely {
            self.confirming_duplicate = false;
        }
        self.duplicate_candidates =
            serde_json::from_value(facts["duplicate_candidates"].clone()).unwrap_or_default();
    }

    async fn submit_create(
        &mut self,
        db: &mut Db,
        call: &Call<'_>,
        input: Value,
    ) -> Result<Option<String>> {
        let result = self.contracts.submit(db, call, input).await;
        match result {
            Ok(result) => {
                let id = result["result"]["record"]["id"]
                    .as_i64()
                    .ok_or(Error::Internal)?;
                self.landing.put(StatusKind::Success, "Company created.");
                Ok(Some(format!("/companies/{id}")))
            }
            Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => Err(Error::Unauthorized),
            Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden),
            ) => {
                self.landing.put(
                    StatusKind::Error,
                    "You no longer have permission to create companies.",
                );
                Ok(Some("/companies".into()))
            }
            Err(bilibi_agent_api::Error::InvalidInput(fields)) => {
                self.create_errors(fields);
                Ok(None)
            }
            Err(_) => {
                self.set_notice(
                    StatusKind::Error,
                    "Could not create the company, so try again.",
                );
                Ok(None)
            }
        }
    }

    fn set_notice(&mut self, kind: StatusKind, message: impl Into<String>) {
        let message = message.into();
        if self.operation == "detail" {
            self.notice = Some((kind, message.clone()));
        }
        self.live_notice = Some((kind, message));
    }

    fn set_edit_denied(&mut self) -> CommitStatus {
        let denied = bilibi_ui::forbidden("change this company");
        self.set_notice(StatusKind::Error, denied.clone());
        CommitStatus::Error(denied)
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<String>> {
        let get = |key| value.get(key).and_then(Value::as_str).unwrap_or("");
        match get("type") {
            "grid" if self.operation == "list" => {
                let query = self.query();
                let values = PageColumns::event_values(value)?;
                if let bilibi_grid::page_columns::Outcome::Sort(field) = self
                    .columns
                    .handle(
                        db,
                        scope,
                        &values,
                        bilibi_grid::ViewCaller {
                            contracts: &self.contracts,
                            credential,
                            service: "core/company.pages",
                            event: "grid",
                            query,
                        },
                    )
                    .await?
                {
                    self.sort(&field)?;
                }
            }
            "departments_grid" if self.operation == "detail" => {
                let values =
                    bilibi_ui::params::string_values_checked(value, bilibi_ui::params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                self.departments_columns.handle(db, scope, &values).await;
            }
            "children_grid" if self.operation == "detail" => {
                let values =
                    bilibi_ui::params::string_values_checked(value, bilibi_ui::params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                self.children_columns.handle(db, scope, &values).await;
            }
            "sort" => self.sort(if get("sort").is_empty() {
                get("field")
            } else {
                get("sort")
            })?,
            "filters" if self.operation == "list" => {
                let mut posted = HashMap::new();
                for (key, field) in [
                    ("filters[search]", "search"),
                    ("filters[status_filter]", "status"),
                    ("filters[own_filter]", "own"),
                    ("filters[relationship_filter]", "relationship"),
                    ("filters[perPage]", "perPage"),
                ] {
                    if let Some(value) = value.get(key).and_then(Value::as_str) {
                        posted.insert(field.into(), value.into());
                    }
                }
                self.params.apply_filters(&posted);
                self.apply_field_filters(value);
            }
            "page" if self.operation == "list" => self.params.put_page(Some(get("page"))),
            "field_filter_remove" if self.operation == "list" => {
                if let Ok(index) = get("index").parse::<usize>() {
                    if index < self.field_filters.len() {
                        self.field_filters.remove(index);
                    }
                }
                self.params.page = 1;
            }
            "clear_filters" if self.operation == "list" => {
                self.field_filters.clear();
                self.filter_notice.clear();
                self.params.reset_filters();
            }
            "save_field" | "save_contributed_field" if self.operation == "detail" => {
                let id = get("id").parse().map_err(|_| Error::Invalid)?;
                let field = get("field").to_owned();
                let version = get("version").parse::<i64>().map_err(|_| Error::Invalid)?;
                let event = get("type");
                let allowed = if event == "save_field" {
                    crate::FACTS.contains(&field.as_str())
                } else {
                    crate::field_contributions::field(&field)
                        .map_err(|_| Error::Internal)?
                        .is_some()
                };
                if self.id != Some(id) || !allowed {
                    return Err(Error::Invalid);
                }
                let mut fields = serde_json::Map::new();
                let submitted = get("value");
                fields.insert(
                    field.clone(),
                    if submitted.is_empty() {
                        Value::Null
                    } else {
                        Value::String(submitted.into())
                    },
                );
                let input = serde_json::json!({
                    "company_id": id,
                    "version": version,
                    "fields": fields,
                });
                let result = self
                    .contracts
                    .submit(
                        db,
                        &Call {
                            scope,
                            credential,
                            service: "core/company.pages",
                            event,
                            contract: "core.company.update",
                        },
                        input,
                    )
                    .await;
                let label = Self::fact_label(&field);
                let status = self.field_commit_status(&label, submitted, result)?;
                self.set_status(field, status);
            }
            "save_custom_field" if self.operation == "detail" => {
                let id = get("id").parse().map_err(|_| Error::Invalid)?;
                let field = get("field").to_owned();
                let version = get("version").parse::<i64>().map_err(|_| Error::Invalid)?;
                let Some(key) = field.strip_prefix("cf_").map(str::to_owned) else {
                    return Err(Error::Invalid);
                };
                if self.id != Some(id) {
                    return Err(Error::Invalid);
                }
                let submitted = get("value");
                // Several choices travel as `values` (the shared editor joins
                // its ticks with commas), every other kind as `value`.
                let definition = self.custom_definition(db, scope, &key).await?;
                let several = definition
                    .as_ref()
                    .is_some_and(|d| d.kind == bilibi_custom_fields::Kind::Choices);
                let label = definition
                    .as_ref()
                    .map(|d| d.label.clone())
                    .unwrap_or_else(|| key.replace('_', " "));
                let pair = if several {
                    let codes = bilibi_custom_fields::codes_value([submitted]);
                    serde_json::json!({"key": key, "values": if codes.is_null() { serde_json::json!([]) } else { codes }})
                } else {
                    serde_json::json!({"key": key, "value": submitted})
                };
                self.save_custom(
                    db, scope, credential, &field, &label, submitted, pair, version,
                )
                .await?;
            }
            "custom_reference_search" if self.operation == "detail" => {
                self.read_reference_queries(db, scope, value).await?;
            }
            views::CUSTOM_PICK if matches!(self.operation, "detail" | "create") => {
                let name = get("key").to_owned();
                if !name.starts_with("cf_") {
                    return Err(Error::Invalid);
                }
                self.pick_reference(db, scope, credential, &name, get("record"))
                    .await?;
            }
            views::CUSTOM_CLEAR if matches!(self.operation, "detail" | "create") => {
                let name = get("key").to_owned();
                if !name.starts_with("cf_") {
                    return Err(Error::Invalid);
                }
                self.custom_pickers.queries.remove(&name);
                self.custom_pickers.hits.remove(&name);
                if self.operation == "detail" {
                    let key = name.strip_prefix("cf_").ok_or(Error::Invalid)?;
                    let label = self
                        .custom_definition(db, scope, key)
                        .await?
                        .map(|d| d.label)
                        .unwrap_or_else(|| key.replace('_', " "));
                    let version = self.current_version(db, scope).await?;
                    self.save_custom(
                        db,
                        scope,
                        credential,
                        &name,
                        &label,
                        "",
                        serde_json::json!({"key": key, "value": null}),
                        version,
                    )
                    .await?;
                } else {
                    self.custom_pickers.chosen.remove(&name);
                    self.form.remove(&name);
                }
            }
            "time_zone_search" if self.operation == "detail" => {
                if !self.zone_changing {
                    return Ok(None);
                }
                let fields = bilibi_ui::params::form_values_checked(
                    value,
                    views::ZONE_FORM,
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let query = fields.get("zone_search").cloned().unwrap_or_default();
                self.zone_query = query.chars().take(64).collect();
            }
            "change_time_zone" if self.operation == "detail" => {
                self.close_parent_picker();
                self.zone_changing = true;
            }
            "keep_time_zone" if self.operation == "detail" => {
                self.close_zone_picker();
                self.statuses = CommitStates::default();
            }
            "pick_time_zone" | "clear_time_zone" if self.operation == "detail" => {
                let id = self.id.ok_or(Error::Invalid)?;
                let zone = if get("type") == "pick_time_zone" {
                    Some(get("record"))
                } else {
                    None
                };
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: get("type"),
                    contract: crate::time_zone::SET,
                };
                let status = match self
                    .contracts
                    .submit(
                        db,
                        &call,
                        serde_json::json!({"company_id": id, "time_zone": zone}),
                    )
                    .await
                {
                    Ok(_) => CommitStatus::Saved,
                    Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized);
                    }
                    Err(
                        bilibi_agent_api::Error::Forbidden
                        | bilibi_agent_api::Error::Backend(Error::Forbidden | Error::NotFound),
                    ) => self.set_edit_denied(),
                    Err(bilibi_agent_api::Error::InvalidInput(_)) => {
                        CommitStatus::Error("Choose a time zone from the list.".into())
                    }
                    Err(_) => CommitStatus::failure(),
                };
                self.close_zone_picker();
                self.set_status("time_zone", status);
            }
            "save_legal_entity_type" | "save_structured_field" if self.operation == "detail" => {
                let id = get("id").parse().map_err(|_| Error::Invalid)?;
                if self.id != Some(id) {
                    return Err(Error::Invalid);
                }
                let field = match get("type") {
                    "save_legal_entity_type" => "legal_entity_type_id",
                    _ if get("field") == "scope_activities" => "scope_activities",
                    _ => return Err(Error::Invalid),
                };
                let label = Self::fact_label(field);
                let raw = get("value");
                let value = if raw.trim().is_empty() {
                    Ok(Value::Null)
                } else if field == "legal_entity_type_id" {
                    raw.parse::<i64>()
                        .map(Value::from)
                        .map_err(|_| "is not valid")
                } else {
                    serde_json::from_str::<Value>(raw)
                        .ok()
                        .filter(|v| v.is_object() || v.is_array())
                        .ok_or("must be a valid JSON object")
                };
                let value = match value {
                    Ok(value) => value,
                    Err(reason) => {
                        self.set_status(field, CommitStatus::refusal(&label, raw, &[reason]));
                        return Ok(None);
                    }
                };
                let Ok(version) = get("version").parse::<i64>() else {
                    self.set_status(
                        field,
                        CommitStatus::refusal(
                            &label,
                            raw,
                            &["could not be saved; reload the page and try again"],
                        ),
                    );
                    return Ok(None);
                };
                let event = get("type").to_owned();
                let result = self
                    .contracts
                    .submit(
                        db,
                        &Call {
                            scope,
                            credential,
                            service: "core/company.pages",
                            event: &event,
                            contract: "core.company.update",
                        },
                        serde_json::json!({
                            "company_id": id,
                            "version": version,
                            "fields": {(field): value},
                        }),
                    )
                    .await;
                let status = self.field_commit_status(&label, raw, result)?;
                self.set_status(field, status);
            }
            "add_activity" | "request_remove_activity" | "remove_activity"
                if self.operation == "detail" =>
            {
                let id = self.id.ok_or(Error::Invalid)?;
                let client = db.get().await?;
                let row=client.query_one("SELECT scope_activities,version FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL", &[&scope.tenant(),&id]).await?;
                let value: Option<Value> = row.get(0);
                let version: i64 = row.get(1);
                let mut activities = match value {
                    None => Vec::new(),
                    Some(Value::Array(a)) => a,
                    _ => return Err(Error::Invalid),
                };
                if get("type") == "request_remove_activity" {
                    crate::organisation::authorize_record_target(
                        &**client,
                        scope,
                        id,
                        crate::UPDATE,
                    )
                    .await?;
                    let index: usize = get("index").parse().map_err(|_| Error::Invalid)?;
                    let activity = activities
                        .get(index)
                        .and_then(Value::as_str)
                        .ok_or(Error::Invalid)?;
                    self.pending_activity = Some((activity.into(), version));
                } else {
                    let (expected, submitted) = if get("type") == "add_activity" {
                        let activity = get("value").trim();
                        if activity.is_empty() {
                            self.set_status(
                                "scope_activities",
                                CommitStatus::refusal(
                                    "Business activities",
                                    "",
                                    &["cannot be blank"],
                                ),
                            );
                            return Ok(None);
                        }
                        if activity.chars().count() > 255 {
                            self.set_status(
                                "scope_activities",
                                CommitStatus::refusal(
                                    "Business activities",
                                    activity,
                                    &["must be 255 characters or fewer"],
                                ),
                            );
                            return Ok(None);
                        }
                        let Ok(expected) = get("version").parse::<i64>() else {
                            self.set_status(
                                "scope_activities",
                                CommitStatus::refusal(
                                    "Business activities",
                                    activity,
                                    &["could not be saved; reload the page and try again"],
                                ),
                            );
                            return Ok(None);
                        };
                        let item = Value::String(activity.into());
                        if !activities.contains(&item) {
                            activities.push(item);
                        }
                        (expected, activity.to_owned())
                    } else {
                        let (activity, version) =
                            self.pending_activity.take().ok_or(Error::Invalid)?;
                        activities.retain(|v| v.as_str() != Some(&activity));
                        (version, String::new())
                    };
                    let value = if activities.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(activities)
                    };
                    db.release();
                    let event = get("type").to_owned();
                    let result = self
                        .contracts
                        .submit(
                            db,
                            &Call {
                                scope,
                                credential,
                                service: "core/company.pages",
                                event: &event,
                                contract: "core.company.update",
                            },
                            serde_json::json!({
                                "company_id": id,
                                "version": expected,
                                "fields": {"business_activities": value},
                            }),
                        )
                        .await;
                    let status = match result {
                        Ok(_) => CommitStatus::Saved,
                        Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                            return Err(Error::Unauthorized);
                        }
                        Err(bilibi_agent_api::Error::Backend(
                            Error::Conflict | Error::Stale { .. },
                        )) => CommitStatus::stale(bilibi_ui::stale_record()),
                        Err(
                            bilibi_agent_api::Error::Forbidden
                            | bilibi_agent_api::Error::Backend(Error::Forbidden | Error::NotFound),
                        ) => CommitStatus::Error(
                            "The activity was not saved: this company is read-only.".into(),
                        ),
                        Err(bilibi_agent_api::Error::InvalidInput(errors)) => {
                            Self::refusal_from_errors("Business activities", &submitted, errors)
                        }
                        Err(_) => CommitStatus::failure(),
                    };
                    self.set_status("scope_activities", status);
                }
            }
            "cancel_remove_activity" => self.pending_activity = None,
            "clear-flash" => self.notice = None,
            "request_lifecycle" if self.operation == "detail" => {
                let op: Operation = serde_json::from_value(Value::String(get("operation").into()))
                    .map_err(|_| Error::Invalid)?;
                let client = db.get().await?;
                let id = self.id.ok_or(Error::Invalid)?;
                let company = crate::lifecycle::preview(&**client, scope, id, op, None)
                    .await
                    .map_err(|error| match error {
                        crate::LifecycleError::Write(crate::WriteError::Access(error)) => error,
                        other => Error::refused(other),
                    })?;
                self.pending = Some(Pending {
                    operation: op,
                    version: company.version,
                    reason: String::new(),
                    error: String::new(),
                });
            }
            "cancel_lifecycle" => self.pending = None,
            "apply_lifecycle" if self.operation == "detail" => {
                let pending = self.pending.as_mut().ok_or(Error::Invalid)?;
                pending.reason = get("reason").into();
                let input = serde_json::json!({
                    "id": self.id.ok_or(Error::Invalid)?,
                    "version": pending.version,
                    "operation": pending.operation,
                    "reason": pending.reason,
                });
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: "apply_lifecycle",
                    contract: "core.company.company.change_status",
                };
                match self.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        self.pending = None;
                        self.statuses = CommitStates::default();
                        self.set_notice(StatusKind::Success, "Company status changed.");
                    }
                    Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized);
                    }
                    Err(bilibi_agent_api::Error::InvalidInput(errors)) => {
                        pending.error =
                            errors.into_values().flatten().collect::<Vec<_>>().join(" ");
                    }
                    Err(bilibi_agent_api::Error::Forbidden) => {
                        pending.error =
                            "You no longer have permission to change this company.".into();
                    }
                    Err(error) => pending.error = error.to_string(),
                }
            }
            "parent_search" if self.operation == "detail" => {
                if !self.parent_changing {
                    return Ok(None);
                }
                let fields = bilibi_ui::params::form_values_checked(
                    value,
                    views::PARENT_FORM,
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let query = fields.get("parent_search").cloned().unwrap_or_default();
                self.parent_query = query.chars().take(100).collect();
            }
            "pick_parent" if matches!(self.operation, "detail" | "create") => {
                let id: i64 = get("record")
                    .strip_prefix("company:")
                    .and_then(|id| id.parse().ok())
                    .filter(|id| *id > 0)
                    .ok_or(Error::Invalid)?;
                if self.operation == "detail" {
                    self.save_parent(db, scope, credential, "pick_parent", Some(id))
                        .await?;
                } else {
                    self.parent_chosen = self
                        .records
                        .resolve(
                            db,
                            scope,
                            &[bilibi_records::Reference::new("company", id.to_string())],
                        )
                        .await?
                        .into_iter()
                        .next()
                        .and_then(|chosen| Some((chosen.id.parse().ok()?, chosen.label?)));
                    self.errors.retain(|e| e.field != "parent_id");
                    self.parent_query.clear();
                    self.parent_hits.clear();
                }
            }
            "clear_parent" if self.operation == "create" => self.parent_chosen = None,
            "change_parent" if self.operation == "detail" => {
                self.close_zone_picker();
                self.parent_changing = true;
            }
            "keep_parent" if self.operation == "detail" => {
                self.close_parent_picker();
                self.statuses = CommitStates::default();
            }
            "remove_parent" if self.operation == "detail" => {
                self.save_parent(db, scope, credential, "remove_parent", None)
                    .await?;
            }
            "validate_company" if self.operation == "create" => {
                let old_name = self.form.get("name").cloned().unwrap_or_default();
                self.code_edited |= value
                    .get("code_edited")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut values: HashMap<String, String> = value
                    .as_object()
                    .ok_or(Error::Invalid)?
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.to_owned()))
                    })
                    .filter(|(key, _)| key != "type")
                    .collect();
                values.extend(ticked(value, &self.form));
                let name = values.get("name").cloned().unwrap_or_default();
                let query = values
                    .get("parent[parent_search]")
                    .cloned()
                    .unwrap_or_default();
                if values != self.form {
                    self.clear_duplicate_review();
                }
                self.form = values;
                self.errors = create::new_company(&self.form).4;
                self.parent_query = query.chars().take(100).collect();
                self.read_reference_queries(db, scope, value).await?;
                if name != old_name && !self.code_edited {
                    let client = db.get().await?;
                    bilibi_authz::authorize_key(&**client, scope, crate::CREATE).await?;
                    let suggestion = if name.trim().is_empty() {
                        String::new()
                    } else {
                        crate::organisation::available_code(&**client, scope.tenant(), &name)
                            .await?
                    };
                    self.form.insert("code".into(), suggestion);
                }
            }
            "duplicate_grid" if self.operation == "create" => {
                let values =
                    bilibi_ui::params::string_values_checked(value, bilibi_ui::params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                self.duplicate_columns.handle(db, scope, &values).await;
            }
            "cancel_duplicate_create" => self.confirming_duplicate = false,
            "duplicate_reason" if self.operation == "create" => {
                self.duplicate_reason = get("reason").to_owned();
            }
            "create_company" | "confirm_create_anyway" if self.operation == "create" => {
                let anyway = get("type") == "confirm_create_anyway";
                if anyway
                    && (!self.confirming_duplicate
                        || get("key").parse::<u64>().ok() != Some(self.duplicate_review_revision))
                {
                    return Ok(None);
                }
                let client = db.get_mut().await?;
                if !anyway {
                    self.code_edited |= value
                        .get("code_edited")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let mut values: HashMap<String, String> = value
                        .as_object()
                        .ok_or(Error::Invalid)?
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.into())))
                        .filter(|(k, _)| k != "type" && k != "intent")
                        .collect();
                    values.extend(ticked(value, &self.form));
                    self.form = values;
                    self.duplicate_reason.clear();
                    self.clear_duplicate_review();
                }
                let definitions = crate::field_contributions::custom_fields()?
                    .active(
                        &**client,
                        scope,
                        crate::field_contributions::CUSTOM_RECORD_TYPE,
                    )
                    .await?;
                self.reconcile_custom(&definitions);
                match &self.parent_chosen {
                    Some((id, _)) => self.form.insert("parent_id".into(), id.to_string()),
                    None => self.form.remove("parent_id"),
                };
                // A record field posts the record its picker holds, as its id.
                for (name, chosen) in &self.custom_pickers.chosen {
                    self.form.insert(name.clone(), chosen.id.clone());
                }
                let (mut new, company_fields, activities, metadata, parse_errors) =
                    create::new_company(&self.form);
                if !self.code_edited {
                    new.code = None;
                }
                // A bad id or JSON object used to return before preview, so the
                // next submit reported only the next field. Preview the rest
                // and show every error together. Do not create, or treat a
                // duplicate review as success, while a local error remains.
                if !parse_errors.is_empty() {
                    self.confirming_duplicate = false;
                    self.clear_duplicate_review();
                }
                let parse_blocks = !parse_errors.is_empty();
                let input = create::operation_input(&new, &company_fields, activities, metadata)?;
                db.release();
                if anyway && self.duplicate_review_input.as_ref() != Some(&input) {
                    self.clear_duplicate_review();
                    self.set_notice(
                        StatusKind::Error,
                        "The company details changed. Review the possible duplicates again.",
                    );
                    return Ok(None);
                }
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: if anyway {
                        "confirm_create_anyway"
                    } else {
                        "create_company"
                    },
                    contract: "core.company.create",
                };
                if anyway {
                    let mut override_input = input.clone();
                    override_input["create_anyway"] = serde_json::json!({
                        "candidate_ids": self.duplicate_candidates.iter().map(|row| row.id).collect::<Vec<_>>(),
                        "reason": self.duplicate_reason,
                    });
                    let redirect = self.submit_create(db, &call, override_input).await?;
                    if redirect.is_some() || !self.confirming_duplicate {
                        return Ok(redirect);
                    }
                }
                match self.contracts.preview(db, &call, input.clone()).await {
                    Ok(review)
                        if !parse_blocks
                            && review["valid"] == true
                            && review["results"][0]["valid"] == true =>
                    {
                        self.show_duplicate_review(&review, input.clone());
                        if !anyway {
                            if self.duplicate_likely {
                                self.confirming_duplicate = get("intent") == "anyway";
                            } else {
                                let redirect = self.submit_create(db, &call, input.clone()).await?;
                                if redirect.is_some()
                                    || !self
                                        .errors
                                        .iter()
                                        .any(|error| error.field == "create_anyway")
                                {
                                    return Ok(redirect);
                                }
                                if let Some(review) = self
                                    .contracts
                                    .preview(db, &call, input.clone())
                                    .await
                                    .ok()
                                    .filter(|review| review["valid"] == true)
                                {
                                    self.show_duplicate_review(&review, input.clone());
                                }
                            }
                        }
                    }
                    Ok(review) => {
                        self.create_errors(
                            serde_json::from_value(review["results"][0]["error"]["fields"].clone())
                                .unwrap_or_default(),
                        );
                        self.errors.extend(parse_errors);
                        if self.errors.is_empty() {
                            self.landing.put(
                                StatusKind::Error,
                                "You no longer have permission to create companies.",
                            );
                            return Ok(Some("/companies".into()));
                        }
                    }
                    Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized);
                    }
                    Err(
                        bilibi_agent_api::Error::Forbidden
                        | bilibi_agent_api::Error::Backend(Error::Forbidden),
                    ) => {
                        self.landing.put(
                            StatusKind::Error,
                            "You no longer have permission to create companies.",
                        );
                        return Ok(Some("/companies".into()));
                    }
                    Err(bilibi_agent_api::Error::InvalidInput(fields)) => {
                        self.create_errors(fields);
                        self.errors.extend(parse_errors);
                    }
                    Err(_) => {
                        self.errors = parse_errors;
                        self.set_notice(
                            StatusKind::Error,
                            "The company could not be reviewed. Try again.",
                        );
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
impl LiveState<Scope, Error> for CompanyPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {
                    if self.operation == "detail" {
                        if let Some(id) = self.id {
                            let archived = {
                                let client = request.db.get().await?;
                                crate::detail(&**client, request.scope, id)
                                    .await?
                                    .0
                                    .archived()
                            };
                            request.db.release();
                            if archived {
                                self.statuses.clear();
                            }
                        }
                    }
                }
                LiveInput::Params(values) => {
                    if self.operation == "detail" {
                        let next_tab = detail::parse_tab(values);
                        if next_tab != self.tab {
                            self.tab = next_tab;
                            self.statuses = CommitStates::default();
                        }
                        self.notice = None;
                    } else {
                        self.params = list_state(values, &self.custom_sorts)?;
                        self.field_filters = filter_drafts(values);
                        self.filter_notice = filter_notice(values);
                        self.columns
                            .from_params(request.db, request.scope, values)
                            .await?;
                    }
                }
                LiveInput::Event(value) => {
                    if let Some(url) = self
                        .event(request.db, request.scope, request.credential, value)
                        .await?
                    {
                        return Ok(LiveBody {
                            redirect: Some(url),
                            flash: self.landing.take(),
                            ..LiveBody::default()
                        });
                    }
                }
            }
            self.draw(request.db, request.scope).await
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        if self.operation != "detail" {
            return Vec::new();
        }
        self.mounted_panels.clone()
    }
}

// Columns extend the list vocabulary.
bilibi_ui::record_fields! { "core/company", pub(crate) mod fields {
    NAME: bilibi_ui::RecordField::new("name", "Name", bilibi_ui::RecordFieldType::String),
    CODE: bilibi_ui::RecordField::new("code", "Code", bilibi_ui::RecordFieldType::String),
    LEGAL_NAME: bilibi_ui::RecordField::new("legal_name", "Legal name", bilibi_ui::RecordFieldType::String),
    STATUS: bilibi_ui::RecordField::new("status", "Status", bilibi_ui::RecordFieldType::Enum).choices(&crate::organisation::STATUSES),
    LEGAL_ENTITY_TYPE_ID: bilibi_ui::RecordField::new("legal_entity_type_id", "Legal entity type", bilibi_ui::RecordFieldType::Integer).path("legal_entity_type.name"),
    REGISTRATION_NUMBER: bilibi_ui::RecordField::new("registration_number", "Registration number", bilibi_ui::RecordFieldType::String),
    TAX_ID: bilibi_ui::RecordField::new("tax_id", "Tax ID", bilibi_ui::RecordFieldType::String).personal(bilibi_ui::PersonalDataClass::Identifier),
    JURISDICTION: bilibi_ui::RecordField::new("jurisdiction", "Jurisdiction", bilibi_ui::RecordFieldType::String),
    EMAIL: bilibi_ui::RecordField::new("email", "Email", bilibi_ui::RecordFieldType::String).personal(bilibi_ui::PersonalDataClass::Email),
    PHONE: bilibi_ui::RecordField::new("phone", "Phone", bilibi_ui::RecordFieldType::String).personal(bilibi_ui::PersonalDataClass::Phone),
    WEBSITE: bilibi_ui::RecordField::new("website", "Website", bilibi_ui::RecordFieldType::String),
    PARENT_ID: bilibi_ui::RecordField::new("parent_id", "Parent company", bilibi_ui::RecordFieldType::Integer).path("parent.name").slot("parent_name"),
    ACTIVITIES: bilibi_ui::RecordField::new("scope_activities", "Business activities", bilibi_ui::RecordFieldType::Array).excluded("Nested collection"),
    METADATA: bilibi_ui::RecordField::new("metadata", "Metadata", bilibi_ui::RecordFieldType::Object).excluded("Long structured text"),
} }

bilibi_ui::record_fields! { "core/company", pub(crate) mod link_fields {
    EFFECTIVE_FROM: bilibi_ui::RecordField::new("effective_from", "Effective from", bilibi_ui::RecordFieldType::Date),
    EFFECTIVE_TO: bilibi_ui::RecordField::new("effective_to", "Effective to", bilibi_ui::RecordFieldType::Date),
} }

fn agent_filter_details<'a>(
    client: &'a tokio_postgres::Client,
    scope: &'a Scope,
) -> bilibi_grid::PageDetailsFuture<'a> {
    Box::pin(async move {
        let masked = crate::field_contributions::effective_restrictions(client, scope).await?;
        let catalog = bilibi_grid::Catalog::for_scope(client, scope).await?;
        let fields = crate::list_fields::available(client, scope, &catalog, &masked).await?;
        Ok(fields.iter().filter(|field| field.kind.filterable()).map(|field| serde_json::json!({
            "key":"field_filters", "type":"field_condition", "field":field.id, "label":field.label,
            "operators":crate::list_fields::operators(&field.kind).iter().map(|(key, _)| *key).collect::<Vec<_>>()
        })).collect())
    })
}

async fn list_masked(
    client: &tokio_postgres::Client,
    scope: &Scope,
) -> Result<std::collections::HashSet<String>> {
    let mut masked = crate::field_contributions::effective_restrictions(client, scope).await?;
    if !crate::standing::readable(client, scope).await? {
        masked.insert("relationship".into());
    }
    Ok(masked)
}

fn agent_columns<'a>(
    client: &'a tokio_postgres::Client,
    scope: &'a Scope,
    views: Arc<bilibi_grid::PageViews>,
) -> bilibi_grid::PageColumnsFuture<'a> {
    Box::pin(async move {
        let masked = list_masked(client, scope).await?;
        let custom = crate::field_contributions::custom_fields()?
            .active(
                client,
                scope,
                crate::field_contributions::CUSTOM_RECORD_TYPE,
            )
            .await?;
        views::columns(views, &masked, &custom)
    })
}

bilibi_grid::contribute_page_metadata!(
    "core/company",
    "core/company.grid-page",
    "companies",
    None,
    crate::contributions::LIST,
    Some(|| LIST_SPEC.clone()),
    &[(
        "field_filters",
        "JSON array of field, operator and value conditions; use fields offered by the company list"
    )],
    Some(agent_filter_details),
    agent_columns
);
