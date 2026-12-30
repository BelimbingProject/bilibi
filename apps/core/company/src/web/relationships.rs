//! K6: the relationship screens over K5's catalog and links, generalized to the party model.
//!
//! - `/companies/relationship-types` (operation `roles`, `admin.company.list`):
//!   the tenant's relationship-role catalog: create, rename and retire, with
//!   retired roles shown on request. A role describes a business relationship
//!   only; no access grant follows it.
//! - `/companies/{id}/relationships` (`company`, `admin.company.view`): one
//!   company's directed links to organisations and persons with their
//!   direction, dates and status; add, edit dates, end and unlink, and a history
//!   switch that brings ended and unlinked links back.
//! - Embed `company.relationships` (slot `record.relationships`, operation
//!   `panel`, `admin.company.view`): the Relationships card a record page
//!   mounts as a panel with path `{panel, kind: organisation|person, id}`.
//!   The company detail page hosts it for the company; Person's detail page
//!   (K8) hosts the same embed for a person.
//!
//! Every write is a K5 contract (`core.company.relationship_role.*`,
//! `core.company.relationship.*`, ADR 01), called with the sealed scope; the
//! `can_update` flag only decides which controls render. A denial, an archived company and a stale
//! version are flash messages, never a fatal `Error`.
mod links;
mod modals;
mod panel;
mod roles;
mod table;
// The date editor also supplies the panel's columns.
use super::{admin_denied, link_fields};
use crate::{
    organisation,
    relationship_roles::RelationshipRole,
    relationships::Direction,
    relationships::{Entry, Links, Window},
    CompanyService, FieldError, WriteError, CREATE, LIST, UPDATE, VIEW,
};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::{KeptColumns, PageViews};
use bilibi_menu::{MenuItem, Requirement};
use bilibi_module_registry::{
    contributions::{
        Access, Embed, EmbedContext, Method, PageWrites, Pending, Route, EMBEDS, PAGE_WRITES,
        ROUTES,
    },
    Contribution, Provenance,
};
use bilibi_party::{
    CalendarDate, EffectiveDates, OrganisationId, PartyId, PersonId, RelationshipId,
    RelationshipRoleId,
};
use bilibi_records::{Hit, Records, Reference, Resolved};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{
        self, LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, PageBody,
        PageFuture, PageRequest,
    },
    params, ActionLink, Alert, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant,
    Card, Choice, ConfirmDialog, CreateButton, Filter, FilterToolbar, FlashGroup, FlashMap,
    FlexRow, FlexTable, Header, Html, IconButton, IconKind, ListColumns, ListSpec, ListState, Page,
    PageCounts, PageVariant, Pagination, RecordLink, RowMode, SectionHeading, StatusKind,
    TableEmpty, ToolbarControl,
};
use links::{LinkModal, LinksPage, PARTY_FORM};
use panel::Panel;
use roles::{role_columns, RoleModal, RolesPage};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};
use table::{link_columns, link_row, link_table, CodeHeader};
use tokio_postgres::GenericClient;

bilibi_table_columns::table_columns! { "core/company",
    static ROLES = bilibi_table_columns::TableColumns::new("company_relationship_roles")
        .labels(&[("retired_on", "Retired on")]);
    static LINKS = bilibi_table_columns::TableColumns::new("company_relationships")
        .labels(&[
            ("source_organisation_id", "From company"),
            ("target_organisation_id", "To company"),
            ("target_person_id", "To person"),
            ("unlinked_at", "Unlinked"),
        ])
        .shown(&[("role_id", "role")]);
}

pub const SERVICE: &str = "core/company.relationship_pages";
const ARCHIVED: &str = "This company is archived and read-only, so nothing was changed.";
const OTHER_ARCHIVED: &str =
    "The other company is archived and read-only, so the relationship was not changed.";
