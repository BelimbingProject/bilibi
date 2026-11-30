//! `/tenancy/tenants` (`core/tenant.pages`, operation `tenants`): the platform
//! tenant list, its Add Tenant dialog (with the first owner choice), the
//! Choose owner row action of a tenant with no account, and the Suspend and
//! Reactivate row actions with their reason dialog.
//!
//! The directory reads require operator standing and LIST. The own-tenant
//! list uses the detail operation with VIEW. The page asks the
//! bound authorizer for `CREATE`, `SUSPEND` or `REACTIVATE` before it shows the
//! dialog or button and again before it writes, as the source checks `allowed?`
//! on both. A refusal is a flash, never a page-clearing error. Parent names and
//! sub-tenant counts are derived from the identity list, not from associations.
use crate::{ADD_OWNER, CREATE, LIST, PAGES, REACTIVATE, SUSPEND};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_tenancy::{
    Authorization, Move, OperatorProof, Scope, Suspension, TenantErrors, TenantStatus,
};
use bilibi_ui::page::{
    LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest,
};
use bilibi_ui::{
    params, Badge, BadgeKind, BuiltinColumn, Choice, ColumnType, ColumnsOutcome, CommitStates,
    CommitStatus, CreateButton, Field, FlashMap, FlexRow, FlexTable, Form, Html, IconButton,
    InlineEdit, InlineField, InputKind, ListColumns, ListSpec, ListState, RadioGroup, SortDir,
    StatusKind, TableEmpty, NO_FLASH,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "Each tenant is a separate customer with its own data. Switch between the tenants you belong to from the tenant name in the top bar.";
const DENIED: &str = "You do not have permission to create a tenant.";
/// The address parameter that says the Add Tenant dialog is open. The dialog
/// lives in the mounted state, which a dropped socket's remount and a step-up
/// return rebuild from the address: without it the dialog closed under the
/// person's typing and nothing was created (issue 995).
const NEW: &str = "new";
const MOVE_DENIED: &str = "You do not have permission to change a tenant's status.";
const OWNER_DENIED: &str = "You do not have permission to choose a tenant's owner.";

/// The source sorts in memory from `id` ascending; the URL carries a changed
/// sort so Back and reload restore it. There is no paging: every tenant shows.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("id".into(), SortDir::Asc),
            ("name".into(), SortDir::Asc),
            ("status".into(), SortDir::Asc),
        ]),
        default_sort: Some("id".into()),
        page_sizes: vec![25],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("tenants list spec")
});

// The Add Tenant dialog is the only tenant view; the list and dialog share these labels.
bilibi_ui::record_fields! { "core/tenant", pub(crate) mod fields {
    ID: bilibi_ui::RecordField::new("id", "ID", bilibi_ui::RecordFieldType::Integer),
    NAME: bilibi_ui::RecordField::new("name", "Name", bilibi_ui::RecordFieldType::String),
    PARENT: bilibi_ui::RecordField::new("parent_id", "Parent tenant", bilibi_ui::RecordFieldType::Integer).path("parent"),
    SUB_TENANTS: bilibi_ui::RecordField::new("sub_tenants", "Sub-tenants", bilibi_ui::RecordFieldType::Integer),
    STATUS: bilibi_ui::RecordField::new("status", "Status", bilibi_ui::RecordFieldType::String),
    SUSPENSION: bilibi_ui::RecordField::new("suspension", "Suspension", bilibi_ui::RecordFieldType::String),
    PRIMARY_COMPANY: bilibi_ui::RecordField::new("primary_company", "Primary company", bilibi_ui::RecordFieldType::String).excluded("Entered when the tenant is created; no tenant view reads it back"),
    ADDITIONAL_COMPANIES: bilibi_ui::RecordField::new("additional_companies", "Additional companies", bilibi_ui::RecordFieldType::Array).excluded("A list of companies, not a scalar tenant field"),
    OWNER_EMAIL: bilibi_ui::RecordField::new("owner_email", "Owner email", bilibi_ui::RecordFieldType::String).excluded("The address an owner invitation is sent to; not kept on the tenant"),
} }

fn builtin(field: bilibi_ui::RecordField) -> BuiltinColumn {
    field.builtin().expect("tenant scalar column")
}

fn builtins() -> Vec<BuiltinColumn> {
    let mut id = builtin(fields::ID).sortable("id").right();
    id.kind = ColumnType::Integer;
    id.sort_id = Some("tenants-sort-id".into());
    let mut name = builtin(fields::NAME).sortable("name");
    name.sort_id = Some("tenants-sort-name".into());
    let mut sub_tenants = builtin(fields::SUB_TENANTS).right();
    sub_tenants.kind = ColumnType::Integer;
    let mut status = builtin(fields::STATUS).sortable("status");
    status.sort_id = Some("tenants-sort-status".into());
    vec![
        id,
        name,
        builtin(fields::PARENT),
        sub_tenants,
        status,
        builtin(fields::SUSPENSION),
    ]
}

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub struct Pages {
    pub db: Db,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub contracts: Arc<PageContracts>,
    pub authorization: Arc<Authorization>,
}

struct DirectoryTenant {
    id: i64,
    parent_id: Option<i64>,
    name: String,
    name_version: i64,
    status: TenantStatus,
    is_platform_operator: bool,
    suspension: Option<Suspension>,
    needs_owner: bool,
}

/// One tenant as the table shows it.
struct TenantRow {
    id: i64,
    name: String,
    name_version: i64,
    is_platform_operator: bool,
    parent_name: Option<String>,
    children_count: usize,
    status: TenantStatus,
    suspension: Option<Suspension>,
    needs_owner: bool,
}

