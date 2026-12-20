//! [`crate::STAFF_PATH`] (`core/portal.pages`, operation
//! `portal`): the tenant's customer portal on its public site (whether it
//! is on and takes requests for an account), its invitations and the
//! customer accounts they made. The site itself is the Public site page's.
//! The page follows the tenants list of
//! `core/tenant` (a FlexTable on ListState and an add dialog)
//! and the account create form of `core/user` (a Person, then one of its
//! affiliations).
//!
//! The route asks for `VIEW`; the page asks for `MANAGE` before it offers a
//! write and again before each one. Every write goes through the operation
//! contracts agents call (`operations.rs`), so a page and an agent are
//! refused alike. A refusal is a flash or a field error, never a cleared page.
use crate::{
    facade::{Invitation, PortalService, Site, Status},
    operations::{ACCOUNT_RESTORE, ACCOUNT_REVOKE, APPROVE, INVITE, OPTIONS_SET, REJECT, REVOKE},
    registration::RegistrationStatus,
    roles_ui::{
        account_builtins, builtins, contract_error, load_modal as load_roles_modal, optional_id,
        request_builtins, role_badges, role_event_spec, status_badge_kind, summary,
    },
    MANAGE, PAGES,
};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_party_ids::{AffiliationId, PersonId};
use bilibi_records as records;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{
    LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest,
};
use bilibi_ui::{
    flex_table::{Cell, Instant, InstantView},
    params, Badge, BadgeKind, Button, Choice, CreateButton, ErrorSummary, Fact, Facts, Field,
    FlashMap, FlexRow, FlexTable, Html, IconButton, InputKind, ListColumns, ListSpec, ListState,
    PageCounts, Pagination, StatusKind, TableEmpty, NO_FLASH,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "core/portal",
    static INVITATIONS = bilibi_table_columns::TableColumns::new("customer_invitations")
        .labels(&[
            ("accepted_at", "Accepted"),
            ("delivery", "Email sent"),
            ("delivery_at", "Email sent at"),
            ("revoked_at", "Taken back"),
        ])
        .references(&[
            ("affiliation_id", "person_affiliations"),
            ("invited_by", "users"),
            ("organisation_id", "companies"),
            ("person_id", "persons"),
            ("user_id", "users"),
        ])
        .shown(&[("organisation_id", "company"), ("expires_at", "expires")]);
    static ACCOUNTS = bilibi_table_columns::TableColumns::new("users")
        .viewed_by(&["admin.user.view", "admin.user.list"])
        .shown(&[("organisation_id", "company"), ("status", "access")]);
    static REGISTRATIONS = bilibi_table_columns::TableColumns::new("customer_registrations")
        .labels(&[
            ("company_name", "Company (as typed)"),
            ("decided_by", "Decided by"),
            ("invitation_id", "Invitation"),
            ("verified_at", "Email confirmed"),
        ])
        .references(&[
            ("decided_by", "users"),
            ("invitation_id", "customer_invitations"),
        ])
        .shown(&[("decision", "status"), ("created_at", "requested")]);
}

/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "Where your customers sign in, and who has been invited.";
/// The record kind the invite dialog's picker searches (`core/person`).
const PERSON_KIND: &str = "person";
/// The drop target of the invite review (`lib.rs`, `bilibi_records::drop_target!`).
pub(crate) const INVITE_TARGET: &str = "portal.invite";
const DENIED: &str = "You do not have permission to manage the customer portal.";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];

/// Newest first, paged; no sort or search.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("customer invitations list spec")
});

/// The customer accounts, newest first, paged under their own `accounts_`
/// parameters beside the invitations.
static ACCOUNTS_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        omit_defaults: true,
        param_prefix: "accounts_".into(),
        ..ListSpec::default()
    }
    .shared()
    .expect("customer accounts list spec")
});

/// The requests for an account, newest first, under `requests_` parameters.
static REQUESTS_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        omit_defaults: true,
        param_prefix: "requests_".into(),
        ..ListSpec::default()
    }
    .shared()
    .expect("customer requests list spec")
});

bilibi_ui::record_fields! { "core/portal", pub(crate) mod fields {
    NAME: bilibi_ui::RecordField::new("name", "Name", bilibi_ui::RecordFieldType::String),
    EMAIL: bilibi_ui::RecordField::new("email", "Email", bilibi_ui::RecordFieldType::String),
    COMPANY: bilibi_ui::RecordField::new("company", "Company", bilibi_ui::RecordFieldType::String),
    STATUS: bilibi_ui::RecordField::new("status", "Status", bilibi_ui::RecordFieldType::String),
    EXPIRES: bilibi_ui::RecordField::new("expires", "Link expires", bilibi_ui::RecordFieldType::DateTime),
    PERSON: bilibi_ui::RecordField::new("person_id", "Person", bilibi_ui::RecordFieldType::Integer).excluded("Chosen in the invite dialog; the list names the invitation"),
    AFFILIATION: bilibi_ui::RecordField::new("affiliation_id", "Signs in under", bilibi_ui::RecordFieldType::Integer).excluded("Shown as the company column"),
    ACCESS: bilibi_ui::RecordField::new("access", "Portal access", bilibi_ui::RecordFieldType::String),
    ROLES: bilibi_ui::RecordField::new("roles", "Portal roles", bilibi_ui::RecordFieldType::String),
    REGISTRATION: bilibi_ui::RecordField::new("registration", "Customers may request an account", bilibi_ui::RecordFieldType::Boolean).excluded("A fact of the portal site, not of an invitation"),
    COMPANY_NAME: bilibi_ui::RecordField::new("company_name", "Company (as typed)", bilibi_ui::RecordFieldType::String),
    REQUESTED: bilibi_ui::RecordField::new("requested", "Request", bilibi_ui::RecordFieldType::String),
} }

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub struct Pages {
    pub access: Arc<PortalService>,
    pub users: Arc<bilibi_user::UserService>,
    pub persons: Arc<bilibi_person::PersonService>,
    pub records: Arc<bilibi_records::Records>,
    pub affiliations: Arc<bilibi_affiliation::AffiliationService>,
    pub contracts: Arc<PageContracts>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

#[derive(Clone, Debug, Default)]
struct OptionsDraft {
    registration: bool,
    version: Option<i64>,
    errors: BTreeMap<String, Vec<String>>,
}
#[derive(Clone, Debug, Default)]
struct InviteDraft {
    /// Approving this confirmed request: the name and address are its own.
    registration: Option<i64>,
    person: Option<PersonId>,
    /// The chosen Person as the records reader names it, for its pill.
    chosen: Option<bilibi_records::Resolved>,
    /// The picker's typed text and the Persons it found.
    query: String,
    hits: Vec<bilibi_records::Hit>,
    affiliation: Option<AffiliationId>,
    name: String,
    email: String,
    errors: BTreeMap<String, Vec<String>>,
}

struct OptionsForm {
    summary: ErrorSummary,
    registration: Field,
}
struct InviteForm {
    summary: ErrorSummary,
    person: Html,
    affiliation: Option<Field>,
    name: Field,
    email: Field,
}

#[derive(Template)]
#[template(path = "portal.html")]
struct View<'a> {
    flash: FlashMap<'a>,
    actions: Html,
    options_form: Option<OptionsForm>,
    site_facts: Html,
    table: Html,
    accounts: Html,
    roles_modal: Html,
    reset_dialog: Html,
    requests: Html,
    invite: Option<InviteForm>,
    invite_title: &'a str,
    invite_submit: &'a str,
    revoke: bool,
    revoke_access: bool,
    reject: bool,
}

