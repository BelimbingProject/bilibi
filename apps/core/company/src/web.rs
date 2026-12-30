//! Company owns its page state, Grid arrangement and all business events:
//! the list/create/detail pages here, the two reference catalogs in
//! `reference_types`, a company's departments in `departments` and the
//! relationship-role catalog, relationship page and panel in `relationships`
//! the platform-operator setup page in `setup` and the two dashboard entries
//! in `dashboard`.
mod create;
mod create_events;
mod dashboard;
mod departments;
mod detail;
mod detail_facts;
mod detail_tabs;
mod draw;
mod events;
mod flash;
mod list;
mod reference_types;
pub(super) mod relationships;
mod setup;
mod state;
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
use list::*;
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
