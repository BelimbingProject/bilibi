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
use bilibi_menu::{MenuItem, Requirement};
use bilibi_module_registry::{
    contributions::{
        Access, Embed, EmbedContext, Method, Moved, PageWrites, Pending, Route, EMBEDS, MOVED,
        PAGE_WRITES, ROUTES,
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
    Card, Choice, ConfirmDialog, CreateButton, Field, FilterToolbar, FlashGroup, FlashMap, FlexRow,
    FlexTable, Header, Html, IconButton, IconKind, InputKind, ListColumns, ListSpec, ListState,
    Modal, Page, PageCounts, PageVariant, Pagination, RadioGroup, RecordLink, RecordPicker,
    RowMode, SectionHeading, StatusKind, TableEmpty, Toggle, ToolbarControl,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};
use tokio_postgres::GenericClient;

bilibi_table_columns::table_columns! { "core/company",
    static ROLES = bilibi_table_columns::TableColumns::new("company_relationship_roles")
        .labels(&[("retired_on", "Retired on")])
        .shown(&[("retired_on", "status")]);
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
const FORBIDDEN: &str = "You do not have permission to change company administration data.";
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
    Contribution::new(MOVED, "core/company.relationship-roles", provenance!(), &Moved {
        from: "/companies/relationship-roles", to: "/companies/relationship-types",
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
        "Relationship Roles",
        "/companies/relationship-types"
    )
    .under("admin.company")
    .requires(Requirement::Capability(LIST))
    .order(30)
);

/// The page service (`core/company.relationship_pages`).
pub struct RelationshipPages {
    pub company: Arc<CompanyService>,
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
                columns: role_columns()?,
                include_retired: false,
                modal: None,
                pending_retire: None,
                flash: Flash::default(),
            }),
            "company" => Box::new(LinksPage {
                shared: self.shared(),
                company: OrganisationId::new(id("id")?).map_err(|_| Error::Invalid)?,
                framed: request.framed,
                columns: link_columns("company-relationships", true)?,
                list: ListState::parse(request.query, SPEC.clone()).map_err(|_| Error::Internal)?,
                history: false,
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
                    columns: link_columns(&format!("{panel}-table"), false)?,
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
            "roles" => Some("Relationship Roles"),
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
    match organisation::authorize_target(client, scope, company, UPDATE).await {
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
            flash.error(FORBIDDEN);
            Ok(())
        }
        other => Err(other),
    }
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
#[derive(Template)]
#[template(
    source = r#"<form id="{{ id }}" data-event="{{ event }}"{% if !submit_event.is_empty() %} data-change data-submit-event="{{ submit_event }}"{% endif %} class="ui-before ui-form">{% for field in fields %}{{ field }}{% endfor %}<div class="ui-before flex justify-end gap-2">{{ cancel }}{{ save }}</div></form>"#,
    ext = "html"
)]
/// `submit_event` names a validating form's submission (`phx-submit` beside `phx-change`). Neither event is `save`, which the
/// transport reserves for the inline-edit shape.
struct Form<'a> {
    id: &'a str,
    event: &'a str,
    submit_event: &'a str,
    fields: Vec<Html>,
    cancel: Html,
    save: Html,
}
fn form_buttons(save_disabled: bool) -> Result<(Html, Html)> {
    Ok((
        render(&Button {
            id: "relationship-form-cancel",
            event: "close_modal",
            button_type: "button",
            body: Html::text("Cancel"),
            ..Button::default()
        })?,
        render(&Button {
            id: "relationship-form-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Saving…",
            disabled: save_disabled,
            body: Html::text("Save"),
            ..Button::default()
        })?,
    ))
}
#[derive(Template)]
#[template(
    source = r#"<div class="inline-flex items-center gap-2"><label for="{{ id }}" class="text-xs font-medium text-ink-muted">{{ label }}</label>{{ toggle }}</div>"#,
    ext = "html"
)]
struct LabeledToggle<'a> {
    id: &'a str,
    label: &'a str,
    toggle: Html,
}
fn labeled_toggle(id: &str, label: &str, on: bool, event: &str) -> Result<Html> {
    render(&LabeledToggle {
        id,
        label,
        toggle: render(&Toggle {
            on,
            label,
            id,
            event,
            ..Toggle::default()
        })?,
    })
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

fn role_columns() -> Result<ListColumns> {
    // columns: ROLES
    ListColumns::mount(
        "relationship-types",
        vec![
            BuiltinColumn::new("code", "Code"),
            BuiltinColumn::new("name", "Label"),
            BuiltinColumn::new("inverse_name", "Inverse label"),
            BuiltinColumn::new("status", "Status"),
        ],
    )
    .map_err(|_| Error::Internal)
}
struct RoleModal {
    editing: Option<RelationshipRole>,
    values: HashMap<String, String>,
    errors: Vec<FieldError>,
}
struct RolesPage {
    shared: Arc<Shared>,
    columns: ListColumns,
    include_retired: bool,
    modal: Option<RoleModal>,
    pending_retire: Option<RelationshipRole>,
    flash: Flash,
}
#[derive(Template)]
#[template(
    source = r#"{{ badge }}{% if let Some(since) = since %}<span class="block text-xs text-ink-subtle">since {{ since }}</span>{% endif %}"#,
    ext = "html"
)]
struct RoleStatus<'a> {
    badge: Html,
    since: Option<&'a str>,
}
fn role_row(role: &RelationshipRole, mode: RowMode, can_update: bool) -> Result<FlexRow> {
    let id = role.id.get();
    let mut row = FlexRow::new(id.to_string());
    row.dom_id = Some(format!("relationship-role-{id}"));
    let since = role
        .retired_on
        .as_ref()
        .filter(|_| mode == RowMode::Normal)
        .map(format_date)
        .transpose()?;
    row = row
        .slot("code", render(&CodeCell { text: &role.code })?)
        .slot(
            "name",
            render(&TextCell {
                class: "font-medium text-ink-strong",
                text: &role.name,
            })?,
        )
        .slot(
            "inverse_name",
            render(&TextCell {
                class: "text-sm text-ink",
                text: &role.inverse_name,
            })?,
        )
        .slot(
            "status",
            render(&RoleStatus {
                badge: if role.retired() {
                    status(BadgeKind::Neutral, "retired")?
                } else {
                    status(BadgeKind::Success, "active")?
                },
                since: since.as_deref(),
            })?,
        );
    if can_update {
        let mut actions = Html::EMPTY;
        if !role.retired() {
            actions.push(&render(&TextAction {
                id: format!("retire-relationship-role-{id}"),
                event: "request_retire",
                record: id,
                label: "Retire",
            })?);
        }
        let label = format!("Edit {}", role.name);
        let dom = format!("edit-relationship-role-{id}");
        let value = id.to_string();
        let mut edit = IconButton::edit(&label);
        edit.id = &dom;
        edit.event = "edit";
        edit.name = "id";
        edit.value = &value;
        actions.push(&render(&edit)?);
        row.actions = render(&Actions { body: actions })?;
    }
    Ok(row)
}
impl RolesPage {
    async fn draw(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        let can_create = bilibi_authz::holds(&**client, scope, CREATE).await?;
        let can_update = bilibi_authz::holds(&**client, scope, UPDATE).await?;
        let roles = self
            .shared
            .company
            .relationship_roles(db, scope, self.include_retired)
            .await?;
        let mut html = self.flash.render()?;
        let mut actions = render(&BackLink {
            id: "relationship-types-back",
            href: "/companies",
            title: "Back to companies",
            ..BackLink::default()
        })?;
        if can_create {
            actions.push(&render(&CreateButton {
                noun: "Relationship Role",
                id: "new-relationship-role-btn",
                event: "new",
                button_type: "button",
                ..CreateButton::default()
            })?);
        }
        html.push(&render(&Header {
            title: Html::text("Relationship Roles"),
            subtitle: ROLES_DESCRIPTION,
            actions: render(&Wrap {
                class: "flex flex-wrap items-center gap-2 sm:gap-3",
                body: actions,
            })?,
            ..Header::default()
        })?);
        html.push(&render(&Wrap {
            class: "ui-after flex flex-wrap items-center gap-2",
            body: labeled_toggle(
                "relationship-types-retired",
                "Show retired",
                self.include_retired,
                "toggle_retired",
            )?,
        })?);
        let rows = roles
            .iter()
            .map(|role| role_row(role, self.columns.mode(), can_update))
            .collect::<Result<Vec<_>>>()?;
        ROLES
            .load(
                db,
                scope,
                &mut self.columns,
                roles.iter().map(|role| role.id.get()),
            )
            .await?;
        let mut table = FlexTable::new("relationship-types", self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut table);
        table.caption = "Relationship Roles";
        table.framed = false;
        table.actions = can_update;
        if roles.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(if self.include_retired {
                "No relationship roles defined yet."
            } else {
                "No active relationship roles. Turn on Show retired to see retired ones."
            })));
        }
        html.push(&render(&Card {
            id: "relationship-types-card",
            inner_class: "p-0",
            body: render(&table)?,
            ..Card::default()
        })?);
        if let Some(modal) = &self.modal {
            html.push(&self.role_modal(modal)?);
        } else if let Some(role) = &self.pending_retire {
            let consequence = format!(
                "Relationship role “{}” will be permanently retired.",
                role.name
            );
            let detail = format!(
                "This cannot be undone, and the code “{}” cannot be reused. New relationships cannot use this role; existing relationships keep it in their history.",
                role.code
            );
            html.push(&render(
                &(ConfirmDialog {
                    id: "retire-relationship-role-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: "Retire",
                    working: "Retiring…",
                    confirm_event: "retire",
                    cancel_event: "cancel_retire",
                }
                .destructive()),
            )?);
        }
        Ok(LiveBody {
            html: page("relationship-types-index", PageVariant::List, html)?,
            rows: 1,
            ..LiveBody::default()
        })
    }
    fn role_modal(&self, modal: &RoleModal) -> Result<Html> {
        let value = |key: &str| modal.values.get(key).cloned().unwrap_or_default();
        let mut fields = Vec::new();
        let mut code = Field::named("code")
            .id("relationship-role-code")
            .label("Code")
            .placeholder("e.g. vendor, reseller")
            .hint("Lowercase letters, digits, '_', '-' and '.'; fixed once created.")
            .errors(errors_for(&modal.errors, "code"))
            .required();
        code = match &modal.editing {
            Some(role) => code.value(&role.code).disabled(),
            None => code.value(value("code")),
        };
        fields.push(render(&code)?);
        for (key, label, placeholder, hint) in [
            (
                "name",
                "Label",
                "e.g. Vendor",
                "What the related party is to this company.",
            ),
            (
                "inverse_name",
                "Inverse label",
                "e.g. Customer",
                "What this company is to the related party.",
            ),
        ] {
            fields.push(render(
                &Field::named(key)
                    .id(format!("relationship-role-{}", key.replace('_', "-")))
                    .label(label)
                    .placeholder(placeholder)
                    .hint(hint)
                    .value(match &modal.editing {
                        Some(role) if !modal.values.contains_key(key) => {
                            if key == "name" {
                                role.name.clone()
                            } else {
                                role.inverse_name.clone()
                            }
                        }
                        _ => value(key),
                    })
                    .attr("maxlength", "160")
                    .errors(errors_for(&modal.errors, key))
                    .required(),
            )?);
        }
        let (cancel, save) = form_buttons(false)?;
        let body = render(&Form {
            id: "relationship-role-form",
            event: "save_role",
            submit_event: "",
            fields,
            cancel,
            save,
        })?;
        let (title, description) = match &modal.editing {
            Some(_) => (
                "Edit Relationship Role",
                "Renaming keeps the code and existing relationships.",
            ),
            None => (
                "New Relationship Role",
                "Add a way a company can relate to another company or a person.",
            ),
        };
        render(&Modal {
            id: "relationship-role-modal",
            title,
            description,
            cancel_event: "close_modal",
            flash: Some(self.flash.map()),
            body,
            ..Modal::default()
        })
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let kind = get(value, "type");
        if kind != "grid" {
            self.flash.clear();
        }
        match kind {
            "grid" => {
                self.columns.handle(&values_of(value)?);
            }
            "toggle_retired" => self.include_retired = !self.include_retired,
            "new" => {
                let client = db.get().await?;
                if !allowed(&**client, scope, CREATE).await? {
                    return access(Error::Forbidden, &mut self.flash);
                }
                self.modal = Some(RoleModal {
                    editing: None,
                    values: HashMap::new(),
                    errors: Vec::new(),
                });
            }
            "edit" => {
                let client = db.get().await?;
                if !allowed(&**client, scope, UPDATE).await? {
                    return access(Error::Forbidden, &mut self.flash);
                }
                db.release();
                match self
                    .shared
                    .company
                    .relationship_role(db, scope, role_id(value)?)
                    .await
                {
                    Ok(role) => {
                        self.modal = Some(RoleModal {
                            editing: Some(role),
                            values: HashMap::new(),
                            errors: Vec::new(),
                        })
                    }
                    Err(Error::NotFound) => self.flash.error("Relationship role not found."),
                    Err(e) => return access(e, &mut self.flash),
                }
            }
            "close_modal" => self.modal = None,
            "save_role" => {
                let Some(modal) = self.modal.as_mut() else {
                    return Ok(());
                };
                modal.values = values_of(value)?;
                let text = |key: &str| modal.values.get(key).cloned().unwrap_or_default();
                match &modal.editing {
                    Some(role) => {
                        let input = json!({"role_id": role.id.get(), "version": role.version, "name": text("name"), "inverse_name": text("inverse_name")});
                        match self
                            .shared
                            .write(db, scope, credential, "save_role", "core.company.relationship_role.update", input)
                            .await?
                        {
                            Ok(()) => {
                                self.modal = None;
                                self.flash.success("Relationship role updated.");
                            }
                            Err(WriteError::Stale) => self.flash.error(
                                "The role changed since it was opened. Close the dialog and try again.",
                            ),
                            Err(WriteError::NotFound) => {
                                self.modal = None;
                                self.flash.error("Relationship role not found.");
                            }
                            Err(WriteError::Invalid(errors)) => modal.errors = errors,
                            Err(WriteError::Access(e)) => return access(e, &mut self.flash),
                            Err(_) => self.flash.error("Could not update the relationship role."),
                        }
                    }
                    None => {
                        let input = json!({"code": text("code"), "name": text("name"), "inverse_name": text("inverse_name")});
                        match self
                            .shared
                            .write(
                                db,
                                scope,
                                credential,
                                "save_role",
                                "core.company.relationship_role.create",
                                input,
                            )
                            .await?
                        {
                            Ok(()) => {
                                self.modal = None;
                                self.flash.success("Relationship role created.");
                            }
                            Err(WriteError::Invalid(errors)) => modal.errors = errors,
                            Err(WriteError::Access(e)) => return access(e, &mut self.flash),
                            Err(_) => self.flash.error("Could not create the relationship role."),
                        }
                    }
                }
            }
            "request_retire" => {
                let client = db.get().await?;
                if !allowed(&**client, scope, UPDATE).await? {
                    return access(Error::Forbidden, &mut self.flash);
                }
                db.release();
                match self
                    .shared
                    .company
                    .relationship_role(db, scope, role_id(value)?)
                    .await
                {
                    Ok(role) if role.retired() => self
                        .flash
                        .error("That relationship role is already retired."),
                    Ok(role) => self.pending_retire = Some(role),
                    Err(Error::NotFound) => self.flash.error("Relationship role not found."),
                    Err(e) => return access(e, &mut self.flash),
                }
            }
            "cancel_retire" => self.pending_retire = None,
            "retire" => {
                let Some(role) = self.pending_retire.take() else {
                    return Ok(());
                };
                let input = json!({"role_id": role.id.get(), "version": role.version});
                match self
                    .shared
                    .write(
                        db,
                        scope,
                        credential,
                        "retire",
                        "core.company.relationship_role.retire",
                        input,
                    )
                    .await?
                {
                    Ok(()) => self.flash.success(
                        "Relationship role retired. Existing relationships keep it as history.",
                    ),
                    Err(WriteError::Stale) => self
                        .flash
                        .error("The role changed since it was opened. Reload and try again."),
                    Err(WriteError::NotFound) => self.flash.error("Relationship role not found."),
                    Err(WriteError::Invalid(_)) => self
                        .flash
                        .error("That relationship role is already retired."),
                    Err(WriteError::Access(e)) => return access(e, &mut self.flash),
                    Err(_) => self.flash.error("Could not retire the relationship role."),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}
fn role_id(value: &Value) -> Result<RelationshipRoleId> {
    RelationshipRoleId::new(get(value, "id").parse().map_err(|_| Error::Invalid)?)
        .map_err(|_| Error::Invalid)
}
fn link_id(value: &Value) -> Result<RelationshipId> {
    RelationshipId::new(get(value, "id").parse().map_err(|_| Error::Invalid)?)
        .map_err(|_| Error::Invalid)
}
impl LiveState<Scope, Error> for RolesPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                self.event(request.db, request.scope, request.credential, value)
                    .await?;
            }
            self.draw(request.db, request.scope).await
        })
    }
}