struct PortalPage {
    pages: Pages,
    list: ListState,
    columns: ListColumns,
    accounts: ListState,
    account_columns: ListColumns,
    linked_recovery: Option<(i64, i64)>,
    reset_account: Option<(i64, i64, String)>,
    reset_error: Option<String>,
    requests: ListState,
    request_columns: ListColumns,
    /// The request a rejection waits to confirm.
    reject: Option<i64>,
    options: Option<OptionsDraft>,
    invite: Option<InviteDraft>,
    revoke: Option<i64>,
    /// The customer account a revoke of access waits to confirm.
    revoke_access: Option<i64>,
    /// The customer account whose portal roles modal is open.
    roles_account: Option<i64>,
    flash: Option<(StatusKind, String)>,
}

/// An approval's name and address are the request's own: shown, not edited.
fn approval(field: Field, draft: &InviteDraft) -> Field {
    if draft.registration.is_some() {
        field
            .disabled()
            .hint("From the request; the invitation goes to this confirmed address.")
    } else {
        field
    }
}

impl PortalPage {
    fn new(pages: &Pages, query: &HashMap<String, String>) -> Result<Self> {
        Ok(Self {
            pages: pages.clone(),
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            // columns: INVITATIONS
            columns: ListColumns::mount("customer-invitations", builtins())
                .map_err(|_| Error::Internal)?,
            accounts: ListState::parse(query, ACCOUNTS_SPEC.clone())
                .map_err(|_| Error::Internal)?,
            // columns: ACCOUNTS
            account_columns: ListColumns::mount("customer-accounts", account_builtins())
                .map_err(|_| Error::Internal)?,
            linked_recovery: query
                .get("recoveryTenant")
                .and_then(|tenant| params::positive_id(Some(tenant)))
                .zip(
                    query
                        .get("recoveryAccount")
                        .and_then(|user| params::positive_id(Some(user))),
                ),
            reset_account: None,
            reset_error: None,
            requests: ListState::parse(query, REQUESTS_SPEC.clone())
                .map_err(|_| Error::Internal)?,
            // columns: REGISTRATIONS
            request_columns: ListColumns::mount("customer-requests", request_builtins())
                .map_err(|_| Error::Internal)?,
            reject: None,
            options: None,
            invite: None,
            revoke: None,
            revoke_access: None,
            roles_account: None,
            flash: None,
        })
    }
    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }
    async fn can_manage(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        match bilibi_authz::authorize_key(&**client, scope, MANAGE).await {
            Ok(()) => Ok(true),
            Err(Error::Forbidden) => Ok(false),
            Err(error) => Err(error),
        }
    }
    async fn display(&self, db: &Db, scope: &Scope) -> Result<DisplayContext> {
        let client = db.get().await?;
        let locale = self
            .pages
            .locales
            .resolve(&**client, scope, None)
            .await?
            .locale;
        self.pages
            .display
            .display(&**client, scope, None, locale)
            .await
    }
    async fn site(&self, db: &Db, scope: &Scope) -> Result<Option<Site>> {
        let client = db.get().await?;
        self.pages.access.site(&**client, scope).await
    }
    async fn invitations(&self, db: &Db, scope: &Scope) -> Result<(Vec<Invitation>, u64)> {
        let client = db.get().await?;
        let (rows, total) = self
            .pages
            .access
            .invitations(
                &**client,
                scope,
                self.list.page as i64,
                self.list.page_size as i64,
            )
            .await?;
        Ok((rows, total as u64))
    }
    async fn companies(
        &self,
        db: &Db,
        scope: &Scope,
        rows: &[Invitation],
    ) -> Result<HashMap<i64, String>> {
        let client = db.get().await?;
        let mut names = HashMap::new();
        for id in rows.iter().filter_map(|row| row.organisation) {
            if let std::collections::hash_map::Entry::Vacant(entry) = names.entry(id) {
                if let Some(identity) = bilibi_company::identity(&**client, scope, id).await? {
                    entry.insert(identity.display_name);
                }
            }
        }
        Ok(names)
    }

    async fn table(&mut self, db: &mut Db, scope: &Scope, can_manage: bool) -> Result<Html> {
        let (rows, total) = self.invitations(db, scope).await?;
        let companies = self.companies(db, scope, &rows).await?;
        let display = self.display(db, scope).await?;
        self.columns.load(&rows, |row| row.id.to_string());
        let mut flex_rows = Vec::with_capacity(rows.len());
        for row in &rows {
            let expires = jiff::Timestamp::try_from(row.expires_at).map_err(|_| Error::Internal)?;
            let rendered = display.render(expires, Format::DateTime, Precision::Minute);
            let mut flex = FlexRow::new(row.id.to_string())
                .slot("name", Html::text(&row.name))
                .slot("email", Html::text(&row.email))
                .slot(
                    "company",
                    Html::text(
                        row.organisation
                            .and_then(|id| companies.get(&id))
                            .map_or("—", String::as_str),
                    ),
                )
                .slot(
                    "status",
                    render(Badge {
                        kind: status_badge_kind(row.status),
                        dot: true,
                        class: "",
                        body: Html::text(row.status.label()),
                    })?,
                )
                .cell(
                    "expires",
                    Cell::instant(bilibi_ui::Instant::new(
                        &rendered.iso,
                        &rendered.text,
                        &rendered.company,
                        &rendered.utc,
                        rendered.mode.as_str(),
                    )),
                );
            flex.dom_id = Some(format!("customer-invitation-{}", row.id));
            let id = row.id.to_string();
            if can_manage && row.status != Status::Accepted {
                // A new link to the same person and address; the old one
                // stops working.
                let resend_id = format!("customer-invitation-resend-{}", row.id);
                flex.actions = render(IconButton {
                    id: &resend_id,
                    event: "resend",
                    name: "id",
                    value: &id,
                    ..IconButton::new("arrow-path", "Send a new invitation link")
                })?;
            }
            if can_manage && row.status.open() {
                let button_id = format!("customer-invitation-revoke-{}", row.id);
                flex.actions.push(&render(IconButton {
                    id: &button_id,
                    event: "revoke",
                    name: "id",
                    value: &id,
                    ..IconButton::new("x-circle", "Revoke invitation")
                })?);
            }
            flex_rows.push(flex);
        }
        let counts = PageCounts::new(self.list.page, self.list.page_size, total);
        INVITATIONS
            .load(db, scope, &mut self.columns, rows.iter().map(|row| row.id))
            .await?;
        let mut columns = self.columns.flex_columns();
        if let Some(expires) = columns.iter_mut().find(|column| column.id == "expires") {
            expires.kind = bilibi_ui::flex_table::ColumnKind::Field;
        }
        let mut table = FlexTable::new("customer-invitations", columns, flex_rows).pagination(
            Pagination::new("customer-invitations-pagination", counts, &PAGE_SIZES),
        );
        self.columns.apply_to(&mut table);
        table.framed = false;
        table.actions = can_manage;
        table.caption = "Invitations";
        if rows.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(if can_manage {
                "No invitations yet. Invite a customer to give them portal access."
            } else {
                "No invitations yet."
            })));
        }
        render(table)
    }

    /// The customer accounts invitations made, with revoke and restore.
    async fn accounts_table(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        can_manage: bool,
    ) -> Result<Html> {
        let (mut rows, mut total) = {
            let client = db.get().await?;
            self.pages
                .access
                .accounts(
                    &**client,
                    scope,
                    self.accounts.page as i64,
                    self.accounts.page_size as i64,
                )
                .await?
        };
        let reset_requests = {
            let client = db.get().await?;
            if let Some((tenant, id)) = self
                .linked_recovery
                .filter(|(tenant, _)| *tenant != scope.tenant())
            {
                let requests =
                    bilibi_user::customer_reset_requests(&**client, scope, tenant, &[id]).await?;
                rows = bilibi_user::recovery_customer_account(&**client, scope, tenant, id)
                    .await?
                    .into_iter()
                    .collect();
                total = rows.len() as i64;
                requests
            } else {
                let mut ids: Vec<_> = rows.iter().map(|row| row.id).collect();
                let linked = self.linked_recovery.map(|(_, id)| id);
                if let Some(id) = linked {
                    ids.push(id);
                }
                let requests =
                    bilibi_user::customer_reset_requests(&**client, scope, scope.tenant(), &ids)
                        .await?;
                if let Some(id) = linked
                    .filter(|id| requests.contains_key(id) && !rows.iter().any(|row| row.id == *id))
                {
                    if let Some(account) =
                        bilibi_user::customer_account(&**client, scope, id, false).await?
                    {
                        rows.insert(0, account);
                    }
                }
                requests
            }
        };
        let display = self.display(db, scope).await?;
        let cross_tenant = self
            .linked_recovery
            .is_some_and(|(tenant, _)| tenant != scope.tenant());
        let account_roles = if cross_tenant || rows.is_empty() {
            BTreeMap::new()
        } else {
            let client = db.get().await?;
            let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
            self.pages
                .access
                .account_roles(&**client, scope, &ids)
                .await?
        };
        let companies = {
            let client = db.get().await?;
            let mut names = HashMap::new();
            for id in rows
                .iter()
                .filter_map(|row| (!cross_tenant).then_some(row.organisation).flatten())
            {
                if let std::collections::hash_map::Entry::Vacant(entry) = names.entry(id) {
                    if let Some(identity) = bilibi_company::identity(&**client, scope, id).await? {
                        entry.insert(identity.display_name);
                    }
                }
            }
            names
        };
        self.account_columns.load(&rows, |row| row.id.to_string());
        let mut flex_rows = Vec::with_capacity(rows.len());
        for row in &rows {
            let assigned = account_roles.get(&row.id).map(Vec::as_slice).unwrap_or(&[]);
            let mut flex = FlexRow::new(row.id.to_string())
                .slot("name", Html::text(&row.name))
                .slot("email", Html::text(&row.email))
                .slot(
                    "company",
                    Html::text(
                        row.organisation
                            .and_then(|id| companies.get(&id))
                            .map_or("—", String::as_str),
                    ),
                )
                .slot("roles", role_badges(assigned)?)
                .slot(
                    "access",
                    render(Badge {
                        kind: if row.active {
                            BadgeKind::Success
                        } else {
                            BadgeKind::Neutral
                        },
                        dot: true,
                        class: "",
                        body: Html::text(if row.active { "Active" } else { "Revoked" }),
                    })?,
                );
            flex.dom_id = Some(format!("customer-account-{}", row.id));
            if can_manage {
                let id = row.id.to_string();
                if !cross_tenant {
                    let roles_button_id = format!("customer-account-roles-{}", row.id);
                    flex.actions.push(&render(IconButton {
                        id: &roles_button_id,
                        event: "open_roles",
                        name: "id",
                        value: &id,
                        ..IconButton::new("key", "Manage portal roles")
                    })?);
                }
                let button_id = format!("customer-account-access-{}", row.id);
                flex.actions.push(&render(IconButton {
                    id: &button_id,
                    event: if row.active {
                        "revoke_access"
                    } else {
                        "restore_access"
                    },
                    name: "id",
                    value: &id,
                    ..if row.active {
                        IconButton::new("no-symbol", "Revoke portal access")
                    } else {
                        IconButton::new("arrow-uturn-left", "Restore portal access")
                    }
                })?);
            }
            if let Some(at) = reset_requests.get(&row.id) {
                let at = jiff::Timestamp::try_from(*at).map_err(|_| Error::Internal)?;
                let time = display.render(at, Format::DateTime, Precision::Minute);
                let instant = Instant::new(
                    &time.iso,
                    &time.text,
                    &time.company,
                    &time.utc,
                    time.mode.as_str(),
                );
                let mut label = Html::text("2FA reset requested · ");
                label.push(&render(InstantView {
                    id: &format!("customer-account-reset-at-{}", row.id),
                    instant: &instant,
                })?);
                let mut access = flex.slots.remove("access").unwrap_or_default();
                access.push(&render(Badge {
                    kind: BadgeKind::Warning,
                    dot: false,
                    class: "",
                    body: label,
                })?);
                flex.slots.insert("access".into(), access);
                flex.actions.push(&render(IconButton {
                    id: &format!("customer-account-reset-{}", row.id),
                    event: "request_reset_two_factor",
                    name: "id",
                    value: &row.id.to_string(),
                    ..IconButton::new("shield-check", "Reset 2FA")
                })?);
            }
            flex_rows.push(flex);
        }
        let counts = PageCounts::new(self.accounts.page, self.accounts.page_size, total as u64);
        let mut pagination = Pagination::new("customer-accounts-pagination", counts, &PAGE_SIZES);
        pagination.page_event = "accounts_page";
        pagination.filters_event = "accounts_filters";
        // A recovery link can list another tenant's account; only this tenant's load.
        let ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        ACCOUNTS
            .load(db, scope, &mut self.account_columns, ids)
            .await?;
        let mut table = FlexTable::new(
            "customer-accounts",
            self.account_columns.flex_columns(),
            flex_rows,
        )
        .pagination(pagination);
        self.account_columns.apply_to(&mut table);
        table.event = "accounts_grid";
        table.framed = false;
        table.actions = can_manage || !reset_requests.is_empty();
        table.caption = "Customer accounts";
        if rows.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No customer accounts yet. An account is made when a customer accepts an invitation.",
            )));
        }
        render(table)
    }

    /// The requests for an account, with approve and reject on confirmed ones.
    async fn requests_table(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        can_manage: bool,
    ) -> Result<Html> {
        let (rows, total) = {
            let client = db.get().await?;
            self.pages
                .access
                .registrations(
                    &**client,
                    scope,
                    self.requests.page as i64,
                    self.requests.page_size as i64,
                )
                .await?
        };
        self.request_columns.load(&rows, |row| row.id.to_string());
        let mut flex_rows = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut flex = FlexRow::new(row.id.to_string())
                .slot("name", Html::text(&row.name))
                .slot("email", Html::text(&row.email))
                .slot(
                    "company_name",
                    Html::text(row.company.as_deref().unwrap_or("—")),
                )
                .slot(
                    "requested",
                    render(Badge {
                        kind: match row.status {
                            RegistrationStatus::Waiting => BadgeKind::Warning,
                            RegistrationStatus::Approved => BadgeKind::Success,
                            _ => BadgeKind::Neutral,
                        },
                        dot: true,
                        class: "",
                        body: Html::text(row.status.label()),
                    })?,
                );
            flex.dom_id = Some(format!("customer-request-{}", row.id));
            if can_manage && row.status == RegistrationStatus::Waiting {
                let id = row.id.to_string();
                let (approve_id, reject_id) = (
                    format!("customer-request-approve-{}", row.id),
                    format!("customer-request-reject-{}", row.id),
                );
                flex.actions = render(IconButton {
                    id: &approve_id,
                    event: "approve",
                    name: "id",
                    value: &id,
                    ..IconButton::new("check-circle", "Approve: choose the person to invite")
                })?;
                flex.actions.push(&render(IconButton {
                    id: &reject_id,
                    event: "reject",
                    name: "id",
                    value: &id,
                    ..IconButton::new("x-circle", "Reject request")
                })?);
            }
            flex_rows.push(flex);
        }
        let counts = PageCounts::new(self.requests.page, self.requests.page_size, total as u64);
        let mut pagination = Pagination::new("customer-requests-pagination", counts, &PAGE_SIZES);
        pagination.page_event = "requests_page";
        pagination.filters_event = "requests_filters";
        REGISTRATIONS
            .load(
                db,
                scope,
                &mut self.request_columns,
                rows.iter().map(|row| row.id),
            )
            .await?;
        let mut table = FlexTable::new(
            "customer-requests",
            self.request_columns.flex_columns(),
            flex_rows,
        )
        .pagination(pagination);
        self.request_columns.apply_to(&mut table);
        table.event = "requests_grid";
        table.framed = false;
        table.actions = can_manage;
        table.caption = "Requests for an account";
        if rows.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No requests. When the portal takes them, people ask for an account on its sign-in page.",
            )));
        }
        render(table)
    }

    fn options_form(&self) -> Option<OptionsForm> {
        let draft = self.options.as_ref()?;
        Some(OptionsForm {
            summary: summary(
                "customer-options-errors",
                &draft.errors,
                &[
                    ("registration", "customer-options-registration", fields::REGISTRATION.label),
                    ("site", "customer-options-registration", "Public site"),
                    ("version", "customer-options-registration", "Portal"),
                ],
            ),
            registration: Field::in_form("options", "registration")
                .id("customer-options-registration")
                .kind(InputKind::Switch)
                .label(fields::REGISTRATION.label)
                .value(if draft.registration { "true" } else { "false" })
                .hint("People may ask for an account from the sign-in page. Each request is confirmed by email and waits for your approval."),
        })
    }
    async fn site_facts(
        &self,
        db: &Db,
        scope: &Scope,
        site: Option<&Site>,
        can_manage: bool,
    ) -> Result<Html> {
        let Some(site) = site else {
            return Ok(Html::text(
                "No public site yet. The portal lives on the workspace's public site: set it up under Administration, Public site, before inviting customers.",
            ));
        };
        let origin = {
            let client = db.get().await?;
            self.pages
                .access
                .public_origin(&**client, scope.tenant())
                .await?
        };
        let address = origin.map_or_else(
            || {
                "Turn the public site on and give it a hostname (Administration, Public site) to get a sign-in address."
                    .to_owned()
            },
            |origin| format!("{origin}/portal/sign-in"),
        );
        let mut html = render(Facts {
            id: "customer-site-facts",
            items: vec![
                Fact {
                    title: "Sign-in address",
                    id: "customer-site-sign-in",
                    value: Html::text(&address),
                },
                Fact {
                    title: "Public site",
                    id: "customer-site-enabled-value",
                    value: render(Badge {
                        kind: if site.enabled {
                            BadgeKind::Success
                        } else {
                            BadgeKind::Neutral
                        },
                        dot: true,
                        class: "",
                        body: Html::text(if site.enabled { "On" } else { "Off" }),
                    })?,
                },
                Fact {
                    title: "Account requests",
                    id: "customer-site-registration-value",
                    value: Html::text(if site.registration {
                        "Taken; each waits for approval"
                    } else {
                        "Not taken"
                    }),
                },
            ],
        })?;
        if can_manage {
            html.push(&render(Button {
                id: "customer-options-edit",
                event: "edit_options",
                button_type: "button",
                class: "mt-2",
                body: Html::text("Change"),
                ..Button::default()
            })?);
        }
        Ok(html)
    }
    async fn invite_form(&self, db: &Db, scope: &Scope) -> Result<Option<InviteForm>> {
        let Some(draft) = self.invite.as_ref() else {
            return Ok(None);
        };
        let errors = |key: &str| draft.errors.get(key).cloned().unwrap_or_default();
        // The Person is found by name on the server, so a tenant with any
        // number of people can invite each of them; the records reader
        // applies the actor's own permission to see people.
        let selected = draft.chosen.as_ref().map(|chosen| {
            (
                format!("{}:{}", chosen.reference.kind, chosen.id),
                chosen.pill("customer-invite-person-pill", false),
            )
        });
        let person = render(bilibi_ui::RecordPicker::new(
            "customer-invite-person",
            "invite",
            "person_id",
            fields::PERSON.label,
            &draft.query,
            &self.pages.records.picker_hits(&draft.hits),
            selected
                .as_ref()
                .map(|(value, pill)| (value.as_str(), pill.clone())),
            ("pick_person", "clear_person"),
            errors("person_id")
                .iter()
                .map(|message| bilibi_ui::error_sentence(fields::PERSON.label, message))
                .collect(),
        ))?;
        let affiliation = match draft.person {
            None => None,
            Some(chosen) => Some(self.affiliation_field(db, scope, chosen, draft).await?),
        };
        Ok(Some(InviteForm {
            summary: summary(
                "customer-invite-errors",
                &draft.errors,
                &[
                    ("site", "customer-invite-person-search", "Portal site"),
                    (
                        "person_id",
                        "customer-invite-person-search",
                        fields::PERSON.label,
                    ),
                    (
                        "affiliation_id",
                        "customer-invite-affiliation",
                        fields::AFFILIATION.label,
                    ),
                    ("name", "customer-invite-name", fields::NAME.label),
                    ("email", "customer-invite-email", fields::EMAIL.label),
                ],
            ),
            person,
            affiliation,
            name: approval(
                Field::in_form("invite", "name")
                    .id("customer-invite-name")
                    .label(fields::NAME.label)
                    .required()
                    .attr("maxlength", "255")
                    .value(draft.name.clone())
                    .errors(errors("name")),
                draft,
            ),
            email: approval(
                Field::in_form("invite", "email")
                    .id("customer-invite-email")
                    .label(fields::EMAIL.label)
                    .kind(InputKind::Email)
                    .required()
                    .hint("The invitation goes here, and the customer signs in with it.")
                    .value(draft.email.clone())
                    .errors(errors("email")),
                draft,
            ),
        }))
    }
    async fn affiliation_field(
        &self,
        db: &Db,
        scope: &Scope,
        person: PersonId,
        draft: &InviteDraft,
    ) -> Result<Field> {
        let field = Field::in_form("invite", "affiliation_id")
            .id("customer-invite-affiliation")
            .label(fields::AFFILIATION.label)
            .kind(InputKind::Select)
            .prompt("No company (private customer)")
            .errors(
                draft
                    .errors
                    .get("affiliation_id")
                    .cloned()
                    .unwrap_or_default(),
            );
        let query = bilibi_affiliation::Search {
            person_id: Some(person),
            page_size: 100,
            ..bilibi_affiliation::Search::default()
        };
        let page = match self.pages.affiliations.search(db, scope, &query).await {
            Ok(page) => page,
            Err(Error::Forbidden) => {
                return Ok(field
                    .disabled()
                    .hint("You cannot see this person's companies, so the customer is invited as a private customer."))
            }
            Err(error) => return Err(error),
        };
        let client = db.get().await?;
        let mut options = Vec::with_capacity(page.entries.len());
        for affiliation in page.entries {
            let organisation = affiliation.affiliation.organisation_id.get();
            let company = bilibi_company::identity(&**client, scope, organisation)
                .await?
                .map_or_else(
                    || format!("Company {organisation}"),
                    |identity| identity.display_name,
                );
            options.push(Choice::new(company, affiliation.id.get().to_string()));
        }
        Ok(field
            .options(options)
            .value(draft.affiliation.map(|id| id.get().to_string()).unwrap_or_default())
            .hint("For a business customer, the company it signs in for. Leave empty for a private customer."))
    }

    async fn body(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let can_manage = bilibi_authz::holds(&**db.get().await?, scope, MANAGE).await?;
        let site = self.site(db, scope).await?;
        let invitable = can_manage && site.as_ref().is_some_and(|site| site.enabled);
        // A contact dropped on the page opens the same invitation review as
        // "+ Customer", so the tile accepts one only when the button shows.
        let zone = self
            .pages
            .records
            .drop_target(INVITE_TARGET)
            .filter(|_| invitable)
            .map(|target| target.zone());
        let actions = if invitable {
            render(CreateButton {
                noun: "Customer",
                id: "customer-invite-open",
                event: "show_invite",
                ..CreateButton::default()
            })?
        } else {
            Html::EMPTY
        };
        let table = self.table(db, scope, can_manage).await?;
        let accounts = self.accounts_table(db, scope, can_manage).await?;
        let requests = self.requests_table(db, scope, can_manage).await?;
        let approving = self
            .invite
            .as_ref()
            .is_some_and(|draft| draft.registration.is_some());
        let invite = self.invite_form(db, scope).await?;
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        let reset_dialog = match &self.reset_account {
            Some((_, _, name)) => {
                self.pages
                    .users
                    .two_factor_reset_dialog(
                        scope,
                        name,
                        crate::STAFF_PATH,
                        self.reset_error.as_deref(),
                    )
                    .await?
            }
            None => Html::EMPTY,
        };
        let roles_modal = load_roles_modal(
            &self.pages.access,
            db,
            scope,
            flash,
            &mut self.roles_account,
            can_manage,
        )
        .await?;
        let html = render(View {
            flash,
            actions,
            options_form: self.options_form(),
            site_facts: self
                .site_facts(db, scope, site.as_ref(), can_manage)
                .await?,
            table,
            accounts,
            roles_modal,
            reset_dialog,
            requests,
            invite,
            invite_title: if approving {
                "Approve Request"
            } else {
                "Invite Customer"
            },
            invite_submit: if approving {
                "Approve and invite"
            } else {
                "Send invitation"
            },
            revoke: self.revoke.is_some(),
            revoke_access: self.revoke_access.is_some(),
            reject: self.reject.is_some(),
        })?;
        Ok(match zone {
            Some(zone) => zone.wrap("customer-portal-drop", html),
            None => html,
        }
        .to_string())
    }

    /// One submitted write through its contract. `Ok(Err(fields))` is a
    /// refusal to show on the form; a denial becomes the page's flash.
    async fn submit(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &'static str,
        contract: &'static str,
        input: Value,
    ) -> Result<Option<std::result::Result<(), BTreeMap<String, Vec<String>>>>> {
        let call = Call {
            scope,
            credential,
            service: PAGES,
            event,
            contract,
        };
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(_) => Ok(Some(Ok(()))),
            Err(ContractError::InvalidInput(fields)) => Ok(Some(Err(fields))),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.flash(StatusKind::Error, DENIED);
                Ok(None)
            }
            Err(error) => Err(contract_error(error)),
        }
    }

    /// The "Non-local actions" link's records (`?drop=person:42`), opened as a drop.
    async fn open_dropped(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        match query.get(records::DROP_PARAM) {
            Some(text) => self.receive_drop(db, scope, text).await,
            None => Ok(()),
        }
    }

    /// The people whose name matches `text`, as the invite dialog's picker
    /// offers them: an agent is left out, because it acts through Agent
    /// Access and the contract refuses it as a customer.
    async fn people(&self, db: &mut Db, scope: &Scope, text: &str) -> Result<Vec<records::Hit>> {
        let mut people = Vec::new();
        for hit in self
            .pages
            .records
            .search(db, scope, &[PERSON_KIND], text)
            .await?
        {
            let Some(id) = hit.id.parse().ok().and_then(|id| PersonId::new(id).ok()) else {
                continue;
            };
            match self.pages.persons.read(db, scope, id).await {
                Ok(person) if person.kind == bilibi_person::PersonKind::Human => people.push(hit),
                Ok(_) | Err(Error::NotFound | Error::Forbidden) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(people)
    }

    /// The Person `id` chosen in `draft`: its own name and address fill the
    /// form and its company starts unchosen. The choice is checked again by
    /// the contract when it is sent.
    async fn choose_person(
        &self,
        db: &mut Db,
        scope: &Scope,
        mut draft: InviteDraft,
        kind: &str,
        id: &str,
    ) -> Result<InviteDraft> {
        let person = id
            .parse::<i64>()
            .ok()
            .and_then(|id| PersonId::new(id).ok())
            .ok_or(Error::Invalid)?;
        let found = self.pages.persons.read(db, scope, person).await?;
        draft.chosen = self
            .pages
            .records
            .resolve(db, scope, &[bilibi_records::Reference::new(kind, id)])
            .await?
            .into_iter()
            .next();
        draft.person = Some(person);
        draft.affiliation = None;
        if draft.registration.is_none() {
            draft.name = found.name;
            draft.email = found.email.unwrap_or_default();
        }
        draft.hits.clear();
        draft.errors.clear();
        Ok(draft)
    }

    /// Opens the invitation review on a dropped contact. The package is a
    /// request only: `Records::receive` re-reads it under this person's scope,
    /// and the review commits `core.portal.invitation.create`, which
    /// decides again.
    async fn receive_drop(&mut self, db: &mut Db, scope: &Scope, text: &str) -> Result<()> {
        if !self.can_manage(db, scope).await? {
            self.flash(StatusKind::Error, DENIED);
            return Ok(());
        }
        if !self.site(db, scope).await?.is_some_and(|site| site.enabled) {
            self.flash(
                StatusKind::Error,
                "The portal is off. Turn it on before inviting customers.",
            );
            return Ok(());
        }
        if self
            .invite
            .as_ref()
            .is_some_and(|draft| draft.registration.is_some())
        {
            self.flash(
                StatusKind::Error,
                "Finish or cancel the request you are approving first.",
            );
            return Ok(());
        }
        match self
            .pages
            .records
            .receive(db, scope, INVITE_TARGET, text)
            .await?
        {
            Ok(dropped) => {
                // The target takes one record, so there is exactly one.
                let person = &dropped[0];
                let draft = self.invite.take().unwrap_or_default();
                self.invite = Some(
                    self.choose_person(db, scope, draft, &person.reference.kind, &person.id)
                        .await?,
                );
            }
            Err(refusal) => self.flash(StatusKind::Error, refusal.message()),
        }
        Ok(())
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "request_reset_two_factor" => {
                let id = params::positive_id(get("id")).ok_or(Error::Invalid)?;
                let tenant = self
                    .linked_recovery
                    .filter(|(_, linked)| *linked == id)
                    .map(|(tenant, _)| tenant)
                    .unwrap_or_else(|| scope.tenant());
                let client = db.get().await?;
                if bilibi_user::customer_reset_requests(&**client, scope, tenant, &[id])
                    .await?
                    .contains_key(&id)
                {
                    let account =
                        bilibi_user::recovery_customer_account(&**client, scope, tenant, id)
                            .await?
                            .ok_or(Error::NotFound)?;
                    self.reset_account = Some((tenant, id, account.name));
                    self.reset_error = None;
                } else {
                    self.flash(StatusKind::Error, "This account cannot be reset by you.");
                }
            }
            "cancel_reset_two_factor" => {
                self.reset_account = None;
                self.reset_error = None;
            }
            "reset_two_factor" => {
                let Some((tenant, id, name)) = self.reset_account.clone() else {
                    return Ok(());
                };
                let Some(proof) = get("proof")
                    .map(str::trim)
                    .filter(|proof| !proof.is_empty())
                else {
                    self.reset_error =
                        Some("Enter the current code from your authenticator app.".into());
                    return Ok(());
                };
                let presented = scope.clone().presenting_step_up(proof);
                let call = Call {
                    scope: &presented,
                    credential,
                    service: PAGES,
                    event: "reset_two_factor",
                    contract: bilibi_user::RESET_TWO_FACTOR_OPERATION,
                };
                match self
                    .pages
                    .contracts
                    .submit(db, &call, json!({"tenant_id":tenant,"user_id": id}))
                    .await
                {
                    Ok(_) => {
                        self.reset_account = None;
                        self.reset_error = None;
                        self.flash(StatusKind::Success, format!("{name}'s 2FA was reset."));
                    }
                    Err(ContractError::Backend(Error::StepUpRequired { reason, .. }))
                        if reason != "not_enrolled" =>
                    {
                        self.reset_error = Some(if reason == "locked" {
                            "Too many wrong codes. Wait a while, then try again with a fresh code."
                        } else {
                            "Enter a fresh code from your authenticator app."
                        }.into());
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.reset_account = None;
                        self.flash(StatusKind::Error, "This account cannot be reset by you.");
                    }
                    Err(error) => return Err(contract_error(error)),
                }
            }
            "clear-flash" => self.flash = None,
            "page" => self.list.put_page(get("page")),
            "accounts_page" => self.accounts.put_page(get("page")),
            "requests_page" => self.requests.put_page(get("page")),
            "requests_filters" => {
                let posted = params::form_values_checked(
                    value,
                    bilibi_ui::list_state::FILTERS_FORM,
                    params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                self.requests.apply_filters(&posted);
            }
            "accounts_filters" => {
                let posted = params::form_values_checked(
                    value,
                    bilibi_ui::list_state::FILTERS_FORM,
                    params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                self.accounts.apply_filters(&posted);
            }
            "filters" => {
                let posted = params::form_values_checked(
                    value,
                    bilibi_ui::list_state::FILTERS_FORM,
                    params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                self.list.apply_filters(&posted);
            }
            "grid" | "accounts_grid" | "requests_grid" => {
                let params: HashMap<String, String> = value
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(key, value)| match value {
                        Value::String(text) => Some((key.clone(), text.clone())),
                        Value::Number(number) => Some((key.clone(), number.to_string())),
                        _ => None,
                    })
                    .collect();
                let columns = match get("type") {
                    Some("accounts_grid") => &mut self.account_columns,
                    Some("requests_grid") => &mut self.request_columns,
                    _ => &mut self.columns,
                };
                columns.handle(&params);
            }
            "edit_options" => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, DENIED);
                    return Ok(());
                }
                let site = self.site(db, scope).await?;
                self.options = Some(OptionsDraft {
                    registration: site.as_ref().is_some_and(|site| site.registration),
                    version: site.map(|site| site.version),
                    errors: BTreeMap::new(),
                });
            }
            "cancel_options" => self.options = None,
            // The form keeps what was chosen until it is saved.
            "refresh_options" => {
                let posted = params::form_values_checked(value, "options", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if let Some(draft) = self.options.as_mut() {
                    draft.registration = posted.get("registration").is_some_and(|v| v == "true");
                }
            }
            "save_options" => {
                let posted = params::form_values_checked(value, "options", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let version = self.options.as_ref().and_then(|draft| draft.version);
                let mut draft = OptionsDraft {
                    registration: posted.get("registration").is_some_and(|v| v == "true"),
                    version,
                    errors: BTreeMap::new(),
                };
                let mut input = json!({"registration": draft.registration});
                if let Some(version) = version {
                    input["version"] = json!(version);
                }
                match self
                    .submit(db, scope, credential, "save_options", OPTIONS_SET, input)
                    .await?
                {
                    Some(Ok(())) => {
                        self.options = None;
                        self.flash(StatusKind::Success, "Portal saved.");
                    }
                    Some(Err(errors)) => {
                        draft.errors = errors;
                        self.options = Some(draft);
                    }
                    None => {}
                }
            }
            "show_invite" => {
                if self.can_manage(db, scope).await? {
                    self.invite = Some(InviteDraft::default());
                } else {
                    self.flash(StatusKind::Error, DENIED);
                }
            }
            "cancel_invite" => self.invite = None,
            action @ ("refresh_invite" | "invite") => {
                let Some(mut draft) = self.invite.clone() else {
                    return Ok(());
                };
                let posted = params::form_values_checked(value, "invite", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                // An approval keeps the request's own name and confirmed
                // address; its fields are shown, not posted.
                if draft.registration.is_none() {
                    draft.name = posted.get("name").cloned().unwrap_or_default();
                    draft.email = posted.get("email").cloned().unwrap_or_default();
                }
                if draft.person.is_some() {
                    draft.affiliation = optional_id(posted.get("affiliation_id"), |id| {
                        AffiliationId::new(id).ok()
                    })?;
                } else {
                    let query = posted.get("person_id_search").cloned().unwrap_or_default();
                    if query != draft.query {
                        draft.hits = self.people(db, scope, &query).await?;
                        draft.query = query;
                    }
                }
                draft.errors.clear();
                if action == "refresh_invite" {
                    self.invite = Some(draft);
                    return Ok(());
                }
                let Some(person) = draft.person else {
                    draft
                        .errors
                        .insert("person_id".into(), vec!["can't be blank".into()]);
                    self.invite = Some(draft);
                    return Ok(());
                };
                let (mut input, contract) = match draft.registration {
                    Some(id) => (json!({"id": id, "person_id": person.get()}), APPROVE),
                    None => (
                        json!({"person_id": person.get(), "name": draft.name, "email": draft.email}),
                        INVITE,
                    ),
                };
                if let Some(affiliation) = draft.affiliation {
                    input["affiliation_id"] = json!(affiliation.get());
                }
                match self
                    .submit(db, scope, credential, "invite", contract, input)
                    .await?
                {
                    Some(Ok(())) => {
                        self.invite = None;
                        self.flash(
                            StatusKind::Success,
                            if draft.registration.is_some() {
                                format!(
                                    "Request approved. Invitation sent to {}.",
                                    draft.email.trim()
                                )
                            } else {
                                format!("Invitation sent to {}.", draft.email.trim())
                            },
                        );
                    }
                    Some(Err(errors)) => {
                        draft.errors = errors;
                        self.invite = Some(draft);
                    }
                    None => {}
                }
            }
            // A Person chosen from the picker's hits: its own name and
            // address fill the form and its company starts unchosen. The
            // choice is checked again by the contract when it is sent.
            "pick_person" => {
                let Some(draft) = self.invite.clone() else {
                    return Ok(());
                };
                let (kind, id) = get("record")
                    .and_then(|record| record.split_once(':'))
                    .filter(|(kind, _)| *kind == PERSON_KIND)
                    .ok_or(Error::Invalid)?;
                self.invite = Some(self.choose_person(db, scope, draft, kind, id).await?);
            }
            // A contact dropped on the page (or carried here by "Non-local actions"):
            // the invitation review opens on that Person, as if "+ Customer"
            // had been pressed and the Person picked.
            records::DROP_EVENT => {
                let text = get("records").ok_or(Error::Invalid)?;
                self.receive_drop(db, scope, text).await?;
            }
            "clear_person" => {
                if let Some(draft) = self.invite.as_mut() {
                    draft.person = None;
                    draft.chosen = None;
                    draft.affiliation = None;
                    draft.query.clear();
                    draft.hits.clear();
                    // Changing the person drops its refusal, and its
                    // company's, until the next save.
                    draft.errors.remove("person_id");
                    draft.errors.remove("affiliation_id");
                }
            }
            "revoke" => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, DENIED);
                    return Ok(());
                }
                self.revoke = Some(params::positive_id(get("id")).ok_or(Error::Invalid)?);
            }
            "cancel_revoke" => self.revoke = None,
            "confirm_revoke" => {
                let Some(id) = self.revoke.take() else {
                    return Ok(());
                };
                match self
                    .submit(db, scope, credential, "confirm_revoke", REVOKE, json!({"id": id}))
                    .await
                {
                    Ok(Some(Ok(()))) => self.flash(StatusKind::Success, "Invitation revoked."),
                    Ok(Some(Err(_))) | Err(Error::NotFound) => self.flash(
                        StatusKind::Error,
                        "The invitation was not revoked. It may have been accepted or revoked already.",
                    ),
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            }
            // A new link to the invitation's person and address, through
            // the same contract as a new invitation, which replaces the old.
            "resend" => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, DENIED);
                    return Ok(());
                }
                let id = params::positive_id(get("id")).ok_or(Error::Invalid)?;
                let invitation = {
                    let client = db.get().await?;
                    self.pages.access.invitation(&**client, scope, id).await?
                };
                let mut input = json!({"person_id": invitation.person.get(), "name": invitation.name, "email": invitation.email});
                if let Some(affiliation) = invitation.affiliation {
                    input["affiliation_id"] = json!(affiliation.get());
                }
                match self
                    .submit(db, scope, credential, "resend", INVITE, input)
                    .await?
                {
                    Some(Ok(())) => self.flash(
                        StatusKind::Success,
                        format!("A new invitation link was sent to {}.", invitation.email),
                    ),
                    Some(Err(errors)) => self.flash(
                        StatusKind::Error,
                        format!(
                            "The invitation was not sent: {}",
                            errors
                                .into_values()
                                .flatten()
                                .collect::<Vec<_>>()
                                .join("; ")
                        ),
                    ),
                    None => {}
                }
            }
            // Approving opens the invite dialog for the request: staff choose
            // the Person (matching or creating it first) and its company.
            "approve" => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, DENIED);
                    return Ok(());
                }
                let id = params::positive_id(get("id")).ok_or(Error::Invalid)?;
                let registration = {
                    let client = db.get().await?;
                    self.pages.access.registration(&**client, scope, id).await?
                };
                let hits = self.people(db, scope, &registration.name).await?;
                self.invite = Some(InviteDraft {
                    registration: Some(id),
                    query: registration.name.clone(),
                    name: registration.name,
                    email: registration.email,
                    hits,
                    ..InviteDraft::default()
                });
            }
            "reject" => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, DENIED);
                    return Ok(());
                }
                self.reject = Some(params::positive_id(get("id")).ok_or(Error::Invalid)?);
            }
            "cancel_reject" => self.reject = None,
            "confirm_reject" => {
                let Some(id) = self.reject.take() else {
                    return Ok(());
                };
                match self
                    .submit(
                        db,
                        scope,
                        credential,
                        "confirm_reject",
                        REJECT,
                        json!({"id": id}),
                    )
                    .await
                {
                    Ok(Some(Ok(()))) => self.flash(StatusKind::Success, "Request rejected."),
                    Ok(Some(Err(_))) | Err(Error::NotFound) => self.flash(
                        StatusKind::Error,
                        "The request was not rejected. It may have been decided already.",
                    ),
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            }
            "revoke_access" => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, DENIED);
                    return Ok(());
                }
                self.revoke_access = Some(params::positive_id(get("id")).ok_or(Error::Invalid)?);
            }
            "cancel_revoke_access" => self.revoke_access = None,
            action @ ("confirm_revoke_access" | "restore_access") => {
                let (id, event, contract, done) = if action == "restore_access" {
                    (
                        params::positive_id(get("id")).ok_or(Error::Invalid)?,
                        "restore_access",
                        ACCOUNT_RESTORE,
                        "Portal access restored. The customer can sign in again.",
                    )
                } else {
                    let Some(id) = self.revoke_access.take() else {
                        return Ok(());
                    };
                    (
                        id,
                        "confirm_revoke_access",
                        ACCOUNT_REVOKE,
                        "Portal access revoked. The customer was signed out.",
                    )
                };
                match self
                    .submit(db, scope, credential, event, contract, json!({"id": id}))
                    .await
                {
                    Ok(Some(Ok(()))) => self.flash(StatusKind::Success, done),
                    Ok(Some(Err(_))) | Err(Error::NotFound) => self.flash(
                        StatusKind::Error,
                        "Nothing changed. The account may have changed already; reload to see it.",
                    ),
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            }
            "open_roles" => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, DENIED);
                    return Ok(());
                }
                self.roles_account = Some(params::positive_id(get("id")).ok_or(Error::Invalid)?);
            }
            "close_roles" => self.roles_account = None,
            action @ ("grant_portal_role" | "revoke_portal_role") => {
                let Some(id) = self.roles_account else {
                    return Ok(());
                };
                let role = get("role").unwrap_or("").trim().to_owned();
                if role.is_empty() {
                    return Err(Error::Invalid);
                }
                let (event, contract, done) = role_event_spec(action, &role);
                match self.submit(db, scope, credential, event, contract, json!({"id": id, "role": role})).await {
                    Ok(Some(Ok(()))) => self.flash(StatusKind::Success, done),
                    Ok(Some(Err(_))) | Err(Error::NotFound) => self.flash(StatusKind::Error, "Nothing changed. The account or role may have changed already; reload to see it."),
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}

impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "portal").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "portal").then_some("Customer portal")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if request.operation != "portal" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut page = PortalPage::new(self, request.query)?;
            page.open_dropped(request.db, scope, request.query).await?;
            let html = page.body(request.db, scope).await?;
            Ok(PageBody {
                html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation == "person_portal_access" {
                request.scope.ok_or(Error::Unauthorized)?;
                let state: Box<dyn LiveState<Scope, Error>> = Box::new(
                    crate::panel::PersonPortalAccess::new(self.clone(), &request)?,
                );
                return Ok(Some(state));
            }
            if request.operation != "portal" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut page = PortalPage::new(self, request.query)?;
            page.open_dropped(request.db, scope, request.query).await?;
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(page);
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for PortalPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut notice = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.list =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.accounts = ListState::parse(values, ACCOUNTS_SPEC.clone())
                        .map_err(|_| Error::Internal)?;
                    self.requests = ListState::parse(values, REQUESTS_SPEC.clone())
                        .map_err(|_| Error::Internal)?;
                    self.linked_recovery = values
                        .get("recoveryTenant")
                        .and_then(|tenant| params::positive_id(Some(tenant)))
                        .zip(
                            values
                                .get("recoveryAccount")
                                .and_then(|user| params::positive_id(Some(user))),
                        );
                }
                LiveInput::Event(value) => {
                    // The reply's notice is what this event said: the host
                    // records a refusal from it.
                    let shown = self.flash.take();
                    let done = self
                        .event(request.db, request.scope, request.credential, value)
                        .await;
                    notice = self.flash.clone();
                    if value["type"] != "clear-flash" {
                        self.flash = notice.clone().or(shown);
                    }
                    done?;
                }
            }
            let html = self.body(request.db, request.scope).await?;
            let mut query = self.list.to_params();
            query.extend(self.accounts.to_params());
            query.extend(self.requests.to_params());
            if let Some((tenant, user)) = self.linked_recovery {
                query.insert("recoveryTenant".into(), tenant.to_string());
                query.insert("recoveryAccount".into(), user.to_string());
            }
            Ok(LiveBody {
                html,
                query,
                notice,
                ..LiveBody::default()
            })
        })
    }
}
