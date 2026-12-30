//! `/tenancy/tenants/{id}` (`core/tenant.setup-pages`, operation `tenant`):
//! the platform operator runs another tenant's setup from the operator's own
//! workspace, without a membership there and without switching (ADR 36).
//!
//! Every read and write here goes through a tenant-setup scope that Tenancy
//! seals for this request (`Authentication::for_tenant_setup`): the operator is
//! the actor, Authz admits only the tenant's setup capabilities, the one platform
//! capability `admin.tenancy.tenant.setup.manage` opens the page and every
//! write, and every write lands in the tenant's audit trail attributed to the
//! operator. The sections call
//! the same owners as the tenant's own pages: Core User's members and
//! invitations, Authz's roles, Core Company's own fields and the tenant
//! settings contracts. Business records are not shown and stay refused.
use crate::{web::MoveDraft, GET, SETUP_PAGES};
use bilibi_grid::KeptColumns;

mod lifecycle;
mod sections;
mod writes;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{Authentication, Authorization, Move, Scope, TenantStatus};
use bilibi_ui::page::{
    LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
    PageFuture, PageRequest,
};
use bilibi_ui::{
    params, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, Choice,
    ColumnType, ColumnsOutcome, CommitStates, CommitStatus, ConfirmDialog, CreateButton,
    EmptyState, Field, FlashGroup, FlashMap, FlexRow, FlexTable, Form, Header, Html, IconButton,
    InlineEdit, InlineField, InputKind, ListColumns, ListSpec, ListState, LivePanelStack, Modal,
    MultiSelect, PageCounts, PageVariant, Pagination, Restricted, SectionHeading, StatusKind,
    TableEmpty, NO_FLASH,
};
use bilibi_user::Membership;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "core/tenant",
    static ACCOUNTS = bilibi_table_columns::TableColumns::new("users")
        .exclude(&[
            ("person_id", "The tenant's own business data, which setup does not show"),
            ("affiliation_id", "The tenant's own business data, which setup does not show"),
            ("organisation_id", "The tenant's own business data, which setup does not show"),
            ("last_desk_id", "The tenant's own business data, which setup does not show"),
        ]);
    static ROLE_ROWS = bilibi_table_columns::TableColumns::new("roles")
        .exclude(&[("company_id", "The tenant's own business data, which setup does not show")]);
    static COMPANY_ROWS = bilibi_table_columns::TableColumns::new("companies")
        .exclude(&[
            ("revenue", "The tenant's own business data, which setup does not show"),
            ("email", "The tenant's own business data, which setup does not show"),
            ("phone", "The tenant's own business data, which setup does not show"),
            ("website", "The tenant's own business data, which setup does not show"),
            ("jurisdiction", "The tenant's own business data, which setup does not show"),
            ("legal_entity_type_id", "The tenant's own business data, which setup does not show"),
            ("parent_id", "The tenant's own business data, which setup does not show"),
        ]);
}

/// The line under the title, shared with `Page::description` for page search.
pub(crate) const DESCRIPTION: &str =
    "You can set up this tenant here, but not open business records in it.";
const MEMBERS_DENIED: &str = "change this tenant's members";
const COMPANIES_DENIED: &str = "change this tenant's companies";
const SETTINGS_DENIED: &str = "change this tenant's settings";
/// The role the first-owner bootstrap gives a customer tenant's owner.
const OWNER_ROLE: &str = "tenant_owner";
const PAGE_SIZE: u64 = 25;
/// The address parameter that says the Invite dialog is open (`1`, or `owner`
/// for Invite owner), so a remount draws it again.
const INVITE: &str = "invite";
const PAGE_SIZES: &[u64] = &[25];
/// Contracts this page calls (declared in `PAGE_WRITES`).
const SETTING_SET: &str = "base.settings_editor.tenant.set";
const SETTING_RESTORE: &str = "base.settings_editor.tenant.restore";
const SETTINGS_LIST: &str = "base.settings_editor.tenant.list";
const INVITATION_CREATE: &str = "core.user.invitation.create";
const INVITATION_REVOKE: &str = "core.user.invitation.revoke";
const INVITATION_RESEND: &str = "core.user.invitation.resend";
const COMPANY_UPDATE: &str = "core.company.update";
const COMPANY_LIST: &str = "core.company.list";