// ---------------------------------------------------------------------------
// A company's relationships, and the Relationships card of a record page.

// The date editor also supplies the panel's columns.
use super::link_fields;

/// The built-ins; the first names the related party, which the party
/// model lets be a person.
fn link_columns(id: &str, page: bool) -> Result<ListColumns> {
    let columns = if page {
        vec![
            BuiltinColumn::new("other", "Related Party"),
            BuiltinColumn::new("direction", "Direction"),
            BuiltinColumn::new("role", "Relationship Role"),
            BuiltinColumn::new("effective", "Effective Period"),
            BuiltinColumn::new("status", "Status"),
        ]
    } else {
        vec![
            BuiltinColumn::new("other", "Party"),
            BuiltinColumn::new("role", "Relationship Role"),
            BuiltinColumn::new("direction", "Direction"),
            BuiltinColumn::new("effective", "Effective"),
            BuiltinColumn::new("status", "Status"),
        ]
    };
    // columns: LINKS
    ListColumns::mount(id, columns)
        .map(|columns| columns.with_record_fields(link_fields::ALL.iter().copied()))
        .map_err(|_| Error::Internal)
}
/// The page header whose subtitle is the company's code, as the source sets
/// it in monospace.
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::header(subtitle_html=code, actions=header_actions) %}{{ title }}{% endcall %}"#,
    ext = "html"
)]
struct CodeHeader {
    title: Html,
    code: Html,
    header_actions: Html,
}
#[derive(Template)]
#[template(
    source = r#"{{ name }}{% if let Some(code) = code %}<code class="block text-xs text-ink-subtle">{{ code }}</code>{% elif person %}<span class="block text-xs text-ink-subtle">Person</span>{% endif %}"#,
    ext = "html"
)]
struct PartyCell<'a> {
    name: Html,
    code: Option<&'a str>,
    person: bool,
}
#[derive(Template)]
#[template(
    source = r#"<span class="font-medium">{{ label }}</span>{% if retired %} <span class="text-xs text-ink-subtle">(role retired)</span>{% endif %}"#,
    ext = "html"
)]
struct RoleCell<'a> {
    label: &'a str,
    retired: bool,
}
#[derive(Template)]
#[template(
    source = r#"<span class="text-xs tabular-nums text-ink-subtle">{{ from }} → {{ to }}</span>"#,
    ext = "html"
)]
struct PeriodCell<'a> {
    from: &'a str,
    to: &'a str,
}
fn period(entry: &Entry) -> Result<Html> {
    let from = match entry.relationship.dates.from() {
        Some(date) => format_date(date)?,
        None => "Always".to_owned(),
    };
    let to = match entry.relationship.dates.to() {
        Some(date) => format_date(date)?,
        None => "Present".to_owned(),
    };
    render(&PeriodCell {
        from: &from,
        to: &to,
    })
}
fn date_cell(date: Option<&CalendarDate>) -> Result<bilibi_ui::Cell> {
    let Some(date) = date else {
        return Ok(bilibi_ui::Cell::text("—"));
    };
    Ok(bilibi_ui::Cell::date(date.as_str(), &format_date(date)?))
}