fn present(
    identities: &[DirectoryTenant],
    sort_by: Option<&str>,
    descending: bool,
) -> Vec<TenantRow> {
    let names: HashMap<i64, &str> = identities
        .iter()
        .map(|identity| (identity.id, identity.name.as_str()))
        .collect();
    let mut children: HashMap<i64, usize> = HashMap::new();
    for parent in identities.iter().filter_map(|identity| identity.parent_id) {
        *children.entry(parent).or_default() += 1;
    }
    let mut rows: Vec<TenantRow> = identities
        .iter()
        .map(|identity| TenantRow {
            id: identity.id,
            name: identity.name.clone(),
            name_version: identity.name_version,
            is_platform_operator: identity.is_platform_operator,
            parent_name: identity
                .parent_id
                .and_then(|parent| names.get(&parent))
                .map(|name| (*name).to_owned()),
            children_count: children.get(&identity.id).copied().unwrap_or(0),
            status: identity.status,
            suspension: identity.suspension.clone(),
            needs_owner: identity.needs_owner,
        })
        .collect();
    rows.sort_by(|a, b| {
        let order = match sort_by {
            Some("name") => a.name.cmp(&b.name),
            Some("status") => a.status.as_str().cmp(b.status.as_str()),
            _ => a.id.cmp(&b.id),
        }
        .then(a.id.cmp(&b.id));
        if descending {
            order.reverse()
        } else {
            order
        }
    });
    rows
}

fn status_kind(status: TenantStatus) -> BadgeKind {
    match status {
        TenantStatus::Active => BadgeKind::Success,
        TenantStatus::Suspended => BadgeKind::Neutral,
    }
}

/// The suspension column: since when and why, or a dash while active.
fn suspension_text(
    display: &DisplayContext,
    suspension: Option<&Suspension>,
    id: &str,
) -> Result<Html> {
    let Some(suspension) = suspension else {
        return Ok(Html::text("—"));
    };
    let mut value = Html::EMPTY;
    if let Ok(at) = suspension.at.parse::<jiff::Timestamp>() {
        let r = display.render(at, Format::DateTime, Precision::Minute);
        let instant = bilibi_ui::flex_table::Instant::new(
            &r.iso,
            &r.text,
            &r.company,
            &r.utc,
            r.mode.as_str(),
        );
        value.push(&render(bilibi_ui::flex_table::InstantView {
            id,
            instant: &instant,
        })?);
        value.push(&Html::text(": "));
    }
    value.push(&Html::text(&suspension.reason));
    Ok(value)
}

/// The Suspend or Reactivate dialog while it is open: whom it is about, the
/// reason typed so far and its error. The reason form reports each change, so
/// the confirm carries it.
struct MoveDraft {
    id: i64,
    name: String,
    change: Move,
    reason: String,
    error: Option<String>,
}
impl MoveDraft {
    fn event(&self) -> &'static str {
        match self.change {
            Move::Suspend => "confirm_suspend",
            Move::Reactivate => "confirm_reactivate",
        }
    }
    fn contract(&self) -> &'static str {
        match self.change {
            Move::Suspend => SUSPEND,
            Move::Reactivate => REACTIVATE,
        }
    }
    /// The reason to submit, or `None` with the error shown in the dialog.
    fn ready(&mut self) -> Option<String> {
        let text = self.reason.trim();
        if text.is_empty() {
            self.error = Some(match self.change {
                Move::Suspend => "Say why this tenant is suspended.".into(),
                Move::Reactivate => "Say why this tenant is reactivated.".into(),
            });
            return None;
        }
        if text.chars().count() > bilibi_tenancy::REASON_MAX {
            self.error = Some("Keep the reason to 500 characters.".into());
            return None;
        }
        Some(text.to_owned())
    }
    fn render(&self) -> Result<Html> {
        let mut field = Field::named("reason")
            .id("tenant-move-reason")
            .label("Reason")
            .hint("Recorded with this change in the audit trail.")
            .kind(InputKind::Textarea)
            .value(&self.reason)
            .required()
            .attr("maxlength", "500")
            .attr("data-debounce", "300")
            .wrapper_class("mb-0");
        if let Some(error) = &self.error {
            field.errors.push(error.clone());
        }
        let body = render(Form {
            id: "tenant-move-form",
            event: "move_reason",
            change: true,
            body: render(field)?,
            ..Form::default()
        })?;
        let (consequence, detail, confirm, working) = match self.change {
            Move::Suspend => (
                format!("{} will be suspended.", self.name),
                "Everyone signed in to it is signed out now, and nobody can sign in until you reactivate it. Its data is kept.",
                "Suspend",
                "Suspending…",
            ),
            Move::Reactivate => (
                format!("{} will be reactivated.", self.name),
                "People can sign in again. Jobs cancelled while it was suspended do not restart.",
                "Reactivate",
                "Reactivating…",
            ),
        };
        render(MoveDialog {
            consequence: &consequence,
            detail,
            confirm,
            working,
            confirm_event: self.event(),
            body,
        })
    }
}

/// The radio values of the first owner choice.
const OWNER_NONE: &str = "none";
const OWNER_SELF: &str = "self";
const OWNER_OTHER: &str = "other";