fn spec(prefix: &str) -> Arc<ListSpec> {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: PAGE_SIZE,
        param_prefix: prefix.into(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("tenant setup list spec")
}
static MEMBERS: LazyLock<Arc<ListSpec>> = LazyLock::new(|| spec("members_"));
static COMPANIES: LazyLock<Arc<ListSpec>> = LazyLock::new(|| spec("companies_"));

/// The company fields the operator edits in place: the company record's own
/// identity and registration facts, never its business records.
const COMPANY_FIELDS: [(&str, &str); 4] = [
    ("name", "Name"),
    ("legal_name", "Legal name"),
    ("registration_number", "Registration number"),
    ("tax_id", "Tax ID"),
];

/// The page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: Arc<bilibi_grid::PageViews>,
    pub contracts: Arc<PageContracts>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub mailer: Arc<bilibi_mail::Mailer>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub authentication: Arc<Authentication>,
    pub authorization: Arc<Authorization>,
    pub users: Arc<bilibi_user::UserService>,
    pub grants: Arc<bilibi_authz::grants::Grants>,
}

fn render(fragment: impl askama::Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

/// The Invite dialog while it is open.
#[derive(Default)]
struct InviteDraft {
    /// Opened as Invite owner (the Tenant Owner role chosen).
    owner: bool,
    name: String,
    email: String,
    roles: Vec<i64>,
    errors: HashMap<String, Vec<String>>,
    error: String,
}

/// An invitation whose revocation waits for confirmation.
struct Revoking {
    invitation: i64,
    name: String,
}

/// An invitation whose email waits to be sent again.
struct Resending {
    invitation: i64,
    name: String,
    email: String,
}

struct SetupPage {
    pages: Pages,
    tenant: i64,
    members: ListState,
    companies: ListState,
    member_columns: KeptColumns,
    owner_columns: KeptColumns,
    role_columns: KeptColumns,
    company_columns: KeptColumns,
    inviting: Option<InviteDraft>,
    revoking: Option<Revoking>,
    resending: Option<Resending>,
    moving: Option<MoveDraft>,
    statuses: CommitStates,
    flash: Option<(StatusKind, String)>,
}

fn column(key: &str, label: &str) -> BuiltinColumn {
    BuiltinColumn::new(key, label)
}

impl SetupPage {
    fn new(pages: &Pages, tenant: i64, query: &HashMap<String, String>) -> Result<Self> {
        let mount = |id: &str, columns: Vec<BuiltinColumn>| {
            // columns: ACCOUNTS, ROLE_ROWS, COMPANY_ROWS
            let columns = ListColumns::mount(id, columns).map_err(|_| Error::Internal)?;
            Ok::<_, Error>(KeptColumns::later(
                pages.views.clone(),
                &format!("core-{id}"),
                columns,
                &HashMap::new(),
            ))
        };
        let mut company_columns = vec![column("code", "Code")];
        company_columns.extend(COMPANY_FIELDS.iter().map(|(key, label)| column(key, label)));
        company_columns.push(column("status", "Status"));
        Ok(Self {
            pages: pages.clone(),
            tenant,
            members: ListState::parse(query, MEMBERS.clone()).map_err(|_| Error::Internal)?,
            companies: ListState::parse(query, COMPANIES.clone()).map_err(|_| Error::Internal)?,
            owner_columns: mount(
                "tenant-setup-owner",
                vec![
                    column("name", "Name"),
                    column("email", "Email"),
                    column("status", "Status"),
                ],
            )?,
            member_columns: mount(
                "tenant-setup-members",
                vec![
                    column("name", "Name"),
                    column("email", "Email"),
                    column("status", "Status"),
                    column("roles", "Roles"),
                ],
            )?,
            role_columns: mount("tenant-setup-roles", {
                let mut capabilities = column("capabilities", "Permissions").right();
                capabilities.kind = ColumnType::Integer;
                let mut holders = column("holders", "Members").right();
                holders.kind = ColumnType::Integer;
                vec![column("name", "Name"), capabilities, holders]
            })?,
            company_columns: mount("tenant-setup-companies", company_columns)?,
            inviting: None,
            revoking: None,
            resending: None,
            moving: None,
            statuses: CommitStates::default(),
            flash: None,
        })
    }

    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }

    /// Whether the operator holds `key` in the operator tenant, decided and
    /// logged by the bound authorizer.
    async fn may(&self, db: &Db, scope: &Scope, key: &str) -> Result<bool> {
        match self
            .pages
            .authorization
            .authorize_operator(&**db.get().await?, scope, key)
            .await
        {
            Ok(_) => Ok(true),
            Err(Error::Forbidden) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The tenant-setup scope, sealed on this request’s connection.
    async fn setup(&self, db: &Db, scope: &Scope) -> Result<Scope> {
        let client = db.get().await?;
        self.pages
            .authentication
            .for_tenant_setup(&**client, scope, self.tenant)
            .await
    }

    /// The roles the operator may give an invitee: Core User's rule, which
    /// offers a setup scope every staff role.
    async fn staff_roles(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        setup: &Scope,
    ) -> Result<Vec<bilibi_authz::roles::RoleSummary>> {
        self.pages.users.grantable_roles(client, setup).await
    }

    /// The tenant's roles, all of them (setup is tenant-wide).
    async fn roles(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        setup: &Scope,
        search: &str,
    ) -> Result<Vec<bilibi_authz::roles::RoleSummary>> {
        let companies = self.pages.grants.visible_companies(client, setup).await?;
        Ok(bilibi_authz::roles::list(
            client,
            setup,
            &companies,
            &bilibi_authz::roles::Query {
                search: search.into(),
                sort: bilibi_authz::roles::Sort::Name,
                descending: false,
                page: 1,
                page_size: bilibi_authz::roles::MAX_PAGE_SIZE,
            },
        )
        .await?
        .entries)
    }

    async fn members(
        &self,
        db: &Db,
        setup: &Scope,
        role_ids: Vec<i64>,
        page: u64,
    ) -> Result<bilibi_user::Page> {
        let client = db.get().await?;
        let companies = self
            .pages
            .grants
            .visible_companies(&**client, setup)
            .await?;
        bilibi_user::list_users(
            &**client,
            setup,
            &companies,
            &bilibi_user::Options {
                search: None,
                role_ids,
                membership: None,
                reset_requested: false,
                sort: bilibi_user::Sort::Name,
                descending: false,
                page,
                page_size: PAGE_SIZE,
            },
        )
        .await
    }

    fn header(&self, title: &str, subtitle: &str) -> Result<Html> {
        render(Header {
            title: Html::text(title),
            subtitle,
            actions: render(BackLink {
                href: "/tenancy/tenants",
                id: "tenant-setup-back",
                title: "Back to tenants",
                ..BackLink::default()
            })?,
            ..Header::default()
        })
    }

    fn flash_html(&self) -> Result<Html> {
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        render(FlashGroup {
            id: "tenant-setup-flash",
            flash,
        })
    }

    /// The page when the tenant cannot be set up from here (the operator's
    /// own tenant, or a suspended one): why, and where to go instead.
    async fn closed(
        &self,
        db: &mut Db,
        scope: &Scope,
        title: &str,
        reason: &str,
    ) -> Result<(String, String)> {
        let tenant = self.tenant_record(db, scope).await?;
        let name = tenant["name"].as_str().unwrap_or("Tenant").to_owned();
        let mut body = self.flash_html()?;
        let mut page = self.header(&name, "")?;
        page.push(&render(
            EmptyState::missing(title, reason).id("tenant-setup-closed"),
        )?);
        if tenant["status"].as_str() == Some("suspended") {
            page.push(&self.lifecycle(db, scope, Move::Reactivate, &tenant).await?);
        }
        if let Some(draft) = &self.moving {
            page.push(&draft.render()?);
        }
        body.push(&render(bilibi_ui::Page {
            id: "tenant-setup",
            variant: PageVariant::Detail,
            body: page,
            ..bilibi_ui::Page::default()
        })?);
        Ok((body.to_string(), name))
    }

    /// The whole page and the tenant's name for the document title.
    async fn body(&mut self, db: &mut Db, scope: &Scope) -> Result<(String, String)> {
        self.owner_columns.ready(db, scope).await?;
        self.member_columns.ready(db, scope).await?;
        self.role_columns.ready(db, scope).await?;
        self.company_columns.ready(db, scope).await?;
        let setup = match self.setup(db, scope).await {
            Ok(setup) => setup,
            Err(Error::Invalid) => {
                return self
                    .closed(
                        db,
                        scope,
                        "This is your own tenant.",
                        "Set it up from its own Users, Roles, Companies and Settings pages.",
                    )
                    .await
            }
            Err(Error::Refused(_)) => {
                return self
                    .closed(
                        db,
                        scope,
                        "This tenant is suspended.",
                        "Reactivate this tenant before changing its settings.",
                    )
                    .await
            }
            Err(error) => return Err(error),
        };
        let mut page = self.header(&setup.tenant_name, DESCRIPTION)?;
        let can_switch = self
            .pages
            .users
            .tenant_choices(&**db.get().await?, scope)
            .await?
            .iter()
            .any(|choice| choice.id == setup.tenant());
        let sections = [
            self.owner_section(db, &setup).await?,
            self.members_section(db, &setup).await?,
            self.roles_section(db, scope, &setup, can_switch).await?,
            self.companies_section(db, scope, &setup, can_switch)
                .await?,
            self.settings_section(db, &setup).await?,
        ];
        page.push(&render(LivePanelStack {
            parts: &sections,
            panel_ids: &[],
        })?);
        page.push(
            &self
                .lifecycle(db, scope, Move::Suspend, &Value::Null)
                .await?,
        );
        if let Some(draft) = &self.moving {
            page.push(&draft.render()?);
        }
        page.push(&self.invite_dialog(db, &setup).await?);
        page.push(&self.revoke_dialog()?);
        page.push(&self.resend_dialog()?);
        let mut body = self.flash_html()?;
        body.push(&render(bilibi_ui::Page {
            id: "tenant-setup",
            variant: PageVariant::Detail,
            body: page,
            ..bilibi_ui::Page::default()
        })?);
        Ok((body.to_string(), setup.tenant_name.clone()))
    }

    /// One live event.
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let event = get("type").ok_or(Error::Invalid)?;
        match event {
            "clear-flash" => self.flash = None,
            "owner_grid" | "members_grid" | "roles_grid" | "companies_grid" => {
                let posted = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let columns = match event {
                    "owner_grid" => &mut self.owner_columns,
                    "members_grid" => &mut self.member_columns,
                    "roles_grid" => &mut self.role_columns,
                    _ => &mut self.company_columns,
                };
                // None of these tables sorts: they read in name order.
                if let ColumnsOutcome::Sort(_) = columns.handle(db, scope, &posted).await {
                    return Err(Error::Invalid);
                }
            }
            "members_page" => self.members.put_page(get("page")),
            "companies_page" => self.companies.put_page(get("page")),
            "show_invite" => {
                if !self.may(db, scope, bilibi_tenancy::SETUP).await? {
                    self.flash(
                        StatusKind::Error,
                        bilibi_ui::forbidden_server_owner(MEMBERS_DENIED),
                    );
                    return Ok(());
                }
                self.open_invite(db, scope, get("role") == Some(OWNER_ROLE))
                    .await?;
            }
            "cancel_invite" => self.inviting = None,
            "invite" => self.invite(db, scope, credential, value).await?,
            "request_revoke" => {
                let invitation = params::positive_id(get("id")).ok_or(Error::Invalid)?;
                if !self.may(db, scope, bilibi_tenancy::SETUP).await? {
                    self.flash(
                        StatusKind::Error,
                        bilibi_ui::forbidden_server_owner(MEMBERS_DENIED),
                    );
                    return Ok(());
                }
                // The name comes from the tenant's own list, never the event.
                let setup = self.setup(db, scope).await?;
                let page = self
                    .members(db, &setup, Vec::new(), self.members.page)
                    .await?;
                match page
                    .entries
                    .into_iter()
                    .find(|entry| entry.invitation == Some(invitation))
                {
                    Some(entry) => {
                        self.revoking = Some(Revoking {
                            invitation,
                            name: entry.name,
                        })
                    }
                    None => self.flash(StatusKind::Error, "That invitation is no longer open."),
                }
            }
            "cancel_revoke" => self.revoking = None,
            "request_resend" => {
                let invitation = params::positive_id(get("id")).ok_or(Error::Invalid)?;
                if !self.may(db, scope, bilibi_tenancy::SETUP).await? {
                    self.flash(
                        StatusKind::Error,
                        bilibi_ui::forbidden_server_owner(MEMBERS_DENIED),
                    );
                    return Ok(());
                }
                // The name and address come from the tenant's own list.
                let setup = self.setup(db, scope).await?;
                let page = self
                    .members(db, &setup, Vec::new(), self.members.page)
                    .await?;
                match page
                    .entries
                    .into_iter()
                    .find(|entry| entry.invitation == Some(invitation))
                {
                    Some(entry) => {
                        self.resending = Some(Resending {
                            invitation,
                            name: entry.name,
                            email: entry.email,
                        })
                    }
                    None => self.flash(StatusKind::Error, "That invitation is no longer open."),
                }
            }
            "cancel_resend" => self.resending = None,
            "confirm_resend" => {
                let Some(resending) = self.resending.take() else {
                    return Ok(());
                };
                let setup = self.setup(db, scope).await?;
                let call = Call {
                    scope: &setup,
                    credential,
                    service: SETUP_PAGES,
                    event: "confirm_resend",
                    contract: INVITATION_RESEND,
                };
                match self
                    .pages
                    .contracts
                    .submit(db, &call, json!({"invitation_id":resending.invitation}))
                    .await
                {
                    Ok(_) => self.flash(
                        StatusKind::Success,
                        format!(
                            "A new invitation link was made for {}. The Members list shows when its email is sent.",
                            resending.email
                        ),
                    ),
                    Err(
                        ContractError::NotFound
                        | ContractError::InvalidInput(_)
                        | ContractError::Backend(Error::NotFound),
                    ) => self.flash(StatusKind::Error, "That invitation is no longer open."),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash(StatusKind::Error, bilibi_ui::forbidden_server_owner(MEMBERS_DENIED))
                    }
                    Err(ContractError::Backend(Error::Refused(reason))) => {
                        self.flash(StatusKind::Error, reason)
                    }
                    Err(ContractError::Backend(
                        error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                    )) => return Err(error),
                    Err(_) => self.flash(
                        StatusKind::Error,
                        "The invitation was not sent again. Try again.",
                    ),
                }
            }
            "confirm_revoke" => {
                let Some(revoking) = self.revoking.take() else {
                    return Ok(());
                };
                let setup = self.setup(db, scope).await?;
                let call = Call {
                    scope: &setup,
                    credential,
                    service: SETUP_PAGES,
                    event: "confirm_revoke",
                    contract: INVITATION_REVOKE,
                };
                match self
                    .pages
                    .contracts
                    .submit(db, &call, json!({"invitation_id":revoking.invitation}))
                    .await
                {
                    Ok(_) => self.flash(
                        StatusKind::Success,
                        format!("{}'s invitation is revoked.", revoking.name),
                    ),
                    Err(
                        ContractError::NotFound
                        | ContractError::InvalidInput(_)
                        | ContractError::Backend(Error::NotFound),
                    ) => self.flash(StatusKind::Error, "That invitation is no longer open."),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash(
                            StatusKind::Error,
                            bilibi_ui::forbidden_server_owner(MEMBERS_DENIED),
                        )
                    }
                    Err(ContractError::Backend(
                        error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                    )) => return Err(error),
                    Err(_) => self.flash(
                        StatusKind::Error,
                        "The invitation was not revoked. Try again.",
                    ),
                }
            }
            "request_suspend" | "request_reactivate" | "move_reason" | "cancel_move"
            | "confirm_suspend" | "confirm_reactivate" => {
                self.move_event(db, scope, credential, value, event).await?;
            }
            "save_company" => self.save_company(db, scope, credential, value).await?,
            "save_setting" | "turn_on_setting" | "turn_off_setting" => {
                if event == "save_setting"
                    && get("id") == Some("templates.language")
                    && get("value") == Some("")
                {
                    self.restore_setting(db, scope, credential, "templates.language", event)
                        .await?;
                } else {
                    self.save_setting(db, scope, credential, value).await?;
                }
            }
            "restore_setting" => {
                let key = get("key")
                    .filter(|key| key.len() <= 255)
                    .ok_or(Error::Invalid)?;
                self.restore_setting(db, scope, credential, key, event)
                    .await?;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    /// Opens the Invite dialog, with Tenant Owner selected for `owner` or the
    /// default Staff role selected for workspace members.
    async fn open_invite(&mut self, db: &Db, scope: &Scope, owner: bool) -> Result<()> {
        let mut draft = InviteDraft {
            owner,
            ..InviteDraft::default()
        };
        let setup = self.setup(db, scope).await?;
        let client = db.get().await?;
        if owner {
            draft.roles = self
                .roles(&**client, &setup, OWNER_ROLE)
                .await?
                .into_iter()
                .filter(|role| role.code.as_deref() == Some(OWNER_ROLE))
                .map(|role| role.id)
                .collect();
        } else {
            draft.roles = self
                .staff_roles(&**client, &setup)
                .await?
                .into_iter()
                .filter(|role| {
                    role.is_system && role.code.as_deref() == Some(bilibi_authz::STAFF_ROLE)
                })
                .map(|role| role.id)
                .collect();
        }
        self.inviting = Some(draft);
        Ok(())
    }

    /// Reopens the Invite dialog an address names (`invite=1`, or
    /// `invite=owner` for Invite owner) for an operator who still holds the
    /// setup capability: a dropped socket's remount and a step-up return
    /// rebuild the page from its address, and the form keeps the newer typed
    /// values (as Add Tenant does, #998).
    async fn open_from(
        &mut self,
        db: &Db,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        let owner = match query.get(INVITE).map(String::as_str) {
            Some("1") => false,
            Some("owner") => true,
            _ => return Ok(()),
        };
        if self.inviting.is_none() && self.may(db, scope, bilibi_tenancy::SETUP).await? {
            self.open_invite(db, scope, owner).await?;
        }
        Ok(())
    }

    fn query(&self) -> HashMap<String, String> {
        let mut query = self.members.to_params();
        query.extend(self.companies.to_params());
        if let Some(draft) = &self.inviting {
            let value = if draft.owner { "owner" } else { "1" };
            query.insert(INVITE.into(), value.into());
        }
        query
    }
}

/// A company status as the Companies list words it ("Active").
fn status_label(status: &str) -> String {
    let mut chars = status.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn tenant_id(request: &PageRequest<'_, Scope>) -> Result<i64> {
    params::positive_id(request.path.get("id").map(String::as_str)).ok_or(Error::NotFound)
}

impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "tenant").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "tenant").then_some("Tenant")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if request.operation != "tenant" {
                return Err(Error::NotFound);
            }
            let mut page = SetupPage::new(self, tenant_id(&request)?, request.query)?;
            page.open_from(request.db, scope, request.query).await?;
            let (html, name) = page.body(request.db, scope).await?;
            Ok(PageBody {
                html,
                live: true,
                title: Some(name),
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if request.operation != "tenant" {
                return Err(Error::NotFound);
            }
            let mut page = SetupPage::new(self, tenant_id(&request)?, request.query)?;
            page.open_from(request.db, scope, request.query).await?;
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(page);
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for SetupPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.members =
                        ListState::parse(values, MEMBERS.clone()).map_err(|_| Error::Internal)?;
                    self.companies =
                        ListState::parse(values, COMPANIES.clone()).map_err(|_| Error::Internal)?;
                    self.open_from(request.db, request.scope, values).await?;
                }
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let (html, _) = self.body(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.query(),
                ..LiveBody::default()
            })
        })
    }
}