const PAGE_SIZES: [u64; 4] = [25, 50, 100, 300];
/// A party's links, a page at a time; the relationships page keeps its page
/// in the URL, a record page's panel in its own state.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: PAGE_SIZES[0],
        omit_defaults: true,
        filters: [("history".into(), Filter::one_of(&["", "yes"], ""))].into(),
        ..ListSpec::default()
    }
    .shared()
    .expect("relationship list spec")
});
fn window(list: &ListState) -> Window {
    Window {
        page: list.page as i64,
        page_size: list.page_size as i64,
    }
}
/// A page or rows-per-page event of a list's `Pagination`; false for any
/// other event.
fn paginate(list: &mut ListState, kind: &str, value: &Value) -> Result<bool> {
    match kind {
        "page" => list.put_page(value["page"].as_str()),
        "filters" => list.apply_filters(
            &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                .map_err(Error::refused)?,
        ),
        _ => return Ok(false),
    }
    Ok(true)
}

macro_rules! provenance {
    () => {
        Provenance {
            module: "core/company",
            source: file!(),
            line: line!(),
        }
    };
}
// Every write these screens make is a K5 contract (ADR 01).
inventory::submit! { Contribution::new(PAGE_WRITES, SERVICE, provenance!(), &PageWrites {
    service: SERVICE,
    contracts: &[
        ("save_role", "core.company.relationship_role.create"),
        ("save_role", "core.company.relationship_role.update"),
        ("retire", "core.company.relationship_role.retire"),
        ("save_relationship", "core.company.relationship.assign"),
        ("save_relationship", "core.company.relationship.update"),
        ("save_relationship", "core.company.relationship.end"),
        ("unlink", "core.company.relationship.unlink"),
    ],
    pending: Pending::None,
}) }
inventory::submit! {
    Contribution::new(ROUTES, "core/company.relationship-types", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/companies/relationship-types", service: SERVICE, operation: "roles", access: Access::Capability(LIST), framed: true,
    })
}
inventory::submit! {
    Contribution::new(ROUTES, "core/company.relationships", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
        method: Method::Get, path: "/companies/{id}/relationships", service: SERVICE, operation: "company", access: Access::Capability(VIEW), framed: true,
    })
}
// The Relationships card of a record page. The host names the party in the
// panel path; the embed reads under Company's view capability whichever
// module's page mounts it. The company detail page mounts the first by
// name; Person's detail page discovers the second by its record kind and
// mounts it with its own path (`person_id`, `kinds: person`).
inventory::submit! {
    Contribution::new(EMBEDS, "company.relationships", provenance!(), &Embed {
        slot: "record.relationships", context: EmbedContext::Record { kind: "*" },
        service: SERVICE, operation: "panel", access: Access::Capability(VIEW),
    })
}
inventory::submit! {
    Contribution::new(EMBEDS, "company.person-relationships", provenance!(), &Embed {
        slot: "record.relationships", context: EmbedContext::Record { kind: "core/person" },
        service: SERVICE, operation: "panel", access: Access::Capability(VIEW),
    })
}
bilibi_menu::contribute!(
    "core/company",
    MenuItem::page(
        "admin.company.relationship-type",
        "Relationship roles",
        "/companies/relationship-types"
    )
    .under("admin.company")
    .requires(Requirement::Capability(LIST))
    .order(30)
);