/// The first owner choice while a dialog is open: nobody, the person's own
/// sign-in (shown by name and email, never as "me"), or another address.
#[derive(Clone, Debug)]
struct OwnerDraft {
    choice: String,
    email: String,
    errors: Vec<String>,
}
impl OwnerDraft {
    fn new(choice: &str) -> Self {
        Self {
            choice: choice.into(),
            email: String::new(),
            errors: Vec::new(),
        }
    }
    /// Takes the posted choice and address, keeping a known choice only.
    fn take(&mut self, choice: Option<&str>, email: Option<&str>) {
        if let Some(choice) =
            choice.filter(|choice| [OWNER_NONE, OWNER_SELF, OWNER_OTHER].contains(choice))
        {
            self.choice = choice.into();
        }
        if let Some(email) = email {
            self.email = email.chars().take(256).collect();
        }
        self.errors.clear();
    }
    /// The `owner_email` to submit: `Ok(None)` for nobody, or the error shown
    /// under the address when another person was chosen without one.
    fn input(&mut self, scope: &Scope) -> Option<Option<String>> {
        match self.choice.as_str() {
            OWNER_OTHER if self.email.trim().is_empty() => {
                self.errors = vec!["Owner email can't be blank.".into()];
                None
            }
            OWNER_OTHER => Some(Some(self.email.trim().to_owned())),
            // The Add Tenant form always shows the address: one typed with
            // another choice is refused, never silently dropped.
            _ if !self.email.trim().is_empty() => {
                self.errors = vec![
                    "Owner email is only for Someone else, by email invitation. Choose it, or clear the address.".into(),
                ];
                None
            }
            OWNER_SELF => Some(Some(scope.email.clone())),
            _ => Some(None),
        }
    }
    /// The radio group and, for another person, their address. `form` names
    /// the create form's fields (`tenant[...]`); the owner dialog's are bare.
    fn render(&self, scope: &Scope, form: Option<&str>, hint: &str) -> Result<Html> {
        let mut options = Vec::with_capacity(3);
        if form.is_some() {
            options.push(Choice::new("No one for now", OWNER_NONE));
        }
        options.push(Choice::new(
            format!("{} ({})", scope.user_name, scope.email),
            OWNER_SELF,
        ));
        options.push(Choice::new(
            "Someone else, by email invitation",
            OWNER_OTHER,
        ));
        let group = match form {
            Some(form) => RadioGroup::in_form(form, "owner", options),
            None => RadioGroup::new("tenant-owner-choice", "owner", options),
        }
        .id("tenant-owner-choice")
        .label("First owner")
        .hint(hint)
        .value(self.choice.clone());
        let mut html = render(group)?;
        // The owner dialog reports each change and shows the address only
        // for Someone else. The Add Tenant form reports nothing until Create
        // (it keeps a typed draft across a remount), so it always shows it.
        let field = match form {
            Some(form) => Field::in_form(form, "owner_email").hint(
                "Only for Someone else: they get an email invitation to set up their own sign-in.",
            ),
            None if self.choice == OWNER_OTHER => Field::named("owner_email")
                .hint("They get an email invitation to set up their own sign-in.")
                .required(),
            None => return Ok(html),
        }
        .id("tenant-owner-email")
        .label(fields::OWNER_EMAIL.label)
        .kind(InputKind::Email)
        .attr("maxlength", "255")
        .value(self.email.clone())
        .errors(self.errors.clone());
        html.push(&render(field)?);
        Ok(html)
    }
    /// What the person reads after the owner was chosen.
    fn done(&self, scope: &Scope, tenant: &str) -> String {
        if self.choice == OWNER_SELF {
            format!(
                "{} ({}) is an owner of {tenant}. Choose it from the tenant name in the top bar to work in it.",
                scope.user_name, scope.email
            )
        } else {
            format!(
                "An owner invitation for {tenant} is on its way to {}.",
                self.email.trim()
            )
        }
    }
}

/// The Choose owner dialog of a tenant with no account.
struct OwnerDialogDraft {
    id: i64,
    name: String,
    owner: OwnerDraft,
}
impl OwnerDialogDraft {
    fn render(&self, scope: &Scope) -> Result<Html> {
        let body = render(Form {
            id: "tenant-owner-form",
            event: "owner_changed",
            change: true,
            body: self.owner.render(
                scope,
                None,
                "The owner can sign in to this tenant and invite its people.",
            )?,
            ..Form::default()
        })?;
        let (confirm, working) = if self.owner.choice == OWNER_OTHER {
            ("Send invitation", "Sending…")
        } else {
            ("Make owner", "Saving…")
        };
        render(OwnerDialog {
            consequence: &format!("Choose the first owner of {}.", self.name),
            detail: "Nobody can sign in to it yet. The choice is recorded in the audit trail.",
            confirm,
            working,
            body,
        })
    }
}

#[derive(Template)]
#[template(path = "tenant_owner.html")]
struct OwnerDialog<'a> {
    consequence: &'a str,
    detail: &'a str,
    confirm: &'a str,
    working: &'a str,
    body: Html,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(path = "tenant_move.html")]
struct MoveDialog<'a> {
    consequence: &'a str,
    detail: &'a str,
    confirm: &'a str,
    working: &'a str,
    confirm_event: &'a str,
    body: Html,
}

#[derive(Template)]
#[template(
    source = r#"<span class="tabular-nums text-ink-muted">{{ value }}</span>"#,
    ext = "html"
)]
struct NumberCell {
    value: i64,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{{ name }}{% if operator %} {% call ui::badge(class="ml-2") %}Platform operator{% endcall %}{% endif %}"#,
    ext = "html"
)]
struct NameCell {
    name: Html,
    operator: bool,
}

#[derive(Template)]
#[template(
    source = r#"<span class="text-ink-muted">{{ text }}</span>"#,
    ext = "html"
)]
struct MutedCell<'a> {
    text: &'a str,
}

/// The draft of the Add Tenant dialog while it is open, with the errors the
/// last submission was refused with.
#[derive(Clone, Debug, Default)]
struct Draft {
    name: String,
    parent_id: String,
    errors: TenantErrors,
    primary_company: String,
    additional_companies: String,
    company_errors: BTreeMap<String, Vec<String>>,
    owner: Option<OwnerDraft>,
}

struct CreateForm {
    name: Field,
    parent: Field,
    summary: bilibi_ui::ErrorSummary,
    primary_company: Field,
    additional_companies: Field,
    owner: Html,
}

#[derive(Template)]
#[template(path = "tenants.html")]
struct TenantsView<'a> {
    flash: FlashMap<'a>,
    title_actions: Html,
    actions: Html,
    table: Html,
    create: Option<CreateForm>,
    moving: Option<Html>,
    owning: Option<Html>,
}

struct TenantsPage {
    pages: Pages,
    list: ListState,
    columns: ListColumns,
    create: Option<Draft>,
    moving: Option<MoveDraft>,
    owning: Option<OwnerDialogDraft>,
    statuses: CommitStates,
    notice: String,
    flash: Option<(StatusKind, String)>,
    /// A full reload after the person became an owner, so the top bar's
    /// tenant switcher (rendered once per page) lists the new tenant.
    reload: bool,
}