/// The active/inactive judgment, with the history states the party
/// model keeps: an unlinked link and one whose dates are over or not yet.
fn link_status(entry: &Entry) -> Result<Html> {
    let link = &entry.relationship;
    if link.unlinked() {
        status(BadgeKind::Neutral, "unlinked")
    } else if link.current {
        status(BadgeKind::Success, "active")
    } else {
        status(BadgeKind::Neutral, "inactive")
    }
}
/// One link as a row; `actions` adds the edit, end and unlink controls
/// (the administration page).
fn link_row(
    entry: &Entry,
    mode: RowMode,
    can_view_person: bool,
    workspace: bool,
    actions: bool,
) -> Result<FlexRow> {
    let id = entry.relationship.id.get();
    let mut row = FlexRow::new(id.to_string());
    row.dom_id = Some(format!("company-relationship-{id}"));
    let name = match entry.other {
        PartyId::Organisation(other) => {
            let href = format!("/companies/{}", other.get());
            let record_id = other.get().to_string();
            render(&RecordLink {
                workspace,
                kind: "core/company",
                record_id: &record_id,
                href: &href,
                class: "font-medium text-action hover:underline",
                body: Html::text(&entry.other_name),
            })?
        }
        PartyId::Person(other) if can_view_person => {
            let href = format!("/contacts/{}", other.get());
            let record_id = other.get().to_string();
            render(&RecordLink {
                workspace,
                kind: "core/person",
                record_id: &record_id,
                href: &href,
                class: "font-medium text-action hover:underline",
                body: Html::text(&entry.other_name),
            })?
        }
        PartyId::Person(_) => render(&TextCell {
            class: "font-medium text-ink-strong",
            text: &entry.other_name,
        })?,
    };
    row = row
        .slot(
            "other",
            render(&PartyCell {
                name,
                code: entry
                    .other_code
                    .as_deref()
                    .filter(|_| mode == RowMode::Normal),
                person: matches!(entry.other, PartyId::Person(_)) && mode == RowMode::Normal,
            })?,
        )
        .slot(
            "direction",
            match entry.direction {
                Direction::Outgoing => status(BadgeKind::Plain, "Outgoing")?,
                Direction::Incoming => status(BadgeKind::Neutral, "Incoming")?,
            },
        )
        .slot(
            "role",
            render(&RoleCell {
                label: &entry.label,
                retired: entry.role.retired(),
            })?,
        )
        .slot("effective", period(entry)?)
        .cell(
            "effective_from",
            date_cell(entry.relationship.dates.from())?,
        )
        .cell("effective_to", date_cell(entry.relationship.dates.to())?)
        .slot("status", link_status(entry)?);
    if actions && !entry.relationship.unlinked() {
        let value = id.to_string();
        let edit_id = format!("edit-rel-{id}");
        let mut edit = IconButton::edit("Edit relationship dates");
        edit.id = &edit_id;
        edit.event = "edit";
        edit.name = "id";
        edit.value = &value;
        let unlink_id = format!("unlink-rel-{id}");
        let mut unlink = IconButton::new("unlink", "Unlink relationship");
        unlink.id = &unlink_id;
        unlink.kind = IconKind::Danger;
        unlink.event = "request_unlink";
        unlink.name = "id";
        unlink.value = &value;
        let mut body = render(&edit)?;
        let end_id = format!("end-rel-{id}");
        let mut end = IconButton::new("stop", "End relationship");
        end.id = &end_id;
        end.event = "end";
        end.name = "id";
        end.value = &value;
        body.push(&render(&end)?);
        body.push(&render(&unlink)?);
        row.actions = render(&Actions { body })?;
    }
    Ok(row)
}
fn link_table<'a>(
    columns: &'a ListColumns,
    rows: Vec<FlexRow>,
    caption: &'a str,
    actions: bool,
    empty: &str,
) -> FlexTable<'a> {
    let mut table = FlexTable::new(&columns.id, columns.flex_columns(), rows);
    columns.apply_to(&mut table);
    table.caption = caption;
    table.framed = false;
    table.actions = actions;
    if table.rows.is_empty() {
        table.empty = Some(TableEmpty::Content(Html::text(empty)));
    }
    table
}