/// The page service (`core/company.relationship_pages`).
pub struct RelationshipPages {
    pub company: Arc<CompanyService>,
    pub views: Arc<PageViews>,
    pub records: Arc<Records>,
    pub contracts: Arc<PageContracts>,
}
struct Shared {
    company: Arc<CompanyService>,
    records: Arc<Records>,
    contracts: Arc<PageContracts>,
}
impl Shared {
    /// One write of these screens through the contract its event declared.
    /// A session that must sign in again or step up is the host's to answer;
    /// any other refusal comes back in the facade's shape for the flash.
    async fn write(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &'static str,
        contract: &'static str,
        input: Value,
    ) -> Result<std::result::Result<(), WriteError>> {
        let call = Call {
            scope,
            credential,
            service: SERVICE,
            event,
            contract,
        };
        match self.contracts.submit(db, &call, input).await {
            Ok(_) => Ok(Ok(())),
            Err(ContractError::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => Err(error),
            Err(error) => Ok(Err(refusal(error))),
        }
    }
}
/// The K5 contracts word the owner's `WriteError` as fields
/// (`relationship_operations`); this reads them back.
fn refusal(error: ContractError) -> WriteError {
    match error {
        ContractError::NotFound | ContractError::Backend(Error::NotFound) => WriteError::NotFound,
        ContractError::Forbidden => WriteError::Access(Error::Forbidden),
        ContractError::InvalidInput(fields) => {
            if fields.contains_key("version") {
                WriteError::Stale
            } else if fields.contains_key("source_organisation_id") {
                WriteError::Archived
            } else if fields.contains_key("id") {
                WriteError::InUse
            } else {
                WriteError::Invalid(
                    fields
                        .iter()
                        .flat_map(|(field, messages)| {
                            let field = [
                                "code",
                                "name",
                                "inverse_name",
                                "role_id",
                                "target",
                                "target_kind",
                                "target_id",
                                "effective_from",
                                "effective_to",
                                "retired_on",
                            ]
                            .into_iter()
                            .find(|known| known == field)
                            .unwrap_or("base");
                            messages
                                .iter()
                                .map(move |message| FieldError::new(field, message.clone()))
                        })
                        .collect(),
                )
            }
        }
        ContractError::Backend(error) => WriteError::Access(error),
        _ => WriteError::Access(Error::Internal),
    }
}
/// A form's optional calendar days, as the contracts take them.
fn days(input: &mut Value, dates: &EffectiveDates) {
    if let Some(from) = dates.from() {
        input["effective_from"] = json!(from.as_str());
    }
    if let Some(to) = dates.to() {
        input["effective_to"] = json!(to.as_str());
    }
}
impl RelationshipPages {
    fn shared(&self) -> Arc<Shared> {
        Arc::new(Shared {
            company: self.company.clone(),
            records: self.records.clone(),
            contracts: self.contracts.clone(),
        })
    }
    async fn state(
        &self,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Box<dyn LiveState<Scope, Error>>> {
        request.scope.ok_or(Error::Unauthorized)?;
        let id = |key: &str| {
            request
                .path
                .get(key)
                .and_then(|v| v.parse().ok())
                .filter(|id: &i64| *id > 0)
                .ok_or(Error::Invalid)
        };
        Ok(match request.operation {
            "roles" => Box::new(RolesPage {
                shared: self.shared(),
                columns: KeptColumns::later(
                    self.views.clone(),
                    "core-company-relationship-roles",
                    role_columns()?,
                    &HashMap::new(),
                ),
                include_retired: false,
                modal: None,
                pending_retire: None,
                flash: Flash::default(),
            }),
            "company" => Box::new(LinksPage {
                shared: self.shared(),
                company: OrganisationId::new(id("id")?).map_err(|_| Error::Invalid)?,
                framed: request.framed,
                columns: KeptColumns::later(
                    self.views.clone(),
                    "core-company-relationships",
                    link_columns("company-relationships", true)?,
                    request.query,
                ),
                list: ListState::parse(request.query, SPEC.clone()).map_err(|_| Error::Internal)?,
                modal: None,
                pending_unlink: None,
                flash: Flash::default(),
            }),
            "panel" => {
                let panel = request
                    .path
                    .get("panel")
                    .filter(|id| !id.is_empty() && id.len() <= 128)
                    .ok_or(Error::Invalid)?
                    .clone();
                // `kind` + `id` is this module's own host; `kinds: person` +
                // `person_id` is how Person's detail page names its record.
                let kind = request.path.get("kind").map(String::as_str);
                let kinds = request.path.get("kinds").map(String::as_str);
                let party = match (kind, kinds) {
                    (Some("organisation"), None) => PartyId::Organisation(
                        OrganisationId::new(id("id")?).map_err(|_| Error::Invalid)?,
                    ),
                    (Some("person"), None) => {
                        PartyId::Person(PersonId::new(id("id")?).map_err(|_| Error::Invalid)?)
                    }
                    (None, Some("person")) => PartyId::Person(
                        PersonId::new(id("person_id")?).map_err(|_| Error::Invalid)?,
                    ),
                    _ => return Err(Error::Invalid),
                };
                if request.path.len() > 4 || !request.query.is_empty() {
                    return Err(Error::Invalid);
                }
                Box::new(Panel {
                    shared: self.shared(),
                    framed: request.framed,
                    columns: KeptColumns::later(
                        self.views.clone(),
                        "core-company-relationship-panel",
                        link_columns(&format!("{panel}-table"), false)?,
                        &HashMap::new(),
                    ),
                    list: ListState::parse(&HashMap::new(), SPEC.clone())
                        .map_err(|_| Error::Internal)?,
                    id: panel,
                    party,
                })
            }
            _ => return Err(Error::NotFound),
        })
    }
}
/// The line under the page title, shared with `Page::description` so page search matches it.
const ROLES_DESCRIPTION: &str =
    "A relationship role says how two parties are linked, such as vendor or customer.";
impl page::Page<Scope, Error> for RelationshipPages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "roles").then_some(ROLES_DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "roles" => Some("Relationship roles"),
            "company" => Some("Relationships"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if request.operation == "panel" {
                return Err(Error::NotFound);
            }
            let mut state = self.state(&request).await?;
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let body = state
                .update(LiveRequest {
                    db: request.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            // The relationships page is titled after its company.
            let title = match request.operation {
                "company" => {
                    let id: i64 = request
                        .path
                        .get("id")
                        .and_then(|v| v.parse().ok())
                        .ok_or(Error::Invalid)?;
                    let client = request.db.get().await?;
                    organisation::heading(&**client, scope, id)
                        .await?
                        .map(|company| format!("{} — Relationships", company.name))
                }
                _ => None,
            };
            Ok(PageBody {
                html: body.html,
                live: true,
                title,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move { Ok(Some(self.state(&request).await?)) })
    }
}

fn render(value: &impl Template) -> Result<Html> {
    Html::render(value).map_err(|_| Error::Internal)
}
async fn allowed(client: &impl GenericClient, scope: &Scope, key: &str) -> Result<bool> {
    match bilibi_authz::authorize_key(client, scope, key).await {
        Ok(()) => Ok(true),
        Err(Error::Forbidden) => Ok(false),
        Err(e) => Err(e),
    }
}
/// Whether this actor may change `company` now: reach over it, and the
/// company unarchived. The same two checks guard every write's opening.
async fn writable(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
) -> Result<Writable> {
    match organisation::authorize_record_target(client, scope, company, UPDATE).await {
        Ok(_) => {}
        Err(Error::Forbidden) => return Ok(Writable::Forbidden),
        Err(e) => return Err(e),
    }
    match organisation::require_writable(client, scope, company, false).await {
        Ok(_) => Ok(Writable::Yes),
        Err(WriteError::Archived) => Ok(Writable::Archived),
        Err(WriteError::NotFound) => Err(Error::NotFound),
        Err(WriteError::Access(e)) => Err(e),
        Err(_) => Err(Error::Internal),
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Writable {
    Yes,
    Forbidden,
    Archived,
}

/// The page's flash: one success or one error at a time, cleared by the next
/// intent, rendered through the shared flash group and inside an open dialog.
#[derive(Default)]
struct Flash {
    success: String,
    error: String,
}
impl Flash {
    fn map(&self) -> FlashMap<'_> {
        FlashMap {
            success: &self.success,
            error: &self.error,
            ..FlashMap::default()
        }
    }
    fn render(&self) -> Result<Html> {
        render(&FlashGroup {
            id: "flash-group",
            flash: self.map(),
        })
    }
    fn error(&mut self, message: impl Into<String>) {
        self.success.clear();
        self.error = message.into();
    }
    fn success(&mut self, message: impl Into<String>) {
        self.error.clear();
        self.success = message.into();
    }
    fn clear(&mut self) {
        self.success.clear();
        self.error.clear();
    }
}
/// Access errors other than denial propagate; `Unauthorized` ends the page.
fn access(error: Error, flash: &mut Flash) -> Result<()> {
    match error {
        Error::Forbidden => {
            flash.error(super::admin_denied());
            Ok(())
        }
        Error::Refused(message) => {
            flash.error(message);
            Ok(())
        }
        other => Err(other),
    }
}

async fn has_assignable_role(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<bool> {
    for code in crate::relationship_roles::active_codes(client, scope).await? {
        if crate::relationships::may_manage_role(client, scope, &code).await? {
            return Ok(true);
        }
    }
    Ok(false)
}
/// A form's or button's values, without the event name.
fn values_of(value: &Value) -> Result<HashMap<String, String>> {
    let mut values =
        bilibi_ui::params::string_values_checked(value, bilibi_ui::params::FIELD_LIMIT)
            .map_err(Error::refused)?;
    values.remove("type");
    Ok(values)
}
fn get<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}
fn errors_for(errors: &[FieldError], field: &str) -> Vec<String> {
    let label = match field {
        "code" => "Code",
        "name" => "Label",
        "inverse_name" => "Inverse label",
        "target" => "Related party",
        "role_id" => "Relationship role",
        "effective_from" => "Effective from",
        "effective_to" => "Effective to",
        _ => "",
    };
    errors
        .iter()
        .filter(|e| e.field == field)
        .map(|e| bilibi_ui::error_sentence(label, &e.message))
        .collect()
}
fn page(id: &str, variant: PageVariant, body: Html) -> Result<String> {
    Ok(render(&Page {
        id,
        variant,
        body,
        ..Page::default()
    })?
    .as_str()
    .to_owned())
}

#[derive(Template)]
#[template(
    source = r#"<code class="text-xs font-medium">{{ text }}</code>"#,
    ext = "html"
)]
struct CodeCell<'a> {
    text: &'a str,
}
#[derive(Template)]
#[template(
    source = r#"<span class="{{ class }}">{{ text }}</span>"#,
    ext = "html"
)]
struct TextCell<'a> {
    class: &'a str,
    text: &'a str,
}
#[derive(Template)]
#[template(
    source = r#"<div class="flex items-center gap-2">{{ body }}</div>"#,
    ext = "html"
)]
struct Actions {
    body: Html,
}
#[derive(Template)]
#[template(source = r#"<div id="{{ id }}">{{ body }}</div>"#, ext = "html")]
struct PanelRoot<'a> {
    id: &'a str,
    body: Html,
}
#[derive(Template)]
#[template(source = r#"<div class="{{ class }}">{{ body }}</div>"#, ext = "html")]
struct Wrap<'a> {
    class: &'a str,
    body: Html,
}
#[derive(Template)]
#[template(
    source = r#"<button type="button" id="{{ id }}" data-event="{{ event }}" data-id="{{ record }}" class="text-xs text-ink-subtle hover:text-ink hover:underline">{{ label }}</button>"#,
    ext = "html"
)]
struct TextAction<'a> {
    id: String,
    event: &'a str,
    record: i64,
    label: &'a str,
}
fn format_date(date: &CalendarDate) -> Result<String> {
    let parsed = date.as_str().parse().map_err(|_| Error::Internal)?;
    Ok(bilibi_datetime::DisplayContext::anonymous().render_date(parsed))
}
fn status(kind: BadgeKind, text: &str) -> Result<Html> {
    render(&Badge::status(kind, text))
}

// ---------------------------------------------------------------------------
// The relationship-role catalog.