impl TenantsPage {
    fn new(pages: &Pages, query: &HashMap<String, String>) -> Result<Self> {
        Ok(Self {
            pages: pages.clone(),
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: ListColumns::mount("tenants", builtins()).map_err(|_| Error::Internal)?,
            create: None,
            moving: None,
            owning: None,
            statuses: CommitStates::default(),
            notice: String::new(),
            flash: None,
            reload: false,
        })
    }

    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }

    /// Reopens the Add Tenant dialog an address names (`new=1`) for an actor
    /// who may still create, keeping a draft that is already open.
    async fn open_from(&mut self, scope: &Scope, query: &HashMap<String, String>) -> Result<()> {
        if query.get(NEW).map(String::as_str) == Some("1")
            && self.create.is_none()
            && self.create_proof(scope).await?.is_some()
        {
            self.create = Some(Draft::default());
        }
        Ok(())
    }

    /// The canonical address: the list's parameters and, while the dialog is
    /// open, `new=1`.
    fn query(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        if self.create.is_some() {
            query.insert(NEW.into(), "1".into());
        }
        query
    }

    /// Whether the actor may create a tenant: operator identity and `CREATE`,
    /// decided by the bound authorizer and logged like any decision.
    async fn create_proof(&self, scope: &Scope) -> Result<Option<OperatorProof>> {
        match self
            .pages
            .authorization
            .authorize_operator(scope, bilibi_tenancy::CREATE)
            .await
        {
            Ok(proof) => Ok(Some(proof)),
            Err(Error::Forbidden) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Whether the actor holds the platform capability `key`, decided by the
    /// bound authorizer and logged like any decision.
    async fn may(&self, scope: &Scope, key: &str) -> Result<bool> {
        match self
            .pages
            .authorization
            .authorize_operator(scope, key)
            .await
        {
            Ok(_) => Ok(true),
            Err(Error::Forbidden) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The reader's clock and zone, for the suspension column.
    async fn display(&self, scope: &Scope) -> Result<DisplayContext> {
        let client = self.pages.db.get().await?;
        let locale = self
            .pages
            .locales
            .resolve(&**client, scope, None)
            .await?
            .locale;
        self.pages
            .display
            .display(&**client, scope, scope.current_company(), locale)
            .await
    }

    /// The rows changed: ListColumns forgets an unfinished add box.
    fn reload(&mut self, rows: &[TenantRow]) {
        self.columns.load(rows, |row| row.id.to_string());
    }

    fn name_field(&self, id: i64, name: &str, version: i64, editable: bool) -> Result<Html> {
        let key = format!("name-{id}");
        let mut field = InlineField::new(format!("tenant-name-{id}"), "name", "Name", name)
            .version(version)
            .status(self.statuses.get(&key));
        field.id_value = id.to_string();
        if !editable {
            field = field.readonly();
        }
        render(InlineEdit { field })
    }

    async fn rename_allowed(&self, scope: &Scope, id: i64) -> Result<bool> {
        let client = self.pages.db.get().await?;
        match self
            .pages
            .authorization
            .authorize_scope(&**client, scope, bilibi_tenancy::RENAME)
            .await
        {
            Ok(()) if id == scope.tenant() => Ok(true),
            Ok(()) => match bilibi_tenancy::prove_operator(&**client, scope).await {
                Ok(_) => Ok(true),
                Err(Error::Forbidden) => Ok(false),
                Err(e) => Err(e),
            },
            Err(Error::Forbidden) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn own_body(&self, scope: &Scope) -> Result<String> {
        let result = self
            .pages
            .contracts
            .read(
                scope,
                crate::DETAIL,
                &serde_json::json!({"tenant_id":scope.tenant()}),
            )
            .await
            .map_err(contract_error)?;
        let tenant = &result["result"];
        let id = tenant["id"].as_i64().ok_or(Error::Internal)?;
        let name = tenant["name"].as_str().ok_or(Error::Internal)?;
        let mut id_column = builtin(fields::ID).right();
        id_column.kind = ColumnType::Integer;
        let columns = ListColumns::mount("own-tenant", vec![id_column, builtin(fields::NAME)])
            .map_err(|_| Error::Internal)?;
        let row = FlexRow::new(id.to_string())
            .slot("id", render(NumberCell { value: id })?)
            .slot(
                "name",
                self.name_field(
                    id,
                    name,
                    tenant["name_version"].as_i64().ok_or(Error::Internal)?,
                    self.rename_allowed(scope, id).await?,
                )?,
            );
        let mut table = FlexTable::new("own-tenant", columns.flex_columns(), vec![row]);
        table.caption = "Tenants";
        TenantsView {
            title_actions: Html::EMPTY,
            flash: NO_FLASH,
            actions: Html::EMPTY,
            table: render(table)?,
            create: None,
            moving: None,
            owning: None,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    fn table(
        &self,
        rows: &[TenantRow],
        display: &DisplayContext,
        may: (bool, bool, bool, bool),
    ) -> Result<Html> {
        let mut flex_rows = Vec::with_capacity(rows.len());
        for row in rows {
            let mut flex = FlexRow::new(row.id.to_string());
            flex.dom_id = Some(format!("tenants-{}", row.id));
            flex = flex
                .slot("id", render(NumberCell { value: row.id })?)
                .slot(
                    "name",
                    render(NameCell {
                        name: self.name_field(row.id, &row.name, row.name_version, may.2)?,
                        operator: row.is_platform_operator,
                    })?,
                )
                .slot(
                    "parent",
                    render(MutedCell {
                        text: row.parent_name.as_deref().unwrap_or("—"),
                    })?,
                )
                .slot(
                    "sub_tenants",
                    render(NumberCell {
                        value: row.children_count as i64,
                    })?,
                )
                .slot(
                    "status",
                    render(Badge {
                        kind: status_kind(row.status),
                        dot: true,
                        class: "",
                        body: Html::text(row.status.label()),
                    })?,
                )
                .slot(
                    "suspension",
                    suspension_text(
                        display,
                        row.suspension.as_ref(),
                        &format!("tenant-{}-suspended-at", row.id),
                    )?,
                );
            match row.status {
                // The operator's own tenant cannot be suspended: nobody could
                // reactivate it, so the row offers nothing.
                TenantStatus::Active if may.0 && !row.is_platform_operator => {
                    flex.actions.push(&render(IconButton {
                        id: &format!("tenants-suspend-{}", row.id),
                        event: "request_suspend",
                        name: "id",
                        value: &row.id.to_string(),
                        ..IconButton::new("no-symbol", &format!("Suspend {}", row.name))
                    })?);
                }
                TenantStatus::Suspended if may.1 => {
                    flex.actions.push(&render(IconButton {
                        id: &format!("tenants-reactivate-{}", row.id),
                        event: "request_reactivate",
                        name: "id",
                        value: &row.id.to_string(),
                        ..IconButton::new("lock-open", &format!("Reactivate {}", row.name))
                    })?);
                }
                _ => {}
            }
            if may.3 && row.needs_owner && row.status == TenantStatus::Active {
                flex.actions.push(&render(IconButton {
                    id: &format!("tenants-owner-{}", row.id),
                    event: "request_owner",
                    name: "id",
                    value: &row.id.to_string(),
                    ..IconButton::new(
                        "user-plus",
                        &format!("Choose the first owner of {}", row.name),
                    )
                })?);
            }
            flex_rows.push(flex);
        }
        let mut table = FlexTable::new("tenants", self.columns.flex_columns(), flex_rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir);
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.add_query = &self.columns.add_query;
        table.framed = false;
        table.actions = true;
        table.caption = "Tenants";
        if rows.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text("No tenants found.")));
        }
        render(table)
    }

    fn form(&self, scope: &Scope, identities: &[DirectoryTenant]) -> Result<Option<CreateForm>> {
        let Some(draft) = self.create.as_ref() else {
            return Ok(None);
        };
        let mut parents: Vec<&DirectoryTenant> = identities.iter().collect();
        parents.sort_by_key(|identity| identity.id);
        let mut summary = bilibi_ui::ErrorSummary::new("tenant-create-errors");
        for (id, label, errors) in [
            ("tenant-name", fields::NAME.label, draft.errors.name.clone()),
            (
                "tenant-parent",
                fields::PARENT.label,
                draft.errors.parent_id.clone(),
            ),
            (
                "tenant-primary-company",
                fields::PRIMARY_COMPANY.label,
                draft
                    .company_errors
                    .get("primary_company")
                    .cloned()
                    .unwrap_or_default(),
            ),
            (
                "tenant-additional-companies",
                fields::ADDITIONAL_COMPANIES.label,
                draft
                    .company_errors
                    .iter()
                    .filter(|(key, _)| key.starts_with("additional_companies"))
                    .flat_map(|(_, errors)| errors.clone())
                    .collect(),
            ),
        ] {
            for error in errors {
                summary.push(id, bilibi_ui::error_sentence(label, &error));
            }
        }
        let owner = draft
            .owner
            .clone()
            .unwrap_or_else(|| OwnerDraft::new(OWNER_NONE));
        for error in &owner.errors {
            summary.push("tenant-owner-email", error.clone());
        }
        Ok(Some(CreateForm {
            owner: owner.render(
                scope,
                Some("tenant"),
                "The owner can sign in to the new tenant and invite its people. You can also choose one later.",
            )?,
            summary,
            primary_company: Field::in_form("tenant", "primary_company")
                .id("tenant-primary-company")
                .label(fields::PRIMARY_COMPANY.label)
                .hint("The main legal entity of the tenant, for example: Acme Sdn Bhd")
                .required()
                .attr("maxlength", "160")
                .value(draft.primary_company.clone())
                .errors(
                    draft
                        .company_errors
                        .get("primary_company")
                        .cloned()
                        .unwrap_or_default(),
                ),
            additional_companies: Field::in_form("tenant", "additional_companies")
                .id("tenant-additional-companies")
                .label(fields::ADDITIONAL_COMPANIES.label)
                .kind(InputKind::Textarea)
                .hint("One company name per line, up to 99.")
                .value(draft.additional_companies.clone())
                .errors(
                    draft
                        .company_errors
                        .iter()
                        .filter(|(key, _)| key.starts_with("additional_companies"))
                        .flat_map(|(_, errors)| errors.clone())
                        .collect(),
                ),
            name: Field::in_form("tenant", "name")
                .id("tenant-name")
                .label("Tenant name")
                .hint("An easy-to-remember name, for example: Acme")
                .required()
                .attr("maxlength", "255")
                .value(draft.name.clone())
                .errors(draft.errors.name.clone()),
            parent: Field::in_form("tenant", "parent_id")
                .id("tenant-parent")
                .kind(InputKind::Select)
                .label(fields::PARENT.label)
                .prompt("None (top-level tenant)")
                .options(
                    parents
                        .iter()
                        .map(|identity| Choice::new(identity.name.clone(), identity.id.to_string()))
                        .collect(),
                )
                .value(draft.parent_id.clone())
                .errors(draft.errors.parent_id.clone()),
        }))
    }

    async fn body(&mut self, scope: &Scope, rows_changed: bool) -> Result<String> {
        if !self.may(scope, bilibi_tenancy::LIST).await? {
            return self.own_body(scope).await;
        }
        // Preserve the complete directory/parent picker while reading
        // through the bounded search contract in pages of at most 100.
        let mut identities = Vec::new();
        let mut page = 1;
        loop {
            let result = self
                .pages
                .contracts
                .read(
                    scope,
                    LIST,
                    &serde_json::json!({"page":page,"page_size":100}),
                )
                .await
                .map_err(contract_error)?;
            let rows = result["result"].as_array().ok_or(Error::Internal)?;
            for row in rows {
                identities.push(DirectoryTenant {
                    id: row["id"].as_i64().ok_or(Error::Internal)?,
                    parent_id: row["parent_id"].as_i64(),
                    name: row["name"].as_str().ok_or(Error::Internal)?.into(),
                    name_version: row["name_version"].as_i64().ok_or(Error::Internal)?,
                    status: row["status"]
                        .as_str()
                        .and_then(TenantStatus::parse)
                        .ok_or(Error::Internal)?,
                    is_platform_operator: row["is_platform_operator"]
                        .as_bool()
                        .ok_or(Error::Internal)?,
                    suspension: match row["suspension"].as_object() {
                        Some(suspension) => Some(Suspension {
                            at: suspension["at"].as_str().ok_or(Error::Internal)?.into(),
                            reason: suspension["reason"].as_str().ok_or(Error::Internal)?.into(),
                        }),
                        None => None,
                    },
                    needs_owner: row["needs_owner"].as_bool().unwrap_or(false),
                });
            }
            if rows.is_empty()
                || identities.len() as u64
                    >= result["meta"]["page"]["total"]
                        .as_u64()
                        .ok_or(Error::Internal)?
            {
                break;
            }
            page += 1;
        }
        let can_create = self.create_proof(scope).await?.is_some();
        let may = (
            self.may(scope, Move::Suspend.capability()).await?,
            self.may(scope, Move::Reactivate.capability()).await?,
            self.rename_allowed(scope, scope.tenant()).await?,
            can_create,
        );
        let display = self.display(scope).await?;
        let rows = present(
            &identities,
            self.list.sort_by.as_deref(),
            self.list.sort_dir == Some(SortDir::Desc),
        );
        if rows_changed {
            self.reload(&rows);
        }
        let actions = if can_create {
            render(CreateButton {
                noun: "Tenant",
                id: "tenants-add",
                event: "show_create",
                ..CreateButton::default()
            })?
        } else {
            Html::EMPTY
        };
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        TenantsView {
            title_actions: Html::EMPTY,
            flash,
            actions,
            table: self.table(&rows, &display, may)?,
            create: self.form(scope, &identities)?,
            moving: self.moving.as_ref().map(MoveDraft::render).transpose()?,
            owning: self
                .owning
                .as_ref()
                .map(|draft| draft.render(scope))
                .transpose()?,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    /// One live event. Returns whether the rows changed, so the columns reload.
    async fn event(
        &mut self,
        scope: &Scope,
        credential: &str,
        value: &serde_json::Value,
    ) -> Result<bool> {
        self.notice.clear();
        let get = |key: &str| value.get(key).and_then(serde_json::Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "save_field" => {
                if get("field") != Some("name") {
                    return Err(Error::Invalid);
                }
                let id = params::positive_id(get("id")).ok_or(Error::Invalid)?;
                let submitted = get("value").ok_or(Error::Invalid)?;
                let original = get("original").ok_or(Error::Invalid)?;
                let call = Call {
                    scope,
                    credential,
                    service: PAGES,
                    event: "save_field",
                    contract: crate::RENAME,
                };
                let read_contract = if self.may(scope, bilibi_tenancy::LIST).await? {
                    crate::GET
                } else {
                    crate::DETAIL
                };
                let mut outcome = Err(ContractError::Backend(Error::Conflict));
                for _ in 0..3 {
                    let current = match self
                        .pages
                        .contracts
                        .read(scope, read_contract, &serde_json::json!({"tenant_id":id}))
                        .await
                    {
                        Ok(value) => value,
                        Err(error) => {
                            outcome = Err(error);
                            break;
                        }
                    };
                    let tenant = &current["result"];
                    if tenant["name"].as_str() != Some(original) {
                        break;
                    }
                    let version = tenant["name_version"].as_i64().ok_or(Error::Internal)?;
                    outcome = self
                        .pages
                        .contracts
                        .submit(
                            &call,
                            serde_json::json!({"tenant_id":id,"name":submitted,"version":version}),
                        )
                        .await;
                    if !matches!(outcome, Err(ContractError::Backend(Error::Conflict))) {
                        break;
                    }
                }
                let status = match outcome {
                    Ok(_) => CommitStatus::Saved,
                    Err(ContractError::InvalidInput(fields)) => {
                        let messages: Vec<&str> = fields
                            .get("name")
                            .into_iter()
                            .flatten()
                            .map(String::as_str)
                            .collect();
                        CommitStatus::refusal("Name", submitted, &messages)
                    }
                    Err(ContractError::Backend(Error::Conflict)) => CommitStatus::refusal(
                        "Name",
                        submitted,
                        &["has changed since this edit began; cancel and try again"],
                    ),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.notice = "You do not have permission to rename this tenant.".into();
                        self.statuses.clear_saved();
                        CommitStatus::Error(self.notice.clone())
                    }
                    Err(ContractError::Backend(
                        error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                    )) => return Err(error),
                    Err(_) => CommitStatus::failure(),
                };
                self.statuses.put(format!("name-{id}"), status);
                Ok(true)
            }
            "clear-flash" => {
                self.flash = None;
                Ok(false)
            }
            "sort" => {
                // The source ignores an unknown column; a known one toggles.
                if let Some(column) = get("sort") {
                    if self.list.next_sort(column) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            "grid" => {
                let params: HashMap<String, String> = value
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(key, value)| {
                        let text = match value {
                            serde_json::Value::String(text) => text.clone(),
                            serde_json::Value::Number(number) => number.to_string(),
                            _ => return None,
                        };
                        Some((key.clone(), text))
                    })
                    .collect();
                match self.columns.handle(&params) {
                    ColumnsOutcome::Sort(column) => Ok(self.list.next_sort(&column)),
                    ColumnsOutcome::Update | ColumnsOutcome::Noop => Ok(false),
                }
            }
            "show_create" => {
                if self.create_proof(scope).await?.is_some() {
                    self.create = Some(Draft::default());
                } else {
                    self.flash(StatusKind::Error, DENIED);
                }
                Ok(false)
            }
            "cancel_create" => {
                self.create = None;
                Ok(false)
            }
            "request_owner" => {
                let id = params::positive_id(get("id")).ok_or(Error::Invalid)?;
                if self.create_proof(scope).await?.is_none() {
                    self.flash(StatusKind::Error, OWNER_DENIED);
                    return Ok(false);
                }
                // The name and the open choice come from the directory, never
                // from the event.
                let tenant = match self
                    .pages
                    .contracts
                    .read(scope, crate::GET, &serde_json::json!({"tenant_id":id}))
                    .await
                {
                    Ok(value) => value["result"].clone(),
                    Err(ContractError::NotFound) => {
                        self.flash(StatusKind::Error, "That tenant no longer exists.");
                        return Ok(true);
                    }
                    Err(error) => return Err(contract_error(error)),
                };
                if tenant["needs_owner"] != true || tenant["status"] != "active" {
                    self.flash(
                        StatusKind::Error,
                        "This tenant already has accounts. Its people are invited from inside it.",
                    );
                    return Ok(true);
                }
                self.owning = Some(OwnerDialogDraft {
                    id,
                    name: tenant["name"].as_str().ok_or(Error::Internal)?.into(),
                    owner: OwnerDraft::new(OWNER_SELF),
                });
                Ok(false)
            }
            "owner_changed" => {
                if let Some(draft) = &mut self.owning {
                    draft.owner.take(get("owner"), get("owner_email"));
                }
                Ok(false)
            }
            "cancel_owner" => {
                self.owning = None;
                Ok(false)
            }
            "confirm_owner" => {
                let Some(draft) = &mut self.owning else {
                    return Ok(false);
                };
                let Some(Some(email)) = draft.owner.input(scope) else {
                    return Ok(false);
                };
                let call = Call {
                    scope,
                    credential,
                    service: PAGES,
                    event: "confirm_owner",
                    contract: ADD_OWNER,
                };
                let input = serde_json::json!({"tenant_id":draft.id,"owner_email":email});
                match self.pages.contracts.submit(&call, input).await {
                    Ok(_) => {
                        let done = draft.owner.done(scope, &draft.name);
                        self.reload = draft.owner.choice == OWNER_SELF;
                        self.owning = None;
                        self.flash(StatusKind::Success, done);
                        Ok(true)
                    }
                    Err(ContractError::InvalidInput(mut fields)) => {
                        if let Some(errors) = fields.remove("owner_email") {
                            draft.owner.errors = errors
                                .iter()
                                .map(|error| {
                                    bilibi_ui::error_sentence(fields::OWNER_EMAIL.label, error)
                                })
                                .collect();
                            if draft.owner.choice == OWNER_SELF {
                                let message = draft.owner.errors.join(" ");
                                self.owning = None;
                                self.flash(StatusKind::Error, message);
                                return Ok(true);
                            }
                            return Ok(false);
                        }
                        let message = fields
                            .into_values()
                            .flatten()
                            .next()
                            .map(|error| bilibi_ui::error_sentence("First owner", &error))
                            .unwrap_or_else(|| "The owner was not chosen.".into());
                        self.owning = None;
                        self.flash(StatusKind::Error, message);
                        Ok(true)
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.owning = None;
                        self.flash(StatusKind::Error, OWNER_DENIED);
                        Ok(false)
                    }
                    Err(ContractError::NotFound) => {
                        self.owning = None;
                        self.flash(StatusKind::Error, "That tenant no longer exists.");
                        Ok(true)
                    }
                    Err(error) => Err(contract_error(error)),
                }
            }
            "request_suspend" | "request_reactivate" => {
                let change = if get("type") == Some("request_suspend") {
                    Move::Suspend
                } else {
                    Move::Reactivate
                };
                let id = params::positive_id(get("id")).ok_or(Error::Invalid)?;
                if !self.may(scope, change.capability()).await? {
                    self.flash(StatusKind::Error, MOVE_DENIED);
                    return Ok(false);
                }
                // The name and standing come from the directory, never from the
                // event: a stale or forged row cannot name another tenant.
                let result = self
                    .pages
                    .contracts
                    .read(scope, crate::GET, &serde_json::json!({"tenant_id":id}))
                    .await;
                let tenant = match result {
                    Ok(value) => value["result"].clone(),
                    Err(ContractError::NotFound) => {
                        self.flash(StatusKind::Error, "That tenant no longer exists.");
                        return Ok(true);
                    }
                    Err(error) => return Err(contract_error(error)),
                };
                let status = tenant["status"].as_str().and_then(TenantStatus::parse);
                if status.and_then(|status| status.after(change)).is_none()
                    || (change == Move::Suspend && tenant["is_platform_operator"] == true)
                {
                    self.flash(
                        StatusKind::Error,
                        "This tenant's status changed. Review it and try again.",
                    );
                    return Ok(true);
                }
                self.moving = Some(MoveDraft {
                    id,
                    name: tenant["name"].as_str().ok_or(Error::Internal)?.into(),
                    change,
                    reason: String::new(),
                    error: None,
                });
                Ok(false)
            }
            "move_reason" => {
                if let Some(draft) = &mut self.moving {
                    draft.reason = get("reason")
                        .unwrap_or_default()
                        .chars()
                        .take(bilibi_tenancy::REASON_MAX + 1)
                        .collect();
                    draft.error = None;
                }
                Ok(false)
            }
            "cancel_move" => {
                self.moving = None;
                Ok(false)
            }
            "confirm_suspend" | "confirm_reactivate" => {
                let Some(draft) = &mut self.moving else {
                    return Ok(false);
                };
                if draft.event() != get("type").unwrap_or_default() {
                    return Err(Error::Invalid);
                }
                let Some(reason) = draft.ready() else {
                    return Ok(false);
                };
                let call = Call {
                    scope,
                    credential,
                    service: PAGES,
                    event: draft.event(),
                    contract: draft.contract(),
                };
                let input = serde_json::json!({"tenant_id":draft.id,"reason":reason});
                let done = match draft.change {
                    Move::Suspend => format!("{} is suspended.", draft.name),
                    Move::Reactivate => format!("{} is active again.", draft.name),
                };
                match self.pages.contracts.submit(&call, input).await {
                    Ok(_) => {
                        self.moving = None;
                        self.flash(StatusKind::Success, done);
                        Ok(true)
                    }
                    Err(ContractError::InvalidInput(mut fields)) => {
                        if let Some(errors) = fields.remove("reason") {
                            draft.error = errors
                                .first()
                                .map(|error| bilibi_ui::error_sentence("Reason", error));
                            return Ok(false);
                        }
                        let message = fields
                            .remove("tenant_id")
                            .and_then(|errors| errors.into_iter().next())
                            .map(|error| format!("{} {error}.", draft.name))
                            .unwrap_or_else(|| "The tenant's status was not changed.".into());
                        self.moving = None;
                        self.flash(StatusKind::Error, message);
                        Ok(true)
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.moving = None;
                        self.flash(StatusKind::Error, MOVE_DENIED);
                        Ok(false)
                    }
                    Err(ContractError::NotFound) => {
                        self.moving = None;
                        self.flash(StatusKind::Error, "That tenant no longer exists.");
                        Ok(true)
                    }
                    Err(error) => Err(contract_error(error)),
                }
            }
            "create" => {
                let Some(_) = self.create_proof(scope).await? else {
                    self.flash(StatusKind::Error, DENIED);
                    return Ok(false);
                };
                let posted = params::form_values_checked(value, "tenant", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let field = |key: &str| posted.get(key).cloned().unwrap_or_default();
                // The source's changeset trims the name before validation, so
                // the draft echoed back with an error is the trimmed one.
                // A radio the submit did not carry keeps the choice the dialog
                // last reported, never silently "No one".
                let mut owner = self
                    .create
                    .as_ref()
                    .and_then(|draft| draft.owner.clone())
                    .unwrap_or_else(|| OwnerDraft::new(OWNER_NONE));
                owner.take(Some(&field("owner")), Some(&field("owner_email")));
                let mut draft = Draft {
                    name: field("name").trim().to_owned(),
                    parent_id: field("parent_id"),
                    errors: TenantErrors::default(),
                    primary_company: field("primary_company"),
                    additional_companies: field("additional_companies"),
                    company_errors: BTreeMap::new(),
                    owner: Some(owner),
                };
                let Some(owner_email) = draft.owner.as_mut().and_then(|owner| owner.input(scope))
                else {
                    self.create = Some(draft);
                    return Ok(false);
                };
                let parent_id = params::blank_to_none(Some(&draft.parent_id));
                let parent = parent_id.map(|text| params::positive_id(Some(&text)));
                if parent == Some(None) {
                    // A parent that is not an id cannot be cast, as the source's
                    // changeset reports.
                    draft.errors.parent_id.push("is invalid".into());
                    self.create = Some(draft);
                    return Ok(false);
                }
                let mut input = serde_json::json!({
                    "name":draft.name,
                    "primary_company":draft.primary_company,
                    "additional_companies":draft.additional_companies.lines().map(str::trim).filter(|line|!line.is_empty()).collect::<Vec<_>>()
                });
                if let Some(parent) = parent.flatten() {
                    input["parent_id"] = serde_json::json!(parent);
                }
                if let Some(email) = owner_email {
                    input["owner_email"] = serde_json::json!(email);
                }
                let call = Call {
                    scope,
                    credential,
                    service: PAGES,
                    event: "create",
                    contract: CREATE,
                };
                match self.pages.contracts.submit(&call, input).await {
                    Ok(_) => {
                        let message = match draft.owner.as_ref() {
                            Some(owner) if owner.choice != OWNER_NONE => format!(
                                "Tenant and companies created. {}",
                                owner.done(scope, &draft.name)
                            ),
                            _ => "Tenant and companies created. Nobody can sign in to it until you choose its first owner.".into(),
                        };
                        self.reload = draft
                            .owner
                            .as_ref()
                            .is_some_and(|owner| owner.choice == OWNER_SELF);
                        self.create = None;
                        self.flash(StatusKind::Success, message);
                        Ok(true)
                    }
                    Err(ContractError::InvalidInput(mut fields)) => {
                        draft.errors.name = fields.remove("name").unwrap_or_default();
                        draft.errors.parent_id = fields.remove("parent_id").unwrap_or_default();
                        if let (Some(errors), Some(owner)) =
                            (fields.remove("owner_email"), draft.owner.as_mut())
                        {
                            owner.errors = errors
                                .iter()
                                .map(|error| {
                                    bilibi_ui::error_sentence(fields::OWNER_EMAIL.label, error)
                                })
                                .collect();
                        }
                        draft.company_errors = fields;
                        self.create = Some(draft);
                        Ok(false)
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash(StatusKind::Error, DENIED);
                        Ok(false)
                    }
                    Err(error) => Err(contract_error(error)),
                }
            }
            _ => Err(Error::Invalid),
        }
    }
}

impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "tenants").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "tenants").then_some("Tenants")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if request.operation != "tenants" {
                return Err(Error::NotFound);
            }
            let mut page = TenantsPage::new(self, request.query)?;
            page.open_from(scope, request.query).await?;
            let html = page.body(scope, true).await?;
            Ok(PageBody {
                html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if request.operation != "tenants" {
                return Err(Error::NotFound);
            }
            let mut page = TenantsPage::new(self, request.query)?;
            page.open_from(scope, request.query).await?;
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(page);
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for TenantsPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let rows_changed = match request.input {
                LiveInput::Refresh => true,
                LiveInput::Params(values) => {
                    self.list =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.open_from(request.scope, values).await?;
                    true
                }
                LiveInput::Event(value) => {
                    self.event(request.scope, request.credential, value).await?
                }
            };
            let html = self.body(request.scope, rows_changed).await?;
            if std::mem::take(&mut self.reload) {
                return Ok(LiveBody {
                    redirect: Some("/tenancy/tenants".into()),
                    flash: self.flash.take(),
                    ..LiveBody::default()
                });
            }
            Ok(LiveBody {
                html,
                query: self.query(),
                notice: self.notice.clone(),
                ..LiveBody::default()
            })
        })
    }
}

pub(super) fn contract_error(error: ContractError) -> Error {
    match error {
        ContractError::Backend(error) => error,
        ContractError::Forbidden => Error::Forbidden,
        ContractError::NotFound => Error::NotFound,
        ContractError::InvalidInput(_) => Error::Invalid,
        _ => Error::Internal,
    }
}