/// The related party of a new link is found by name on the server (Base
/// Records, under the reader's own permissions), so a tenant with any number
/// of companies or people can link each of them.
const PARTY_FORM: &str = "relationship";
const PARTY_SEARCH: &str = "relationship[party_search]";
struct LinkModal {
    editing: Option<Entry>,
    ending: bool,
    values: HashMap<String, String>,
    errors: Vec<FieldError>,
    roles: Vec<Choice>,
    /// The typed search, its hits and the chosen related party.
    query: String,
    hits: Vec<Hit>,
    chosen: Option<Resolved>,
}
impl LinkModal {
    /// The record kind the radio asks for.
    fn kind(&self) -> &'static str {
        if self.values.get("target_kind").map(String::as_str) == Some("person") {
            "person"
        } else {
            "company"
        }
    }
}
struct LinksPage {
    shared: Arc<Shared>,
    company: OrganisationId,
    framed: bool,
    columns: ListColumns,
    list: ListState,
    history: bool,
    modal: Option<LinkModal>,
    pending_unlink: Option<Entry>,
    flash: Flash,
}
impl LinksPage {
    async fn roles(&self, db: &Db, scope: &Scope) -> Result<Vec<Choice>> {
        Ok(self
            .shared
            .company
            .relationship_roles(db, scope, false)
            .await?
            .into_iter()
            .map(|role| Choice::new(role.name, role.id.get().to_string()))
            .collect())
    }
    async fn links(&self, db: &Db, scope: &Scope) -> Result<Links> {
        self.shared
            .company
            .company_relationships(
                db,
                scope,
                self.company,
                self.history,
                &self.list.search,
                window(&self.list),
            )
            .await
    }
    async fn draw(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        let company = organisation::heading(&**client, scope, self.company.get())
            .await?
            .ok_or(Error::NotFound)?;
        let writable = writable(&**client, scope, self.company.get()).await?;
        let can_view_person = bilibi_authz::holds(&**client, scope, bilibi_person::VIEW).await?;
        let can_update = writable == Writable::Yes;
        // A search the owner refuses (too long, or too many linked people to
        // search by name) shows why in place of the rows.
        let (mut links, refusal) = match self.links(db, scope).await {
            Ok(links) => (links, None),
            Err(Error::Refused(message)) => (
                Links {
                    entries: Vec::new(),
                    total: 0,
                },
                Some(message),
            ),
            Err(error) => return Err(error),
        };
        if self
            .list
            .clamp_to_last_page((links.total as u64).div_ceil(self.list.page_size), true)
        {
            links = self.links(db, scope).await?;
        }
        let entries = &links.entries;
        let title = format!("{} — Relationships", company.name);
        let back_title = format!("Back to {}", company.name);
        let mut html = self.flash.render()?;
        html.push(&render(&CodeHeader {
            title: Html::text(&title),
            code: render(&CodeCell {
                text: &company.code,
            })?,
            header_actions: render(&BackLink {
                id: "relationships-back",
                href: &format!("/companies/{}", company.id.get()),
                title: &back_title,
                ..BackLink::default()
            })?,
        })?);
        if writable == Writable::Archived {
            html.push(&render(&Alert {
                kind: StatusKind::Warning,
                id: "company-archived",
                class: "ui-before",
                body: Html::text("This company is archived and read-only."),
            })?);
        }
        let mut actions = labeled_toggle(
            "relationships-history",
            "Show history",
            self.history,
            "toggle_history",
        )?;
        if can_update {
            actions.push(&render(&Button {
                id: "add-rel-btn",
                event: "new",
                button_type: "button",
                variant: ButtonVariant::Primary,
                body: Html::text("Add Relationship"),
                ..Button::default()
            })?);
        }
        let mut body = render(&Wrap {
            class: "ui-inset pb-2 sm:pb-2",
            body: render(&SectionHeading {
                id: "company-relationships-heading",
                title: "Relationships",
                count: Some(links.total as usize),
                actions: render(&Wrap {
                    class: "flex items-center gap-2",
                    body: actions,
                })?,
                ..SectionHeading::default()
            })?,
        })?;
        body.push(&render(&FilterToolbar::new(
            "company-relationships-filters",
            vec![ToolbarControl::search(
                "company-relationships-search",
                "search",
                "Search relationships",
                &self.list.search,
                "Search by company or person name...",
            )],
        ))?);
        if let Some(message) = &refusal {
            body.push(&render(&Alert {
                kind: StatusKind::Warning,
                id: "company-relationships-search-refused",
                class: "ui-after mx-5 sm:mx-6",
                body: Html::text(message),
            })?);
        }
        let ids = entries.iter().map(|entry| entry.relationship.id.get());
        LINKS.load(db, scope, &mut self.columns, ids).await?;
        let rows = entries
            .iter()
            .map(|entry| {
                link_row(
                    entry,
                    self.columns.mode(),
                    can_view_person,
                    self.framed,
                    can_update,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let counts = PageCounts::new(self.list.page, self.list.page_size, links.total as u64);
        body.push(&render(
            &link_table(
                &self.columns,
                rows,
                "Company Relationships",
                can_update,
                if !self.list.search.trim().is_empty() {
                    "No relationships match this search."
                } else if self.history {
                    "No relationships recorded for this company, current or past."
                } else {
                    "No current relationships. Turn on Show history to see ended or unlinked ones."
                },
            )
            .pagination(Pagination::new(
                "company-relationships-pages",
                counts,
                &PAGE_SIZES,
            )),
        )?);
        html.push(&render(&Card {
            id: "company-relationships-card",
            class: "ui-before",
            inner_class: "p-0",
            role: "region",
            labelledby: "company-relationships-heading",
            body,
            ..Card::default()
        })?);
        if let Some(modal) = &self.modal {
            html.push(&self.link_modal(&company.name, modal)?);
        } else if let Some(entry) = &self.pending_unlink {
            html.push(&render(&(ConfirmDialog{ id: "unlink-rel-confirm",
                consequence: &format!(
                    "The {} relationship with {} will be unlinked.",
                    entry.label, entry.other_name
                ),
                detail: "Both parties are kept. The relationship stays in the history with its dates and can no longer be edited.",
                confirm: "Unlink",
                working: "Unlinking…",
                confirm_event: "unlink",
                cancel_event: "cancel_unlink",
            }))?);
        }
        Ok(LiveBody {
            html: page("company-relationships-page", PageVariant::Detail, html)?,
            query: self.list.to_params(),
            rows: 1,
            ..LiveBody::default()
        })
    }
    fn link_modal(&self, company: &str, modal: &LinkModal) -> Result<Html> {
        let value = |key: &str| modal.values.get(key).cloned().unwrap_or_default();
        let mut fields = Vec::new();
        let mut save_disabled = false;
        if modal.editing.is_none() {
            let kind = if value("target_kind") == "person" {
                "person"
            } else {
                "organisation"
            };
            fields.push(render(
                &RadioGroup::new(
                    "relationship-target-kind",
                    "target_kind",
                    vec![
                        Choice::new("Company", "organisation"),
                        Choice::new("Person", "person"),
                    ],
                )
                .label("Related To")
                .value(kind),
            )?);
            let selected = modal.chosen.as_ref().map(|chosen| {
                (
                    format!("{}:{}", chosen.reference.kind, chosen.id),
                    chosen.pill("relationship-party-pill", false),
                )
            });
            fields.push(render(&RecordPicker::new(
                "relationship-party",
                PARTY_FORM,
                "party",
                if kind == "person" {
                    "Related Person"
                } else {
                    "Related Company"
                },
                &modal.query,
                &self.shared.records.picker_hits(&modal.hits),
                selected
                    .as_ref()
                    .map(|(value, pill)| (value.as_str(), pill.clone())),
                ("pick_party", "clear_party"),
                errors_for(&modal.errors, "target"),
            ))?);
            save_disabled = modal.roles.is_empty();
            fields.push(render(
                &Field::named("role_id")
                    .id("relationship-role-id")
                    .kind(InputKind::Select)
                    .label("Relationship Role")
                    .prompt("Select relationship role")
                    .hint("What the related party is to this company.")
                    .options(modal.roles.clone())
                    .value(value("role_id"))
                    .errors(errors_for(&modal.errors, "role_id"))
                    .required(),
            )?);
        }
        for key in [link_fields::EFFECTIVE_FROM.id, link_fields::EFFECTIVE_TO.id] {
            let label = link_fields::get(key).label;
            if modal.ending && key == "effective_from" {
                continue;
            }
            fields.push(render(
                &Field::named(key)
                    .id(format!("relationship-{}", key.replace('_', "-")))
                    .kind(InputKind::Date)
                    .label(label)
                    .value(value(key))
                    .errors(errors_for(&modal.errors, key)),
            )?);
        }
        let (cancel, save) = form_buttons(save_disabled)?;
        let body = render(&Form {
            id: "relationship-form",
            event: "validate",
            submit_event: "save_relationship",
            fields,
            cancel,
            save,
        })?;
        let (title, description) = match &modal.editing {
            Some(entry) if modal.ending => (
                "End Relationship".to_owned(),
                format!(
                    "The relationship with {} ends on the chosen date, inclusive; its history is kept.",
                    entry.other_name
                ),
            ),
            Some(entry) => (
                "Edit Relationship Dates".to_owned(),
                format!(
                    "Change the dates of the relationship with {}.",
                    entry.other_name
                ),
            ),
            None => (
                "Add Relationship".to_owned(),
                format!("Link {company} to another company or a person."),
            ),
        };
        render(&Modal {
            id: "relationship-modal",
            title: &title,
            description: &description,
            cancel_event: "close_modal",
            flash: Some(self.flash.map()),
            body,
            ..Modal::default()
        })
    }
    /// The two checks every write's opening makes again:
    /// reach over the company, and the company unarchived.
    async fn guard(&mut self, client: &(impl GenericClient + Sync), scope: &Scope) -> Result<bool> {
        Ok(match writable(client, scope, self.company.get()).await? {
            Writable::Yes => true,
            Writable::Forbidden => {
                self.pending_unlink = None;
                self.flash.error(FORBIDDEN);
                false
            }
            Writable::Archived => {
                self.pending_unlink = None;
                self.flash.error(ARCHIVED);
                false
            }
        })
    }
    async fn find(&self, db: &Db, scope: &Scope, id: RelationshipId) -> Result<Option<Entry>> {
        match self
            .shared
            .company
            .company_relationship(db, scope, self.company, id)
            .await
        {
            Ok(entry) => Ok(Some(entry).filter(|entry| !entry.relationship.unlinked())),
            Err(Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let kind = get(value, "type");
        if !matches!(kind, "grid" | "validate") {
            self.flash.clear();
        }
        if paginate(&mut self.list, kind, value)? {
            return Ok(());
        }
        match kind {
            "grid" => {
                self.columns.handle(&values_of(value)?);
            }
            "toggle_history" => {
                self.history = !self.history;
                self.list.put_page(None);
            }
            "new" => {
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                // The form opens with today as the start.
                let today: String = client
                    .query_one("SELECT CURRENT_DATE::text", &[])
                    .await?
                    .get(0);
                db.release();
                let roles = self.roles(db, scope).await?;
                self.modal = Some(LinkModal {
                    editing: None,
                    ending: false,
                    values: HashMap::from([
                        ("target_kind".to_owned(), "organisation".to_owned()),
                        ("effective_from".to_owned(), today),
                    ]),
                    errors: Vec::new(),
                    roles,
                    query: String::new(),
                    hits: Vec::new(),
                    chosen: None,
                });
            }
            "edit" | "end" => {
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                let end_date = if kind == "end" {
                    Some(
                        client
                            .query_one("SELECT CURRENT_DATE::text", &[])
                            .await?
                            .get::<_, String>(0),
                    )
                } else {
                    None
                };
                db.release();
                match self.find(db, scope, link_id(value)?).await? {
                    Some(entry) => {
                        let dates = &entry.relationship.dates;
                        let mut values = HashMap::from([
                            (
                                "effective_from".to_owned(),
                                dates
                                    .from()
                                    .map_or(String::new(), |d| d.as_str().to_owned()),
                            ),
                            (
                                "effective_to".to_owned(),
                                dates.to().map_or(String::new(), |d| d.as_str().to_owned()),
                            ),
                        ]);
                        if let Some(date) = end_date {
                            values.insert("effective_to".into(), date);
                        }
                        self.modal = Some(LinkModal {
                            editing: Some(entry),
                            ending: kind == "end",
                            values,
                            errors: Vec::new(),
                            roles: Vec::new(),
                            query: String::new(),
                            hits: Vec::new(),
                            chosen: None,
                        });
                    }
                    None => self.flash.error("Relationship not found."),
                }
            }
            "close_modal" => self.modal = None,
            "validate" => {
                if let Some(modal) = self.modal.as_mut() {
                    let kind = modal.kind();
                    modal.values = values_of(value)?;
                    let query: String = modal
                        .values
                        .get(PARTY_SEARCH)
                        .map(|text| text.chars().take(100).collect())
                        .unwrap_or_default();
                    if kind != modal.kind() {
                        // The picker the radio replaced keeps nothing it showed.
                        modal.errors.retain(|e| e.field != "target");
                        modal.chosen = None;
                        modal.query.clear();
                        modal.hits.clear();
                    } else if query != modal.query {
                        modal.query = query;
                        modal.hits = if modal.query.trim().is_empty() {
                            Vec::new()
                        } else {
                            let own = self.company.get().to_string();
                            let mut hits = self
                                .shared
                                .records
                                .search(db, scope, &[kind], &modal.query)
                                .await?;
                            // A company cannot relate to itself.
                            hits.retain(|hit| !(hit.kind == "company" && hit.id == own));
                            hits
                        };
                    }
                }
            }
            "pick_party" => {
                let Some(modal) = self.modal.as_mut() else {
                    return Ok(());
                };
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|record| record.split_once(':'))
                    .filter(|(kind, _)| *kind == modal.kind())
                    .ok_or(Error::Invalid)?;
                modal.chosen = self
                    .shared
                    .records
                    .resolve(db, scope, &[Reference::new(kind, id)])
                    .await?
                    .into_iter()
                    .next()
                    .filter(|chosen| chosen.label.is_some());
                modal.errors.retain(|e| e.field != "target");
                modal.query.clear();
                modal.hits.clear();
            }
            "clear_party" => {
                if let Some(modal) = self.modal.as_mut() {
                    modal.chosen = None;
                }
            }
            "save_relationship" => {
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                db.release();
                let Some(modal) = self.modal.as_mut() else {
                    return Ok(());
                };
                modal.values = values_of(value)?;
                if modal.ending {
                    let Some(entry) = modal.editing.as_ref() else {
                        return Err(Error::Internal);
                    };
                    let date = modal
                        .values
                        .get("effective_to")
                        .cloned()
                        .unwrap_or_default();
                    let Ok(date) = CalendarDate::try_from(date) else {
                        modal.errors =
                            vec![FieldError::new("effective_to", "choose a valid end date")];
                        return Ok(());
                    };
                    let input = json!({"relationship_id": entry.relationship.id.get(), "version": entry.relationship.version, "effective_to": date.as_str()});
                    match self
                        .shared
                        .write(
                            db,
                            scope,
                            credential,
                            "save_relationship",
                            "core.company.relationship.end",
                            input,
                        )
                        .await?
                    {
                        Ok(()) => {
                            self.modal = None;
                            self.flash
                                .success("Relationship ended. Its history is kept.");
                        }
                        Err(error) => self.write_error(error, true),
                    }
                    return Ok(());
                }
                let mut errors = Vec::new();
                let dates = parse_dates(&modal.values, &mut errors);
                match modal.editing.clone() {
                    Some(entry) => {
                        let Some(dates) = dates else {
                            modal.errors = errors;
                            return Ok(());
                        };
                        let mut input = json!({"relationship_id": entry.relationship.id.get(), "version": entry.relationship.version});
                        days(&mut input, &dates);
                        match self
                            .shared
                            .write(
                                db,
                                scope,
                                credential,
                                "save_relationship",
                                "core.company.relationship.update",
                                input,
                            )
                            .await?
                        {
                            Ok(()) => {
                                self.modal = None;
                                self.flash.success("Relationship updated.");
                            }
                            Err(error) => self.write_error(error, true),
                        }
                    }
                    None => {
                        let text = |key: &str| modal.values.get(key).cloned().unwrap_or_default();
                        let chosen = modal
                            .chosen
                            .as_ref()
                            .filter(|chosen| chosen.reference.kind == modal.kind())
                            .and_then(|chosen| chosen.id.parse::<i64>().ok());
                        let target = match (modal.kind(), chosen) {
                            ("person", Some(id)) => PersonId::new(id).ok().map(PartyId::Person),
                            (_, Some(id)) => {
                                OrganisationId::new(id).ok().map(PartyId::Organisation)
                            }
                            _ => None,
                        };
                        if target.is_none() {
                            errors.push(FieldError::new("target", "can't be blank"));
                        }
                        let role_id = text("role_id")
                            .parse()
                            .ok()
                            .and_then(|id| RelationshipRoleId::new(id).ok());
                        if role_id.is_none() {
                            errors.push(FieldError::new("role_id", "can't be blank"));
                        }
                        let (Some(target), Some(role_id), Some(dates)) = (target, role_id, dates)
                        else {
                            modal.errors = errors;
                            return Ok(());
                        };
                        let (target_kind, target_id) = match target {
                            PartyId::Organisation(id) => ("organisation", id.get()),
                            PartyId::Person(id) => ("person", id.get()),
                        };
                        let mut input = json!({"source_organisation_id": self.company.get(), "target_kind": target_kind, "target_id": target_id, "role_id": role_id.get()});
                        days(&mut input, &dates);
                        match self
                            .shared
                            .write(
                                db,
                                scope,
                                credential,
                                "save_relationship",
                                "core.company.relationship.assign",
                                input,
                            )
                            .await?
                        {
                            Ok(()) => {
                                self.modal = None;
                                self.flash.success("Relationship established.");
                            }
                            Err(error) => self.write_error(error, false),
                        }
                    }
                }
            }
            "request_unlink" => {
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                db.release();
                match self.find(db, scope, link_id(value)?).await? {
                    Some(entry) => self.pending_unlink = Some(entry),
                    None => self.flash.error("Relationship not found."),
                }
            }
            "cancel_unlink" => self.pending_unlink = None,
            "unlink" => {
                let Some(entry) = self.pending_unlink.take() else {
                    return Ok(());
                };
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                db.release();
                let input = json!({"relationship_id": entry.relationship.id.get(), "version": entry.relationship.version});
                match self
                    .shared
                    .write(
                        db,
                        scope,
                        credential,
                        "unlink",
                        "core.company.relationship.unlink",
                        input,
                    )
                    .await?
                {
                    Ok(()) => self
                        .flash
                        .success("Relationship unlinked. It stays in the history."),
                    Err(error) => self.write_error(error, true),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    /// A refused or failed write, as a message. `existing` is a write to
    /// a link that already exists, whose `Invalid` can only name the other
    /// company; a new link's field errors go back to its form.
    fn write_error(&mut self, error: WriteError, existing: bool) {
        match error {
            WriteError::Access(Error::Forbidden) => self.flash.error(FORBIDDEN),
            WriteError::Access(_) => self.flash.error("The relationship was not saved. Reload the page and try again."),
            WriteError::Archived => self.flash.error(ARCHIVED),
            WriteError::Stale => self.flash.error(
                "The relationship changed since it was opened. Your draft is kept; reload before saving.",
            ),
            WriteError::NotFound => {
                self.modal = None;
                self.flash
                    .error("That relationship had already been unlinked.");
            }
            WriteError::InUse => self.flash.error("Could not change the relationship."),
            WriteError::Invalid(errors) => {
                if let Some(modal) = self.modal.as_mut().filter(|_| !existing || errors.iter().any(|e| e.field != "target")) {
                    modal.errors = errors;
                } else if errors.iter().any(|e| e.field == "target") {
                    self.flash.error(OTHER_ARCHIVED);
                } else {
                    self.flash.error("Could not change the relationship.");
                }
            }
        }
    }
}
/// The form's two optional calendar days; a bad day or a reversed pair is a
/// field error in the source's words.
fn parse_dates(
    values: &HashMap<String, String>,
    errors: &mut Vec<FieldError>,
) -> Option<EffectiveDates> {
    let mut date =
        |key: &'static str| match values.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(text) => match CalendarDate::try_from(text.to_owned()) {
                Ok(date) => Ok(Some(date)),
                Err(_) => {
                    errors.push(FieldError::new(key, "is not a valid date"));
                    Err(())
                }
            },
        };
    let from = date("effective_from");
    let to = date("effective_to");
    let (Ok(from), Ok(to)) = (from, to) else {
        return None;
    };
    match EffectiveDates::new(from, to) {
        Ok(dates) => Some(dates),
        Err(_) => {
            errors.push(FieldError::new(
                "effective_to",
                "must be on or after effective from date",
            ));
            None
        }
    }
}
impl LiveState<Scope, Error> for LinksPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
                LiveInput::Params(values) => {
                    self.list =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?
                }
                LiveInput::Refresh => {}
            }
            self.draw(request.db, request.scope).await
        })
    }
}

/// The Relationships card of a record page:
/// the party's current links, read-only, with Manage leading a company's
/// readers to its administration page.
struct Panel {
    shared: Arc<Shared>,
    framed: bool,
    id: String,
    party: PartyId,
    columns: ListColumns,
    list: ListState,
}
impl Panel {
    async fn links(&self, db: &Db, scope: &Scope) -> Result<crate::RelationshipLinks> {
        match self.party {
            PartyId::Organisation(company) => {
                self.shared
                    .company
                    .company_relationships(db, scope, company, false, "", window(&self.list))
                    .await
            }
            PartyId::Person(person) => {
                self.shared
                    .company
                    .person_relationships(db, scope, person, false, "", window(&self.list))
                    .await
            }
        }
    }
    async fn draw(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let can_view_person =
            bilibi_authz::holds(&**db.get().await?, scope, bilibi_person::VIEW).await?;
        let mut links = self.links(db, scope).await?;
        if self
            .list
            .clamp_to_last_page((links.total as u64).div_ceil(self.list.page_size), true)
        {
            links = self.links(db, scope).await?;
        }
        let entries = &links.entries;
        let heading = format!("{}-heading", self.id);
        let card = format!("{}-card", self.id);
        let manage_id = format!("{}-manage", self.id);
        let (actions, description) = match self.party {
            PartyId::Organisation(company) => (
                render(&ActionLink {
                    id: &manage_id,
                    icon: "manage",
                    title: "Manage relationships",
                    href: &format!("/companies/{}/relationships", company.get()),
                    body: Html::text("Manage"),
                    ..ActionLink::default()
                })?,
                "Related companies and people, such as customers, vendors and partners.",
            ),
            PartyId::Person(_) => (Html::EMPTY, "Companies linked to this person."),
        };
        let mut body = render(&SectionHeading {
            id: &heading,
            title: "Relationships",
            count: Some(links.total as usize),
            description,
            actions,
            ..SectionHeading::default()
        })?;
        let ids = entries.iter().map(|entry| entry.relationship.id.get());
        LINKS.load(db, scope, &mut self.columns, ids).await?;
        let rows = entries
            .iter()
            .map(|entry| {
                link_row(
                    entry,
                    self.columns.mode(),
                    can_view_person,
                    self.framed,
                    false,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let counts = PageCounts::new(self.list.page, self.list.page_size, links.total as u64);
        let pages = format!("{}-pages", self.id);
        let mut pagination = Pagination::new(&pages, counts, &PAGE_SIZES);
        pagination.target = &self.id;
        let mut table = link_table(
            &self.columns,
            rows,
            "Relationships",
            false,
            "No relationships defined.",
        )
        .pagination(pagination);
        table.target = &self.id;
        body.push(&render(&table)?);
        let card = render(&Card {
            id: &card,
            role: "region",
            labelledby: &heading,
            body,
            ..Card::default()
        })?;
        // The fragment's root carries the panel's own id: the host patches the
        // panel by that id, so a root named otherwise would rename the anchor
        // and every later patch would miss it.
        let html = render(&PanelRoot {
            id: &self.id,
            body: card,
        })?;
        Ok(LiveBody {
            html: html.as_str().to_owned(),
            rows: 1,
            ..LiveBody::default()
        })
    }
}
impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                let kind = get(value, "type");
                if !paginate(&mut self.list, kind, value)? {
                    if kind != "grid" {
                        return Err(Error::Invalid);
                    }
                    self.columns.handle(&values_of(value)?);
                }
            }
            self.draw(request.db, request.scope).await
        })
    }
}
