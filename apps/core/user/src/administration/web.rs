//! The `/users` page: the
//! shared flexible table over Grid `PageColumns` (arrangement remembered per
//! account; an address that carries `cols`/`z` wins), bounded URL state
//! (`search`, `roleIds`, `page`, `perPage`, `sortBy`, `sortDir`), the search and Roles filters, paging, and the per-row view,
//! impersonate and delete controls.
//!
//! Deleting confirms through the shared dialog: the request holds the listed
//! account whose consequence the dialog states, and `delete` acts on that held
//! account rather than on a client-supplied id, so what was confirmed is what
//! runs. Every write re-proves the actor inside Core User's command; the
//! controls only decide what to draw. Impersonation posts
//! `/admin/impersonate/{id}` (the Web host adapter over Core User's
//! `impersonate`); the control is drawn and disabled by the same rules as
//! the other row actions.
use super::{
    bounded_search,
    bulk_desks::{self, BulkDesksModal, Flash},
    cells::{Actions, Body, CardBody, CreatedCell, Muted, NameCell, PlainName, RolesCell},
    filtered_users, normalize_role_ids, Entry, Membership, Options, Sort, MAX_PAGE, PAGE_SIZES,
};
use crate::{contributions, UserService};
use askama::Template;
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_grid::{Outcome, PageColumns, PageViews};
use bilibi_locale::Locales;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::{InvalidPageSize, ParamNames, FILTERS_FORM},
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, Badge, BadgeKind, BuiltinColumn, Card, Cluster, ColumnType, ConfirmDialog,
    CreateButton, FilterToolbar, FlashGroup, FlexRow, Header, Html, IconButton, Instant, ListSpec,
    ListState, MultiSelect, PageCounts, Pagination, RecordLink, RowMode, SortDir, TableEmpty,
    ToolbarControl,
};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
    time::SystemTime,
};
use tokio_postgres::{GenericClient, IsolationLevel};

bilibi_table_columns::table_columns! { "core/user",
    static USERS = bilibi_table_columns::TableColumns::new("users");
}

const IMPERSONATE: &str = "admin.user.impersonate";
/// The URL key of the Roles filter; its ids are comma-separated in the
/// address and posted as the multi-select's `filters[roleIds][]` values.
const ROLE_IDS: &str = "roleIds";
const MEMBERSHIP: &str = "membership";
const RESET_REQUESTED: &str = "resetRequested";

/// The spec: four sorts (Created first descending), its parameter
/// names, page sizes 25/50/100/300 with `25` for anything else.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("name".into(), SortDir::Asc),
            ("email".into(), SortDir::Asc),
            ("desks".into(), SortDir::Asc),
            ("created_at".into(), SortDir::Desc),
        ]),
        default_sort: Some("name".into()),
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "perPage".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            (
                MEMBERSHIP.into(),
                bilibi_ui::Filter::one_of(&["", "active", "disabled", "invited"], ""),
            ),
            (
                RESET_REQUESTED.into(),
                bilibi_ui::Filter::one_of(&["", "open", "without_desk"], ""),
            ),
        ]),
        param_names: ParamNames {
            sort_by: "sortBy".into(),
            sort_dir: "sortDir".into(),
            ..ParamNames::default()
        },
        omit_blank: vec!["search".into(), MEMBERSHIP.into(), RESET_REQUESTED.into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("users list spec")
});

#[derive(Clone)]
pub struct Pages {
    pub users: Arc<UserService>,
    pub grants: Arc<bilibi_authz::grants::Grants>,
    pub records: Arc<bilibi_records::Records>,
    pub views: Arc<PageViews>,
    pub contracts: Arc<bilibi_agent_api::page::PageContracts>,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
}
impl Pages {
    async fn allowed(&self, db: &Db, scope: &Scope, key: &str) -> Result<bool> {
        let client = db.get().await?;
        match bilibi_authz::authorize_key(&**client, scope, key).await {
            Ok(()) => Ok(true),
            Err(Error::Forbidden) => Ok(false),
            Err(error) => Err(error),
        }
    }
    async fn display(&self, db: &Db, scope: &Scope) -> Result<DisplayContext> {
        let client = db.get().await?;
        let locale = self.locales.resolve(&**client, scope, None).await?.locale;
        self.display.display(&**client, scope, None, locale).await
    }
}
impl Page<Scope, Error> for Pages {
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "index" => &[
                "add user",
                "new user",
                "invite staff",
                "team member",
                "desks",
                "assign desk",
                "workplace",
            ],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("User management")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = self.state(request.db, &request).await?;
            let body = state
                .update(LiveRequest {
                    db: request.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            Ok(PageBody {
                html: body.html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            request.scope.ok_or(Error::Unauthorized)?;
            Ok(Some(self.state(request.db, &request).await?))
        })
    }
}
impl Pages {
    async fn state(
        &self,
        db: &Db,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Box<dyn LiveState<Scope, Error>>> {
        if request.operation != "index" {
            return Err(Error::NotFound);
        }
        let scope = request.scope.ok_or(Error::Unauthorized)?;
        Ok(Box::new(
            Index::new(db, self.clone(), scope, request.query, request.framed).await?,
        ))
    }
}

fn render(template: &impl Template) -> Result<Html> {
    Html::render(template).map_err(|_| Error::Internal)
}
fn event(event: &Value) -> Result<&str> {
    event
        .get("type")
        .and_then(Value::as_str)
        .ok_or(Error::Invalid)
}

/// The initials: the first letter of the first two words.
fn initials(name: &str) -> String {
    let initials: String = name
        .split_whitespace()
        .take(2)
        .filter_map(|word| word.chars().next())
        .flat_map(char::to_uppercase)
        .collect();
    if initials.is_empty() {
        "?".into()
    } else {
        initials
    }
}

/// What the actor may do, read once per render; each command re-proves it.
struct Grants {
    view: bool,
    invite: bool,
    delete: bool,
    impersonate: bool,
    reset: bool,
    desk_manage: bool,
}

struct Index {
    pages: Pages,
    list: ListState,
    role_ids: Vec<i64>,
    repairs: crate::missing_desks::Repairs,
    reload_workplace: bool,
    linked_recovery: Option<(i64, i64)>,
    columns: PageColumns,
    framed: bool,
    flash: Flash,
    /// The listed account a delete dialog is open for.
    pending_delete: Option<Entry>,
    /// The listed invitation a revoke dialog is open for.
    pending_revoke: Option<Entry>,
    /// The listed invitation a resend dialog is open for.
    pending_resend: Option<Entry>,
    pending_reset: Option<(Entry, i64)>,
    reset_error: Option<String>,
    bulk_desks: Option<BulkDesksModal>,
    /// The entries last drawn, so a `request_delete` names only a listed row.
    listed: Vec<Entry>,
}
impl Index {
    async fn new(
        db: &Db,
        pages: Pages,
        scope: &Scope,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        // columns: USERS
        let mut columns = PageColumns::mount(pages.views.clone(), "users", builtins())
            .map(|columns| columns.with_database(&USERS))
            .map_err(|_| Error::Internal)?;
        columns.from_params(db, scope, query).await?;
        let mut index = Self {
            pages,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            role_ids: Vec::new(),
            repairs: Default::default(),
            reload_workplace: false,
            linked_recovery: None,
            columns,
            framed,
            flash: Flash::default(),
            pending_delete: None,
            pending_revoke: None,
            pending_resend: None,
            pending_reset: None,
            reset_error: None,
            bulk_desks: None,
            listed: Vec::new(),
        };
        index.read_params(query);
        Ok(index)
    }
    /// The URL's own values beside `ListState`'s: the Roles filter and the
    /// page cap.
    fn read_params(&mut self, query: &HashMap<String, String>) {
        self.role_ids = normalize_role_ids(
            query
                .get(ROLE_IDS)
                .map(String::as_str)
                .unwrap_or("")
                .split(','),
        );
        self.linked_recovery = query
            .get("recoveryTenant")
            .and_then(|tenant| params::positive_id(Some(tenant)))
            .zip(
                query
                    .get("recoveryAccount")
                    .and_then(|user| params::positive_id(Some(user))),
            );
        self.list.search = bounded_search(&self.list.search);
        self.list.page = self.list.page.min(MAX_PAGE);
    }
    /// The membership the list is narrowed to, if any.
    fn membership(&self) -> Option<Membership> {
        self.list
            .filters
            .get(MEMBERSHIP)
            .and_then(|value| Membership::parse(value))
    }
    fn options(&self) -> Options {
        let sort_key = self.list.sort_by.as_deref().unwrap_or("name");
        let sort = Sort::parse(sort_key).unwrap_or(Sort::Name);
        let descending = match self.list.sort_dir {
            Some(direction) => direction == SortDir::Desc,
            None => sort == Sort::CreatedAt,
        };
        Options {
            // `""` and the PHP-falsey `"0"` disable search.
            search: Some(self.list.search.clone()).filter(|text| !text.is_empty() && text != "0"),
            role_ids: self.role_ids.clone(),
            membership: self.membership(),
            reset_requested: self
                .list
                .filters
                .get(RESET_REQUESTED)
                .is_some_and(|v| v == "open"),
            sort,
            descending,
            page: self.list.page,
            page_size: self.list.page_size,
        }
    }
    async fn grants(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<Grants> {
        Ok(Grants {
            view: bilibi_authz::holds(client, scope, contributions::VIEW).await?,
            invite: bilibi_authz::holds(client, scope, contributions::INVITE).await?,
            delete: bilibi_authz::holds(client, scope, contributions::DELETE).await?,
            impersonate: bilibi_authz::holds(client, scope, IMPERSONATE).await?,
            reset: bilibi_authz::holds(client, scope, crate::RESET_TWO_FACTOR).await?,
            desk_manage: bilibi_authz::holds(client, scope, contributions::DESK_MANAGE).await?,
        })
    }
    async fn role_options(
        &self,
        db: &Db,
        scope: &Scope,
        companies: &[i64],
    ) -> Result<Vec<bilibi_authz::roles::RoleSummary>> {
        let client = db.get().await?;
        Ok(bilibi_authz::roles::list(
            &**client,
            scope,
            companies,
            &bilibi_authz::roles::Query {
                search: String::new(),
                sort: bilibi_authz::roles::Sort::Name,
                descending: false,
                page: 1,
                page_size: 100,
            },
        )
        .await?
        .entries)
    }
    fn instant(display: &DisplayContext, at: SystemTime) -> Result<Instant> {
        let at = Timestamp::try_from(at).map_err(|_| Error::Internal)?;
        let rendered = display.render(at, Format::DateTime, Precision::Minute);
        Ok(Instant::new(
            &rendered.iso,
            &rendered.text,
            &rendered.company,
            &rendered.utc,
            rendered.mode.as_str(),
        ))
    }
    fn actions(
        &self,
        scope: &Scope,
        grants: &Grants,
        user: &Entry,
        add_to: &[bilibi_records::AddTo],
    ) -> Result<Html> {
        let add_to = if !add_to.iter().any(|target| target.has_page())
            || user.membership == Membership::Invited
        {
            Html::EMPTY
        } else {
            let key = user.id.to_string();
            render(&bilibi_ui::AddToMenu::new(
                format!("user-{}-add-to", user.id),
                user.name.clone(),
                add_to
                    .iter()
                    .filter(|target| target.has_page())
                    .map(|target| bilibi_ui::AddToItem {
                        label: target.label.into(),
                        href: target.href(&[bilibi_records::Reference::new("user", key.clone())]),
                        disabled: None,
                    })
                    .collect(),
            ))?
        };
        let own = user.id == scope.user();
        let pending = user.membership == Membership::Invited;
        let reset = if user.can_reset && user.two_factor_enabled {
            let label = format!("Reset 2FA for {}", user.name);
            render(&IconButton {
                id: &format!("user-{}-reset-2fa", user.id),
                title: "Reset 2FA",
                event: "request_reset_two_factor",
                name: "id",
                value: &user.id.to_string(),
                ..IconButton::new("shield-check", &label)
            })?
        } else {
            Html::EMPTY
        };
        let impersonate = if grants.impersonate && !pending {
            let label = format!("Impersonate {}", user.name);
            let id = format!("user-{}-impersonate", user.id);
            let href = format!("/admin/impersonate/{}", user.id);
            let impersonating = scope.impersonator().is_some();
            if !own && !impersonating {
                render(&IconButton {
                    id: &id,
                    href: &href,
                    method: "post",
                    title: "Impersonate this user",
                    ..IconButton::new("impersonate", &label)
                })?
            } else {
                render(&IconButton {
                    id: &id,
                    disabled: true,
                    title: if own {
                        "You cannot impersonate yourself"
                    } else {
                        "Cannot impersonate while impersonating"
                    },
                    ..IconButton::new("impersonate", &label)
                })?
            }
        } else {
            Html::EMPTY
        };
        let change_roles = if grants.invite && pending {
            let label = format!("Change the roles of {}'s invitation", user.name);
            render(&IconButton {
                id: &format!("user-{}-change-roles", user.id),
                href: &format!("/users/invite?user={}", user.id),
                aria_label: &label,
                title: "Change roles",
                class: "ui-named-action",
                ..IconButton::edit("Change roles")
            })?
        } else {
            Html::EMPTY
        };
        let revoke = if grants.invite && pending {
            let label = format!("Revoke {}'s invitation", user.name);
            let id = format!("user-{}-revoke", user.id);
            render(&IconButton {
                id: &id,
                aria_label: &label,
                title: "Revoke invitation",
                class: "ui-named-action",
                event: "request_revoke",
                name: "id",
                value: &user.id.to_string(),
                ..IconButton::delete("Revoke")
            })?
        } else {
            Html::EMPTY
        };
        let resend = if grants.invite && pending && user.invitation.is_some() {
            let label = format!("Send {}'s invitation again", user.name);
            render(&IconButton {
                id: &format!("user-{}-resend", user.id),
                aria_label: &label,
                title: "Send invitation again",
                class: "ui-named-action",
                event: "request_resend",
                name: "id",
                value: &user.id.to_string(),
                ..IconButton::new("paper-airplane", "Resend")
            })?
        } else {
            Html::EMPTY
        };
        let delete = if grants.delete && !pending {
            let label = format!("Remove {}", user.name);
            let id = format!("user-{}-delete", user.id);
            let value = user.id.to_string();
            if !own {
                render(&IconButton {
                    id: &id,
                    aria_label: &label,
                    title: "Remove user",
                    class: "ui-named-action",
                    event: "request_delete",
                    name: "id",
                    value: &value,
                    ..IconButton::delete("Remove")
                })?
            } else {
                render(&IconButton {
                    id: &id,
                    aria_label: &label,
                    disabled: true,
                    title: "You cannot remove your own membership",
                    class: "ui-named-action",
                    ..IconButton::delete("Remove")
                })?
            }
        } else {
            Html::EMPTY
        };
        render(&Actions {
            add_to,
            reset,
            impersonate,
            change_roles,
            resend,
            revoke,
            delete,
        })
    }
    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.refresh_views(db, scope).await?;
        let attention = self
            .list
            .filters
            .get(RESET_REQUESTED)
            .map(String::as_str)
            .unwrap_or_default()
            .to_owned();
        let cross_recovery = self
            .linked_recovery
            .filter(|(tenant, _)| *tenant != scope.tenant());
        let tx = db
            .get_mut_to_read()
            .await?
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let grants = Self::grants(&*tx, scope).await?;
        let without_desk = grants.desk_manage && attention == "without_desk";
        let companies = self.pages.grants.visible_companies(&*tx, scope).await?;
        let page = filtered_users(&*tx, scope, &companies, &self.options(), without_desk).await;
        if matches!(page, Err(Error::Forbidden)) {
            tx.commit().await?;
            return Err(Error::Forbidden);
        }
        let mut page = page?;
        if let Some((tenant, user)) = cross_recovery {
            page.entries = super::query::recovery_entry(&*tx, scope, tenant, user)
                .await?
                .into_iter()
                .collect();
            page.total_entries = page.entries.len() as u64;
        }
        let total_pages = page.total_entries.div_ceil(self.list.page_size);
        if self.list.clamp_to_last_page(total_pages, true) && cross_recovery.is_none() {
            page = filtered_users(&*tx, scope, &companies, &self.options(), without_desk).await?;
        }
        let can_repair = cross_recovery.is_none() && grants.desk_manage;
        let desk_access = bulk_desks::load_access(&*tx, scope, can_repair).await?;
        let repairs = if can_repair {
            let ids: Vec<_> = page.entries.iter().map(|entry| entry.id).collect();
            crate::missing_desks::Repairs::load(&*tx, scope, &self.pages.users, &ids).await?
        } else {
            Default::default()
        };
        tx.commit().await?;
        self.repairs = repairs;
        if desk_access.manageable.is_empty() {
            self.bulk_desks = None;
        }
        let display = self.pages.display(db, scope).await?;
        let keys: Vec<Value> = page.entries.iter().map(|e| json!(e.id)).collect();
        // Grid bounds each projection to 100
        // ids, so a large page is composed from bounded batches.
        if cross_recovery.is_some() {
            self.columns.load(db, scope, &[], &display).await?;
            self.columns.rows = page
                .entries
                .iter()
                .map(|entry| FlexRow::new(entry.id.to_string()))
                .collect();
        } else if keys.is_empty() {
            self.columns.load(db, scope, &[], &display).await?;
        } else {
            let mut rows = Vec::with_capacity(keys.len());
            for batch in keys.chunks(bilibi_grid::query::MAX_ROWS) {
                self.columns.load(db, scope, batch, &display).await?;
                rows.append(&mut self.columns.rows);
            }
            self.columns.rows = rows;
        }
        let compact = self.columns.mode() == RowMode::Compact;
        // Where a staff account may go from here ("Add to team"): rows become
        // draggable and offer "Non-local actions" only when a page accepts one.
        let add_to = if cross_recovery.is_some() {
            Vec::new()
        } else {
            self.pages.records.add_to(db, scope, "user").await?
        };
        let cross_grants = Grants {
            view: false,
            invite: false,
            delete: false,
            impersonate: false,
            reset: grants.reset,
            desk_manage: false,
        };
        let mut rows = self.columns.rows.clone();
        for row in &mut rows {
            let Some(user) = page.entries.iter().find(|e| e.id.to_string() == row.key) else {
                continue;
            };
            row.dom_id = Some(format!("user-{}", user.id));
            let name = if cross_recovery.is_none()
                && grants.view
                && user.membership != Membership::Invited
            {
                render(&RecordLink {
                    workspace: self.framed,
                    kind: "core/user",
                    record_id: &user.id.to_string(),
                    href: &format!("/users/{}", user.id),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text(&user.name),
                })?
            } else {
                render(&PlainName { name: &user.name })?
            };
            row.slots.insert(
                "name".into(),
                render(&NameCell {
                    avatar: !compact,
                    initials: &initials(&user.name),
                    name,
                })?,
            );
            let email = render(&Muted { text: &user.email })?;
            let email_cell = match match user.invitation_delivery {
                Some(crate::InvitationDelivery::Pending) => {
                    Some(("Email pending", BadgeKind::Warning))
                }
                Some(crate::InvitationDelivery::Failed) => {
                    Some(("Email failed", BadgeKind::Danger))
                }
                Some(crate::InvitationDelivery::Sent) => Some(("Email sent", BadgeKind::Neutral)),
                None => None,
            } {
                Some((text, kind)) => {
                    let badge = render(&Badge {
                        kind,
                        dot: false,
                        class: "",
                        body: Html::text(text),
                    })?;
                    render(&Cluster {
                        parts: vec![email, badge],
                    })?
                }
                None => email,
            };
            row.slots.insert("email".into(), email_cell);
            row.slots.insert(
                "desks".into(),
                match user.desks.as_deref() {
                    Some(desks) => Html::text(desks),
                    None if !grants.desk_manage
                        && cross_recovery.is_none()
                        && user.membership == Membership::Active =>
                    {
                        bilibi_ui::status_badge(BadgeKind::Neutral, "No desk")
                    }
                    None => self.repairs.row(user.id)?,
                },
            );
            let (membership, kind) = match user.membership {
                Membership::Active => ("Active", BadgeKind::Neutral),
                Membership::Disabled => ("Disabled", BadgeKind::Neutral),
                Membership::Invited => ("Invited", BadgeKind::Success),
            };
            let membership_cell = render(&Badge {
                kind,
                dot: false,
                class: "",
                body: Html::text(membership),
            })?;
            row.slots.insert("membership".into(), membership_cell);
            let mut badges = Vec::with_capacity(user.roles.len());
            for role in &user.roles {
                badges.push(render(&Badge {
                    kind: if role.is_system {
                        BadgeKind::Success
                    } else {
                        BadgeKind::Neutral
                    },
                    dot: false,
                    class: "",
                    body: Html::text(&role.name),
                })?);
            }
            row.slots
                .insert("roles".into(), render(&RolesCell { badges })?);
            row.slots.insert(
                "reset_requested".into(),
                match user.reset_requested_at {
                    Some(at) => {
                        let time = render(&CreatedCell {
                            id: &format!("user-reset-requested-{}", user.id),
                            i: Self::instant(&display, at)?,
                        })?;
                        render(&Badge {
                            kind: BadgeKind::Warning,
                            dot: false,
                            class: "",
                            body: {
                                let mut body = Html::text("2FA reset requested · ");
                                body.push(&time);
                                body
                            },
                        })?
                    }
                    None => Html::text("—"),
                },
            );
            row.slots.insert(
                "created_at".into(),
                render(&CreatedCell {
                    id: &format!("user-created-{}", user.id),
                    i: Self::instant(&display, user.created_at)?,
                })?,
            );
            if !add_to.is_empty() && user.membership != Membership::Invited {
                row.record = Some(("user".into(), row.key.clone()));
            }
            row.actions = self.actions(
                scope,
                if cross_recovery.is_some() {
                    &cross_grants
                } else {
                    &grants
                },
                user,
                &add_to,
            )?;
        }
        let mut actions = Html::EMPTY;
        if desk_access.multi_company {
            actions.push(&bulk_desks::header_button()?);
        }
        if grants.invite {
            actions.push(&render(&CreateButton {
                noun: "User",
                href: "/users/invite",
                id: "user-invite",
                ..CreateButton::default()
            })?);
        }
        let header = render(&Header {
            title_actions: Html::EMPTY,
            title: Html::text("User management"),
            subtitle: "",
            actions,
        })?;
        let form = self.list.filters_form();
        let roles = self.role_options(db, scope, &companies).await?;
        let mut controls = vec![
            ToolbarControl::search(
                "users-search",
                "search",
                "Search users",
                &form["search"],
                "Search by name or email...",
            ),
            ToolbarControl::select(
                "users-membership-filter",
                MEMBERSHIP,
                "Membership",
                self.membership()
                    .map(Membership::database_value)
                    .unwrap_or(""),
                vec![
                    bilibi_ui::Choice::new("All memberships", ""),
                    bilibi_ui::Choice::new("Active", "active"),
                    bilibi_ui::Choice::new("Disabled", "disabled"),
                    bilibi_ui::Choice::new("Invited", "invited"),
                ],
            ),
            ToolbarControl::multi_select(
                MultiSelect::in_form(FILTERS_FORM, ROLE_IDS)
                    .id("users-role-filter")
                    .label("Roles")
                    .placeholder("All roles")
                    .selection_label(":count role|:count roles")
                    .options(
                        roles
                            .iter()
                            .map(|role| bilibi_ui::Choice::new(&role.name, role.id.to_string()))
                            .collect(),
                    )
                    .values(self.role_ids.iter().map(ToString::to_string).collect()),
            ),
        ];
        let mut attention_choices = vec![bilibi_ui::Choice::new("All users", "")];
        if grants.reset && scope.impersonator().is_none() {
            attention_choices.push(bilibi_ui::Choice::new("Asked for a 2FA reset", "open"));
        }
        if grants.desk_manage && cross_recovery.is_none() {
            attention_choices.push(bilibi_ui::Choice::new("Without a desk", "without_desk"));
        }
        if attention_choices.len() > 1 {
            controls.push(ToolbarControl::select(
                "users-reset-requested-filter",
                RESET_REQUESTED,
                "Needs attention",
                &attention,
                attention_choices,
            ));
        }
        let toolbar = FilterToolbar::new("users-filters", controls);
        let words = toolbar.words();
        let toolbar = render(&toolbar)?;
        let counts = PageCounts::new(self.list.page, self.list.page_size, page.total_entries);
        let mut table = self
            .columns
            .flex_table("users", rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .filtered(words)
            .pagination(Pagination::new("users-pagination", counts, &PAGE_SIZES));
        // The reset column is only useful when a listed user has one pending.
        if page
            .entries
            .iter()
            .all(|user| user.reset_requested_at.is_none())
        {
            table
                .columns
                .retain(|column| column.id != "reset_requested");
        }
        table.caption = "Workspace users";
        table.framed = false;
        table.actions = grants.delete
            || grants.impersonate
            || grants.invite
            || grants.reset
            || add_to.iter().any(|target| target.has_page());
        let only_missing = without_desk
            && self.list.search.is_empty()
            && self.role_ids.is_empty()
            && self.membership().is_none();
        if page.entries.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text("No users found.")));
        }
        let card = render(&Card {
            id: "users-card",
            inner_class: "p-0",
            body: render(&CardBody {
                table: render(&table)?,
            })?,
            ..Card::default()
        })?;
        let dialog = match (
            &self.pending_delete,
            &self.pending_revoke,
            &self.pending_resend,
            &self.pending_reset,
        ) {
            (Some(entry), _, _, _) => render(&(ConfirmDialog{ id: "delete-user-confirm",
                consequence: &format!("{}'s membership in this workspace will be removed.", entry.name),
                detail: "They can still sign in to other workspaces.",
                confirm: "Remove",
                working: "Removing…",
                confirm_event: "delete",
                cancel_event: "cancel_delete",
            }.destructive()))?,
            (_, Some(entry), _, _) => render(&(ConfirmDialog{ id: "revoke-invitation-confirm",
                consequence: &format!("{}'s invitation will be revoked.", entry.name),
                detail: "The invitation link will stop working and the pending membership will be removed.",
                confirm: "Revoke",
                working: "Revoking…",
                confirm_event: "revoke",
                cancel_event: "cancel_revoke",
            }.destructive()))?,
            (_, _, Some(entry), _) => render(&ConfirmDialog {
                id: "resend-invitation-confirm",
                consequence: &format!("{} gets a new link at the same email address.", entry.name),
                detail: "The earlier link stops working. To use a different address, revoke this invitation and send a new one.",
                confirm: "Send again",
                working: "Sending…",
                confirm_event: "resend",
                cancel_event: "cancel_resend",
            })?,
            (_, _, _, Some((entry, _))) => self.pages.users.two_factor_reset_dialog(scope, &entry.name, crate::PATH, self.reset_error.as_deref()).await?,
            (None, None, None, None) => match &self.bulk_desks {
                Some(modal) => {
                    let client = db.get().await?;
                    bulk_desks::render_modal(&**client, scope, modal, &desk_access.manageable).await?
                }
                None => Html::EMPTY,
            },
        };
        let rows = page.entries.len();
        self.listed = page.entries;
        let html = render(&bilibi_ui::Page {
            id: "users-index",
            body: render(&Body {
                flash: render(&FlashGroup {
                    id: "flash-group",
                    flash: self.flash.map(),
                })?,
                header,
                missing: self.repairs.alert(scope, only_missing)?,
                toolbar,
                card,
                dialog,
            })?,
            ..bilibi_ui::Page::default()
        })?
        .to_string();
        let query = self.query();
        let reload = std::mem::take(&mut self.reload_workplace);
        Ok(LiveBody {
            redirect: reload.then(|| params::address("/users", &query)),
            flash: if reload { self.flash.0.take() } else { None },
            html,
            query,
            rows,
            ..LiveBody::default()
        })
    }
    fn query(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        if !self.role_ids.is_empty() {
            query.insert(
                ROLE_IDS.into(),
                self.role_ids
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        if let Some(membership) = self.membership() {
            query.insert(MEMBERSHIP.into(), membership.database_value().into());
        }
        if let Some((tenant, user)) = self.linked_recovery {
            query.insert("recoveryTenant".into(), tenant.to_string());
            query.insert("recoveryAccount".into(), user.to_string());
        }
        query.extend(self.columns.params());
        query
    }
    fn listed(&self, value: &Value) -> Option<&Entry> {
        let id = params::positive_id(value.get("id").and_then(Value::as_str))
            .or_else(|| value.get("id").and_then(Value::as_i64))?;
        self.listed.iter().find(|entry| entry.id == id)
    }
    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let key = event(value)?;
        if key == "repair_desk" {
            let call = Call {
                scope,
                credential,
                service: super::SERVICE,
                event: key,
                contract: "core.user.desk.set",
            };
            let key = value["key"].as_str().ok_or(Error::Invalid)?;
            match self
                .repairs
                .submit(db, &self.pages.contracts, &call, key)
                .await
            {
                Ok((message, own)) => {
                    self.reload_workplace = own;
                    self.flash.success(message);
                }
                Err(ContractError::Backend(
                    error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                )) => return Err(error),
                Err(error) => self.flash.error(bulk_desks::write_refusal(error)),
            }
            return Ok(());
        }
        if key == "open_add_desks" {
            self.pending_delete = None;
            self.pending_revoke = None;
            self.pending_resend = None;
            self.pending_reset = None;
        }
        if bulk_desks::handle_event(
            &self.pages.contracts,
            db,
            scope,
            credential,
            key,
            value,
            &mut self.bulk_desks,
            &mut self.flash,
        )
        .await?
        {
            return Ok(());
        }
        match key {
            "filters" => {
                let filters = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.list.apply_filters(&filters);
                self.list.search = bounded_search(&self.list.search);
                // The multi-select posts a hidden `""` beside its checked
                // values, so an empty selection clears the filter.
                if let Some(posted) = value
                    .get(format!("{FILTERS_FORM}[{ROLE_IDS}][]"))
                    .and_then(Value::as_array)
                {
                    self.role_ids = normalize_role_ids(posted.iter().filter_map(Value::as_str));
                    self.list.page = 1;
                }
            }
            "page" => self
                .list
                .put_page(value.get("page").and_then(Value::as_str)),
            "sort" => {
                self.list
                    .next_sort(value.get("sort").and_then(Value::as_str).unwrap_or(""));
            }
            "grid" => {
                let query = self.query();
                if let Outcome::Sort(key) = self
                    .columns
                    .handle(
                        db,
                        scope,
                        &PageColumns::event_values(value)?,
                        bilibi_grid::ViewCaller {
                            contracts: &self.pages.contracts,
                            credential,
                            service: super::SERVICE,
                            event: "grid",
                            query,
                        },
                    )
                    .await?
                {
                    self.list.next_sort(&key);
                }
            }
            "request_delete" => {
                self.flash.0 = None;
                if !self.pages.allowed(db, scope, contributions::DELETE).await? {
                    self.flash.error(bilibi_ui::forbidden("remove users"));
                } else if params::positive_id(value.get("id").and_then(Value::as_str))
                    == Some(scope.user())
                {
                    self.flash.error("You cannot remove your own membership.");
                } else if let Some(entry) = self.listed(value).cloned() {
                    self.pending_delete = Some(entry);
                    self.pending_revoke = None;
                    self.pending_resend = None;
                    self.pending_reset = None;
                    self.bulk_desks = None;
                } else {
                    self.flash.error("That user no longer exists.");
                }
            }
            "cancel_delete" => self.pending_delete = None,
            "request_revoke" => {
                self.flash.0 = None;
                if !self.pages.allowed(db, scope, contributions::INVITE).await? {
                    self.flash.error(bilibi_ui::forbidden("revoke invitations"));
                } else if let Some(entry) = self
                    .listed(value)
                    .filter(|entry| {
                        entry.membership == Membership::Invited && entry.invitation.is_some()
                    })
                    .cloned()
                {
                    self.pending_revoke = Some(entry);
                    self.pending_delete = None;
                    self.pending_resend = None;
                    self.pending_reset = None;
                    self.bulk_desks = None;
                } else {
                    self.flash.error("That invitation no longer exists.");
                }
            }
            "cancel_revoke" => self.pending_revoke = None,
            "request_resend" => {
                self.flash.0 = None;
                if !self.pages.allowed(db, scope, contributions::INVITE).await? {
                    self.flash.error(bilibi_ui::forbidden("send invitations"));
                } else if let Some(entry) = self
                    .listed(value)
                    .filter(|entry| {
                        entry.membership == Membership::Invited && entry.invitation.is_some()
                    })
                    .cloned()
                {
                    self.pending_resend = Some(entry);
                    self.pending_delete = None;
                    self.pending_revoke = None;
                    self.pending_reset = None;
                    self.bulk_desks = None;
                } else {
                    self.flash.error("That invitation no longer exists.");
                }
            }
            "cancel_resend" => self.pending_resend = None,
            "resend" => {
                let Some(entry) = self.pending_resend.take() else {
                    return Ok(());
                };
                let Some(invitation) = entry.invitation else {
                    return Ok(());
                };
                let call = bilibi_agent_api::page::Call {
                    scope,
                    credential,
                    service: super::SERVICE,
                    event: "resend",
                    contract: crate::invitations_agent::RESEND,
                };
                match self
                    .pages
                    .contracts
                    .submit(db, &call, serde_json::json!({"invitation_id": invitation}))
                    .await
                {
                    Ok(_) => self.flash.success(format!(
                        "A new invitation link was made for {}. The list shows when its email is sent.",
                        entry.email
                    )),
                    Err(
                        bilibi_agent_api::Error::Forbidden
                        | bilibi_agent_api::Error::Backend(Error::Forbidden),
                    ) => self.flash.error(bilibi_ui::forbidden("send invitations")),
                    Err(bilibi_agent_api::Error::InvalidInput(_)) => {
                        self.flash.error("That invitation no longer exists.")
                    }
                    Err(bilibi_agent_api::Error::Backend(Error::Refused(reason))) => {
                        self.flash.error(reason)
                    }
                    Err(bilibi_agent_api::Error::Backend(error)) => return Err(error),
                    Err(_) => self.flash.error(format!(
                        "{}'s invitation was not sent again. Reload the page and try again.",
                        entry.name
                    )),
                }
            }
            "request_reset_two_factor" => {
                self.flash.0 = None;
                if !self
                    .pages
                    .allowed(db, scope, crate::RESET_TWO_FACTOR)
                    .await?
                {
                    self.flash.error(bilibi_ui::forbidden("reset 2FA"));
                } else if let Some(entry) = self
                    .listed(value)
                    .filter(|entry| entry.can_reset && entry.two_factor_enabled)
                    .cloned()
                {
                    let tenant = self
                        .linked_recovery
                        .filter(|(_, linked)| *linked == entry.id)
                        .map(|(tenant, _)| tenant)
                        .unwrap_or_else(|| scope.tenant());
                    self.pending_reset = Some((entry, tenant));
                    self.reset_error = None;
                    self.pending_delete = None;
                    self.pending_revoke = None;
                    self.pending_resend = None;
                    self.bulk_desks = None;
                } else {
                    self.flash.error("That user no longer exists.");
                }
            }
            "cancel_reset_two_factor" => {
                self.pending_reset = None;
                self.reset_error = None;
            }
            "reset_two_factor" => {
                let Some((entry, tenant)) = self.pending_reset.clone() else {
                    return Ok(());
                };
                let proof = value
                    .get("proof")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if proof.is_empty() {
                    self.reset_error =
                        Some("Enter the current code from your authenticator app.".into());
                    return Ok(());
                }
                let presented = scope.clone().presenting_step_up(proof);
                let call = bilibi_agent_api::page::Call {
                    scope: &presented,
                    credential,
                    service: super::SERVICE,
                    event: "reset_two_factor",
                    contract: crate::two_factor::recovery::RESET,
                };
                match self
                    .pages
                    .contracts
                    .submit(db, &call, json!({"tenant_id":tenant,"user_id":entry.id}))
                    .await
                {
                    Ok(_) => {
                        self.pending_reset = None;
                        self.reset_error = None;
                        self.flash
                            .success(format!("{}'s 2FA was reset.", entry.name));
                    }
                    Err(bilibi_agent_api::Error::Backend(error @ Error::StepUpRequired { .. })) => {
                        let Error::StepUpRequired { reason, .. } = error else {
                            unreachable!()
                        };
                        match reason {
                            "not_enrolled" => return Err(error),
                            "invalid_code" => self.reset_error = Some("That code was not accepted. Enter the current code from your authenticator app.".into()),
                            "locked" => self.reset_error = Some("Too many wrong codes. Wait a while, then try again with a fresh code.".into()),
                            _ => self.reset_error = Some("Enter the current code from your authenticator app.".into()),
                        }
                    }
                    Err(bilibi_agent_api::Error::Backend(Error::Forbidden))
                    | Err(bilibi_agent_api::Error::Forbidden) => {
                        self.pending_reset = None;
                        self.flash.error("This account cannot be reset by you.")
                    }
                    Err(bilibi_agent_api::Error::Backend(error)) => return Err(error),
                    Err(_) => self.flash.error(format!(
                        "{}'s 2FA was not reset. Reload the page and try again.",
                        entry.name
                    )),
                }
            }
            "revoke" => {
                let Some(entry) = self.pending_revoke.take() else {
                    return Ok(());
                };
                let Some(invitation) = entry.invitation else {
                    return Ok(());
                };
                let call = bilibi_agent_api::page::Call {
                    scope,
                    credential,
                    service: super::SERVICE,
                    event: "revoke",
                    contract: crate::invitations_agent::REVOKE,
                };
                match self
                    .pages
                    .contracts
                    .submit(db, &call, serde_json::json!({"invitation_id": invitation}))
                    .await
                {
                    Ok(_) => self
                        .flash
                        .success(format!("{}'s invitation was revoked.", entry.name)),
                    Err(
                        bilibi_agent_api::Error::Forbidden
                        | bilibi_agent_api::Error::Backend(Error::Forbidden),
                    ) => self.flash.error(bilibi_ui::forbidden("revoke invitations")),
                    Err(bilibi_agent_api::Error::InvalidInput(_)) => {
                        self.flash.error("That invitation no longer exists.")
                    }
                    Err(bilibi_agent_api::Error::Backend(error)) => return Err(error),
                    Err(_) => self.flash.error(format!(
                        "{}'s invitation was not revoked. Reload the page and try again.",
                        entry.name
                    )),
                }
            }
            "delete" => {
                let Some(entry) = self.pending_delete.take() else {
                    return Ok(());
                };
                let call = Call {
                    scope,
                    credential,
                    service: super::SERVICE,
                    event: "delete",
                    contract: crate::account_agent::REMOVE_MEMBERSHIP,
                };
                match self
                    .pages
                    .contracts
                    .submit(db, &call, json!({"user_id":entry.id}))
                    .await
                {
                    Ok(_) => self
                        .flash
                        .success(format!("{}'s membership was removed.", entry.name)),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash.error(bilibi_ui::forbidden("remove users"))
                    }
                    Err(ContractError::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized)
                    }
                    Err(ContractError::InvalidInput(fields)) => {
                        let outranked = crate::AccountError::Outranked.to_string();
                        let message = if fields
                            .values()
                            .flatten()
                            .any(|message| message == &outranked)
                        {
                            outranked
                        } else {
                            format!(
                                "{} was not removed. Reload the page and try again.",
                                entry.name
                            )
                        };
                        self.flash.error(message);
                    }
                    Err(ContractError::Backend(Error::Refused(reason))) => self.flash.error(reason),
                    Err(_) => self.flash.error(format!(
                        "{} was not removed. Reload the page and try again.",
                        entry.name
                    )),
                }
            }
            "clear-flash" => self.flash.dismiss(value.get("key").and_then(Value::as_str)),
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}
impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(query) => {
                    self.list =
                        ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.read_params(query);
                    self.columns
                        .from_params(request.db, request.scope, query)
                        .await?;
                }
                LiveInput::Event(value) => {
                    self.handle(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}

/// The built-in columns, in their order, labels, types and sort ids.
fn builtins() -> Vec<BuiltinColumn> {
    let mut created = BuiltinColumn::new("created_at", "Created").sortable("created_at");
    created.kind = ColumnType::Datetime;
    created.sort_id = Some("users-sort-created".into());
    let mut name = BuiltinColumn::new("name", "Name").sortable("name");
    name.sort_id = Some("users-sort-name".into());
    let mut email = BuiltinColumn::new("email", "Email").sortable("email");
    email.sort_id = Some("users-sort-email".into());
    let mut company = BuiltinColumn::new("desks", "Desks").sortable("desks");
    company.sort_id = Some("users-sort-company".into());
    vec![
        name,
        email,
        company,
        BuiltinColumn::new("roles", "Roles"),
        BuiltinColumn::new("membership", "Membership"),
        BuiltinColumn::new("reset_requested", "2FA Reset"),
        created,
    ]
}

fn agent_columns<'a>(
    _client: &'a tokio_postgres::Client,
    _scope: &'a Scope,
    views: Arc<bilibi_grid::PageViews>,
) -> bilibi_grid::PageColumnsFuture<'a> {
    Box::pin(async move {
        // columns: USERS
        PageColumns::mount(views, "users", builtins())
            .map(|columns| columns.with_database(&USERS))
            .map_err(|_| Error::Internal)
    })
}

bilibi_grid::contribute_page_metadata!(
    "core/user",
    "core/user.grid-page",
    "users",
    None,
    crate::contributions::LIST,
    Some(|| SPEC.clone()),
    &[
        (
            "roleIds",
            "Comma-separated role IDs; any selected role matches"
        ),
        (
            "resetRequested",
            "Use open for 2FA reset requests or without_desk for active users without a desk"
        )
    ],
    None,
    agent_columns
);
