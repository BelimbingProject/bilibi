//! `/tenant` (`core/user.pages`, operation `tenant_desks`): a tenant's own page
//! for its desks, offered by `tenancy.tenant.view`. It reads every desk and
//! every staff account without one, gives and removes desks through
//! `core.user.desk.set`, and links a Person through `core.user.account.update`.
//! Reading staff needs `admin.user.view`; changing them needs
//! `admin.user.desk.manage` (and `admin.user.update` for a Person link), proved
//! again by each operation. Counts are per company and per tenant.
use crate::{
    account_agent::{ASSIGN_OWN, LINK_SELF, UPDATE_ACCOUNT},
    contributions::{DESK_MANAGE, UPDATE, VIEW},
    desks::LIVE_DESKS,
    panels::{escape_like, event, render},
    web::Pages,
};
use askama::Template;
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::{Db, Error, Result};
use bilibi_party_ids::PersonId;
use bilibi_security::Scope;
use bilibi_tenancy::{OrganisationDirectory, OrganisationSearch};
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    params, Alert, Attrs, BuiltinColumn, Button, ButtonVariant, Card, Choice, ColumnsOutcome,
    Combobox, ConfirmDialog, EmptyState, FlexRow, FlexTable, Form, Html, IconButton, IconKind,
    ListColumns, ListSpec, ListState, Modal, NoticeKind, Pagination, PanelNotice, RecordLink,
    SectionHeading, SortDir, StatusKind, TableEmpty, ToolbarControl,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
};

/// The menu page of this page, also the fallback landing for a staff member
/// who signs in without a desk.
pub(crate) const MENU_ID: &str = "admin.tenancy.own";
const ANCHOR: &str = "tenant-desks";
const PICKER_LIMIT: usize = 50;

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        param_prefix: "desks_".into(),
        sortable: BTreeMap::from([("person".into(), SortDir::Asc)]),
        default_sort: Some("person".into()),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("tenant desks list spec")
});

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}">{{ notice }}{{ summary }}{{ desks }}{{ deskless }}{{ dialog }}</div>"#,
    ext = "html"
)]
struct View<'a> {
    id: &'a str,
    notice: Html,
    summary: Html,
    desks: Html,
    deskless: Html,
    dialog: Html,
}

/// A staff account as a picker or a deskless row names it.
#[derive(Clone)]
struct Account {
    user: i64,
    name: String,
    email: String,
    person: Option<i64>,
    person_name: Option<String>,
    version: i64,
}

/// A desk row with the Person and company it joins.
struct DeskRow {
    person: i64,
    person_name: String,
    email: String,
    company: i64,
    company_name: String,
}

impl DeskRow {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            person: row.get(0),
            person_name: row.get(1),
            email: row.get::<_, Option<String>>(2).unwrap_or_default(),
            company: row.get(3),
            company_name: row.get(4),
        }
    }
}

/// The one dialog open at a time, with what its form holds so far.
enum Dialog {
    Assign(Assign),
    Link(Link),
}

struct Assign {
    query: String,
    person: Option<(i64, String, String)>,
    company: Option<i64>,
    error: Option<String>,
}

struct Link {
    account: Account,
    person: Option<i64>,
    error: Option<String>,
}

struct PendingRemoval {
    person: i64,
    person_name: String,
    company: i64,
    company_name: String,
}

pub(crate) struct TenantDesks {
    pages: Pages,
    framed: bool,
    list: ListState,
    columns: ListColumns,
    notice: Option<(NoticeKind, String)>,
    dialog: Option<Dialog>,
    pending: Option<PendingRemoval>,
    rows_changed: bool,
}

fn account_from_row(row: &tokio_postgres::Row) -> Account {
    Account {
        user: row.get(0),
        name: row.get(1),
        email: row.get(2),
        person: row.get(3),
        person_name: row.get(4),
        version: row.get(5),
    }
}

/// Staff accounts of the tenant, with their Person when they have a live one.
const ACCOUNTS: &str = "FROM users u \
     JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
     LEFT JOIN persons p ON p.tenant_id = u.tenant_id AND p.id = u.person_id AND p.retired_at IS NULL \
     WHERE u.tenant_id = $1 AND u.kind = 'staff' AND u.deleted_at IS NULL \
       AND u.status IN ('active', 'disabled')";

impl TenantDesks {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            pages,
            framed: request.framed,
            list: ListState::parse(request.query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: ListColumns::mount(
                "tenant-desks-table",
                vec![
                    BuiltinColumn::new("person", "Person"),
                    BuiltinColumn::new("email", "Email"),
                    BuiltinColumn::new("company", "Company"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            notice: None,
            dialog: None,
            pending: None,
            rows_changed: true,
        })
    }

    async fn tenant_name(
        client: &(impl tokio_postgres::GenericClient + Sync),
        tenant: i64,
    ) -> Result<String> {
        Ok(client
            .query_opt(
                "SELECT name FROM tenants WHERE id = $1 AND deleted_at IS NULL",
                &[&tenant],
            )
            .await?
            .ok_or(Error::NotFound)?
            .get(0))
    }

    /// Whether the actor may read staff and change their desks. Nothing about
    /// a named record is looked up or shown without it.
    async fn manages(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<bool> {
        Ok(bilibi_authz::holds_proof(client, scope, VIEW).await?
            && bilibi_authz::holds_proof(client, scope, DESK_MANAGE).await?
            && !bilibi_company::Directory
                .selectable(
                    client,
                    scope,
                    DESK_MANAGE,
                    OrganisationSearch::text("").limit(1),
                )
                .await?
                .is_empty())
    }

    async fn links(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<bool> {
        Ok(Self::manages(client, scope).await?
            && bilibi_authz::holds_proof(client, scope, UPDATE).await?
            && bilibi_authz::holds_proof(client, scope, bilibi_person::LIST).await?)
    }

    async fn require_manage(db: &Db, scope: &Scope) -> Result<()> {
        let client = db.get().await?;
        if !Self::manages(&**client, scope).await? {
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    /// Staff matching the assign picker's query, by Person (one row per Person).
    async fn staff_hits(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        query: &str,
    ) -> Result<Vec<(i64, String, String)>> {
        let trimmed = query.trim();
        let pattern = (!trimmed.is_empty()).then(|| format!("%{}%", escape_like(trimmed)));
        let limit = PICKER_LIMIT as i64;
        Ok(client
            .query(
                "SELECT u.person_id, p.name, min(i.email) \
                 FROM users u \
                 JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
                 JOIN persons p ON p.tenant_id = u.tenant_id AND p.id = u.person_id AND p.retired_at IS NULL \
                 WHERE u.tenant_id = $1 AND u.kind = 'staff' AND u.deleted_at IS NULL \
                   AND u.status IN ('active', 'disabled') \
                   AND ($2::text IS NULL OR p.name ILIKE $2 OR i.email ILIKE $2) \
                 GROUP BY u.person_id, p.name \
                 ORDER BY lower(p.name), u.person_id LIMIT $3",
                &[&scope.tenant(), &pattern, &limit],
            )
            .await?
            .into_iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    }

    async fn account(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        user: i64,
    ) -> Result<Option<Account>> {
        Ok(client
            .query_opt(
                &format!(
                    "SELECT u.id, u.name, i.email, p.id, p.name, u.version {ACCOUNTS} AND u.id = $2"
                ),
                &[&scope.tenant(), &user],
            )
            .await?
            .map(|row| account_from_row(&row)))
    }

    async fn view(&mut self, db: &Db, scope: &Scope) -> Result<LiveBody> {
        self.pages.require(db, scope, bilibi_tenancy::VIEW).await?;
        let tenant = scope.tenant();
        let (tenant_name, can_read, can_manage, can_view_person, may_link) = {
            let client = db.get().await?;
            let tenant_name = Self::tenant_name(&**client, tenant).await?;
            let can_read = bilibi_authz::holds_proof(&**client, scope, VIEW).await?;
            let can_manage = Self::manages(&**client, scope).await?;
            let can_view_person = can_read
                && bilibi_authz::holds_proof(&**client, scope, bilibi_person::VIEW).await?;
            let may_link = can_read && Self::links(&**client, scope).await?;
            (tenant_name, can_read, can_manage, can_view_person, may_link)
        };

        let (desks, total, desk_total, companies, deskless, deskless_total) = if can_read {
            let client = db.get().await?;
            self.list.search = self.list.search.trim().chars().take(200).collect();
            let pattern = (!self.list.search.is_empty())
                .then(|| format!("%{}%", escape_like(&self.list.search)));
            let desc = self.list.sort_dir == Some(SortDir::Desc);
            let order = if desc {
                "lower(d.person_name) DESC, d.company_name DESC, d.id DESC"
            } else {
                "lower(d.person_name) ASC, d.company_name ASC, d.id ASC"
            };
            let limit = self.list.page_size as i64;
            let offset = self.list.offset() as i64;
            let sql = format!(
                "SELECT d.person_id, d.person_name, staff.email, d.company_id, d.company_name, count(*) OVER () AS total \
                 FROM {LIVE_DESKS} d \
                 LEFT JOIN LATERAL ( \
                     SELECT min(i.email) AS email FROM users u \
                     JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
                     WHERE u.tenant_id = d.tenant_id AND u.person_id = d.person_id AND u.kind = 'staff' AND u.deleted_at IS NULL \
                 ) staff ON true \
                 WHERE d.tenant_id = $1 \
                   AND ($4::text IS NULL OR d.person_name ILIKE $4 OR staff.email ILIKE $4 OR d.company_name ILIKE $4) \
                 ORDER BY {order} LIMIT $2 OFFSET $3"
            );
            let mut rows = client
                .query(&sql, &[&tenant, &limit, &offset, &pattern])
                .await?;
            if rows.is_empty() && self.list.page > 1 {
                self.list.page = 1;
                rows = client
                    .query(&sql, &[&tenant, &limit, &0_i64, &pattern])
                    .await?;
            }
            let total = rows.first().map_or(0, |row| row.get::<_, i64>(5));
            let desks: Vec<DeskRow> = rows.iter().map(DeskRow::from_row).collect();
            let counts = client
                .query_one(
                    &format!(
                        "SELECT count(*), count(DISTINCT d.company_id) FROM {LIVE_DESKS} d WHERE d.tenant_id = $1"
                    ),
                    &[&tenant],
                )
                .await?;
            let desk_total: i64 = counts.get(0);
            let companies: i64 = counts.get(1);
            let deskless_where = format!(
                "(u.person_id IS NULL OR NOT EXISTS ( \
                     SELECT 1 FROM {LIVE_DESKS} d \
                     WHERE d.tenant_id = u.tenant_id AND d.person_id = u.person_id))"
            );
            let deskless_total: i64 = client
                .query_one(
                    &format!("SELECT count(*) {ACCOUNTS} AND {deskless_where}"),
                    &[&tenant],
                )
                .await?
                .get(0);
            let deskless: Vec<Account> = client
                .query(
                    &format!(
                        "SELECT u.id, u.name, i.email, p.id, p.name, u.version {ACCOUNTS} \
                         AND {deskless_where} \
                         ORDER BY lower(u.name), u.id LIMIT 100"
                    ),
                    &[&tenant],
                )
                .await?
                .into_iter()
                .map(|row| account_from_row(&row))
                .collect();
            (
                desks,
                total,
                desk_total,
                companies,
                deskless,
                deskless_total,
            )
        } else {
            (Vec::new(), 0, 0, 0, Vec::new(), 0)
        };

        // The tenant's own door to the workflows it defines (ADR 44).
        let may_view_workflows =
            bilibi_authz::holds_proof(&**db.get().await?, scope, bilibi_workflow::DEFINITIONS_VIEW)
                .await?;
        let workflows = if may_view_workflows {
            render(&Button {
                href: bilibi_workflow::DEFINITIONS_PATH,
                id: "tenant-workflows",
                body: Html::text("Workflows"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        let mut summary = Html::EMPTY;
        summary.push(&render(&SectionHeading {
            id: "tenant-summary-heading",
            title: &tenant_name,
            description: "The desks that let this workspace's staff work in its companies.",
            actions: workflows,
            ..SectionHeading::default()
        })?);
        summary.push(&Html::text(&if can_read {
            format!(
                "{desk_total} desk{} in {companies} compan{}. {deskless_total} staff without a desk.",
                if desk_total == 1 { "" } else { "s" },
                if companies == 1 { "y" } else { "ies" },
            )
        } else {
            "You can read this tenant, but not its staff and desks.".to_owned()
        }));
        let summary = render(&Card {
            id: "tenant-summary",
            role: "region",
            labelledby: "tenant-summary-heading",
            body: summary,
            ..Card::default()
        })?;

        // The desks list.
        let mut desks_body = Html::EMPTY;
        if can_read {
            let heading_id = format!("{ANCHOR}-heading");
            desks_body.push(&render(&SectionHeading {
                id: &heading_id,
                title: "Desks",
                count: Some(total as usize),
                description: "Each row is one Person's access to one company.",
                actions: if can_manage {
                    render(&Button {
                        id: &format!("{ANCHOR}-open-add"),
                        event: "tenant_open_assign",
                        button_type: "button",
                        variant: ButtonVariant::Primary,
                        body: Html::text("Give a desk"),
                        ..Button::default()
                    })?
                } else {
                    Html::EMPTY
                },
                ..SectionHeading::default()
            })?);
            let filters_id = format!("{ANCHOR}-filters");
            let search_id = format!("{ANCHOR}-search");
            desks_body.push(&render(&{
                let mut toolbar = bilibi_ui::FilterToolbar::new(
                    &filters_id,
                    vec![ToolbarControl::search(
                        &search_id,
                        "search",
                        "Search desks",
                        &self.list.search,
                        "Search by person, email or company…",
                    )],
                );
                toolbar.event = "tenant_filters";
                toolbar
            })?);
            let mut rows = Vec::with_capacity(desks.len());
            for desk in &desks {
                let person_id = desk.person.to_string();
                let company_id = desk.company.to_string();
                let key = format!("{}-{}", desk.person, desk.company);
                let person = if can_view_person {
                    render(&RecordLink {
                        workspace: self.framed,
                        kind: "core/person",
                        record_id: &person_id,
                        href: &format!("/contacts/{person_id}"),
                        class: "font-medium text-ink-strong hover:underline",
                        body: Html::text(&desk.person_name),
                    })?
                } else {
                    Html::text(&desk.person_name)
                };
                let mut row = FlexRow::new(&key)
                    .slot("person", person)
                    .cell("email", bilibi_ui::Cell::text(&desk.email))
                    .slot(
                        "company",
                        render(&RecordLink {
                            workspace: self.framed,
                            kind: "core/company",
                            record_id: &company_id,
                            href: &format!("/companies/{company_id}"),
                            class: "font-medium text-ink-strong hover:underline",
                            body: Html::text(&desk.company_name),
                        })?,
                    );
                if can_manage {
                    row.actions = render(&IconButton {
                        kind: IconKind::Danger,
                        event: "tenant_request_remove",
                        name: "id",
                        value: &key,
                        ..IconButton::new("trash", &format!("Remove {}'s desk", desk.person_name))
                    })?;
                }
                rows.push(row);
            }
            let mut table = FlexTable::new("tenant-desks-table", self.columns.flex_columns(), rows)
                .sorted(self.list.sort_by.as_deref(), self.list.sort_dir);
            table.actions = can_manage;
            table.framed = false;
            table.caption = "Desks";
            table.event = "tenant_grid";
            table.zoom = self.columns.zoom;
            table.suggestions = self.columns.flex_suggestions();
            table.add_query = &self.columns.add_query;
            if desks.is_empty() {
                table.empty = Some(TableEmpty::State(if self.list.search.is_empty() {
                    EmptyState::missing(
                        "No desks yet.",
                        if can_manage {
                            "Give a staff member a desk so they can work in a company."
                        } else {
                            "Desks given to staff appear here."
                        },
                    )
                } else {
                    EmptyState::missing(
                        format!("No desks match “{}”.", self.list.search),
                        "Clear the search to see all desks.",
                    )
                }));
            }
            desks_body.push(&render(&table)?);
            if total > 0 {
                let counts = bilibi_ui::list_state::PageCounts::new(
                    self.list.page,
                    self.list.page_size,
                    total as u64,
                );
                let page_id = format!("{ANCHOR}-pages");
                let mut pagination = Pagination::new(&page_id, counts, &[25, 50, 100, 300]);
                pagination.page_event = "tenant_page";
                pagination.filters_event = "tenant_filters";
                desks_body.push(&render(&pagination)?);
            }
        } else {
            desks_body.push(&render(&EmptyState::forbidden("view staff"))?);
        }
        if self.rows_changed {
            self.columns
                .load(&desks, |desk| format!("{}-{}", desk.person, desk.company));
        }
        self.rows_changed = true;
        let desks_card = render(&Card {
            id: "tenant-desks-card",
            role: "region",
            labelledby: &format!("{ANCHOR}-heading"),
            body: desks_body,
            ..Card::default()
        })?;

        // Staff without a desk.
        let mut deskless_body = Html::EMPTY;
        if can_read {
            deskless_body.push(&render(&SectionHeading {
                id: &format!("{ANCHOR}-deskless-heading"),
                title: "Staff without a desk",
                count: Some(deskless_total as usize),
                description: "A staff account with no company access cannot work in a company until it has one.",
                ..SectionHeading::default()
            })?);
            let mut rows = Vec::with_capacity(deskless.len());
            for account in &deskless {
                let key = account.user.to_string();
                let person = match &account.person_name {
                    Some(name) => Html::text(name),
                    None => Html::text("No Person linked"),
                };
                let mut row = FlexRow::new(&key)
                    .cell("name", bilibi_ui::Cell::text(&account.name))
                    .cell("email", bilibi_ui::Cell::text(&account.email))
                    .slot("person", person);
                if can_manage {
                    let mut actions = Html::EMPTY;
                    if account.person.is_some() {
                        actions.push(&render(&Button {
                            id: &format!("{ANCHOR}-assign-{}", account.user),
                            event: "tenant_open_assign_for",
                            name: "id",
                            value: &key,
                            button_type: "button",
                            body: Html::text("Give a desk"),
                            ..Button::default()
                        })?);
                    } else if may_link {
                        actions.push(&render(&Button {
                            id: &format!("{ANCHOR}-link-{}", account.user),
                            event: "tenant_open_link",
                            name: "id",
                            value: &key,
                            button_type: "button",
                            body: Html::text("Link a Person"),
                            ..Button::default()
                        })?);
                    }
                    row.actions = actions;
                }
                rows.push(row);
            }
            let columns = ListColumns::mount(
                "tenant-deskless-table",
                vec![
                    BuiltinColumn::new("name", "Name"),
                    BuiltinColumn::new("email", "Email"),
                    BuiltinColumn::new("person", "Person"),
                ],
            )
            .map_err(|_| Error::Internal)?;
            let mut table = FlexTable::new("tenant-deskless-table", columns.flex_columns(), rows);
            table.actions = can_manage;
            table.framed = false;
            table.caption = "Staff without a desk";
            if deskless.is_empty() {
                table.empty = Some(TableEmpty::State(EmptyState::missing(
                    "Every staff account has a desk.",
                    "New staff get one when they join.",
                )));
            }
            deskless_body.push(&render(&table)?);
            if deskless_total as usize > deskless.len() {
                deskless_body.push(&Html::text(&format!(
                    "Showing the first {}. Open a person's User page for the rest.",
                    deskless.len()
                )));
            }
        }
        let deskless_card = render(&Card {
            id: "tenant-deskless-card",
            role: "region",
            labelledby: &format!("{ANCHOR}-deskless-heading"),
            body: deskless_body,
            ..Card::default()
        })?;

        let dialog = match &self.dialog {
            Some(Dialog::Assign(assign)) => {
                let client = db.get().await?;
                self.assign_dialog(&**client, scope, assign, can_manage)
                    .await?
            }
            Some(Dialog::Link(link)) => {
                let may_link = {
                    let client = db.get().await?;
                    Self::links(&**client, scope).await?
                };
                let persons = if may_link {
                    self.pages.person_choices(db, scope).await?
                } else {
                    None
                };
                match persons {
                    Some(persons) => {
                        let event = if link.account.user == scope.user() {
                            LINK_SELF
                        } else {
                            "tenant_link_submit"
                        };
                        self.link_dialog(link, persons, event).await?
                    }
                    None => Html::EMPTY,
                }
            }
            None => match self.pending.as_ref().filter(|_| can_manage) {
                Some(pending) => render(&(ConfirmDialog {
                    id: &format!("{ANCHOR}-remove"),
                    consequence: &format!(
                        "Remove {}'s desk in {}?",
                        pending.person_name, pending.company_name
                    ),
                    detail: "They will no longer be able to choose that company, and any active session there signs out immediately. A staff member's last desk cannot be removed.",
                    confirm: "Remove desk",
                    working: "Removing…",
                    confirm_event: "tenant_confirm_remove",
                    cancel_event: "tenant_cancel_remove",
                }).destructive())?,
                None => Html::EMPTY,
            },
        };

        let mut notice = Html::EMPTY;
        if scope.actor().kind() == bilibi_tenancy::AccountKind::Staff
            && scope.current_company().is_none()
        {
            let guidance = match (scope.actor().person().is_some(), can_manage, may_link) {
                (false, true, true) => "Your account has no desk yet. Link a Person and give yourself a desk below to work in a company.",
                (false, _, _) => "Your account has no Person linked and no desk yet. Ask a tenant administrator to link your Person and give you a desk.",
                (true, true, _) => "Your account has no desk yet. Give yourself a desk below to work in a company.",
                (true, false, _) => "Your account has no desk yet. Ask a tenant administrator to give you a desk in a company.",
            };
            notice.push(&render(&Alert {
                id: "tenant-no-desk-notice",
                kind: StatusKind::Info,
                class: "mb-2",
                body: Html::text(guidance),
            })?);
        }
        if let Some((kind, message)) = self.notice.as_ref() {
            notice.push(&render(&PanelNotice {
                id: &format!("{ANCHOR}-notice"),
                kind: *kind,
                dismiss_event: "tenant_clear_notice",
                class: "mb-2",
                body: Html::text(message),
            })?);
        }
        Ok(LiveBody {
            html: render(&View {
                id: ANCHOR,
                notice,
                summary,
                desks: desks_card,
                deskless: deskless_card,
                dialog,
            })?
            .to_string(),
            query: self.list.to_params(),
            rows: desks.len(),
            ..LiveBody::default()
        })
    }

    async fn assign_dialog(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        assign: &Assign,
        can_manage: bool,
    ) -> Result<Html> {
        if !can_manage {
            return Ok(Html::EMPTY);
        }
        let hits = Self::staff_hits(client, scope, &assign.query).await?;
        let companies = bilibi_company::Directory
            .selectable(
                client,
                scope,
                DESK_MANAGE,
                OrganisationSearch::text("").limit(PICKER_LIMIT),
            )
            .await?;
        // A desk that already exists is not offered again: the operation
        // treats a repeat as invalid input.
        let companies: Vec<_> = match assign.person.as_ref() {
            Some((person, _, _)) => {
                let assigned: std::collections::HashSet<i64> = client
                    .query(
                        "SELECT company_id FROM user_desks WHERE tenant_id = $1 AND person_id = $2",
                        &[&scope.tenant(), person],
                    )
                    .await?
                    .into_iter()
                    .map(|row| row.get(0))
                    .collect();
                companies
                    .into_iter()
                    .filter(|company| !assigned.contains(&company.id.get()))
                    .collect()
            }
            None => companies,
        };
        let mut body = Html::EMPTY;
        if let Some(error) = &assign.error {
            body.push(&render(&PanelNotice {
                id: &format!("{ANCHOR}-assign-notice"),
                kind: NoticeKind::Error,
                dismiss_event: "tenant_clear_modal_error",
                class: "mb-2",
                body: Html::text(error),
            })?);
        }
        let search = Combobox::new(format!("{ANCHOR}-person"), "query")
            .label("Staff member")
            .placeholder("Search staff by name or email…")
            .options(
                hits.iter()
                    .filter(|(id, _, _)| {
                        assign
                            .person
                            .as_ref()
                            .is_none_or(|(chosen, _, _)| chosen != id)
                    })
                    .map(|(id, name, email)| Choice::new(name, id.to_string()).detail(email))
                    .collect(),
            )
            .attrs(Attrs {
                autofocus: true,
                ..Attrs::default()
            });
        body.push(&render(&Form {
            id: &format!("{ANCHOR}-person-search"),
            event: "tenant_person_search",
            change: true,
            body: render(&PersonSearch {
                combo: &search,
                query: &assign.query,
                pick_event: "tenant_person_pick",
            })?,
            ..Form::default()
        })?);
        if let Some((_, name, email)) = &assign.person {
            body.push(&Html::text(&format!("Giving a desk to {name} ({email}). ")));
            body.push(&render(&Button {
                id: &format!("{ANCHOR}-person-clear"),
                event: "tenant_person_clear",
                button_type: "button",
                body: Html::text("Choose someone else"),
                ..Button::default()
            })?);
        }
        let company = Combobox::new(format!("{ANCHOR}-company"), "company_id")
            .label("Company")
            .hint(if companies.is_empty() && assign.person.is_some() {
                "This person already has a desk in every company you can manage."
            } else {
                ""
            })
            .placeholder("Choose a company")
            .options(
                companies
                    .iter()
                    .map(|company| Choice::new(&company.name, company.id.get().to_string()))
                    .collect(),
            );
        let suggested = match assign.company {
            Some(id) => Some(id),
            None => {
                let current = scope
                    .current_company()
                    .map(|id| id.get())
                    .filter(|id| companies.iter().any(|c| c.id.get() == *id));
                match current {
                    Some(id) => Some(id),
                    None => bilibi_company::primary_company(client, scope.tenant())
                        .await?
                        .map(|company| company.id.get())
                        .filter(|id| companies.iter().any(|c| c.id.get() == *id))
                        .or_else(|| (companies.len() == 1).then(|| companies[0].id.get())),
                }
            }
        };
        let company = match suggested {
            Some(id) => company.value(id.to_string()),
            None => company,
        };
        let company = render(&company)?;
        let event = match assign.person.as_ref() {
            Some((person, _, _)) if crate::desks::is_own_first(client, scope, *person).await? => {
                ASSIGN_OWN
            }
            _ => "tenant_assign",
        };
        let mut actions = render(&Button {
            id: &format!("{ANCHOR}-assign-cancel"),
            event: "tenant_close_dialog",
            button_type: "button",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(&Button {
            id: &format!("{ANCHOR}-assign-submit"),
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Giving the desk…",
            body: Html::text("Give the desk"),
            ..Button::default()
        })?);
        body.push(&render(&Form {
            id: &format!("{ANCHOR}-assign-form"),
            event,
            body: company,
            actions,
            ..Form::default()
        })?);
        render(&Modal {
            id: &format!("{ANCHOR}-assign-dialog"),
            title: "Give a desk",
            description: "A desk lets a staff member work in one company.",
            cancel_event: "tenant_close_dialog",
            close_icon: true,
            body,
            ..Modal::default()
        })
    }

    async fn link_dialog(
        &self,
        link: &Link,
        persons: Vec<crate::account_ui::PersonChoice>,
        event: &str,
    ) -> Result<Html> {
        let mut body = Html::EMPTY;
        if let Some(error) = &link.error {
            body.push(&render(&PanelNotice {
                id: &format!("{ANCHOR}-link-notice"),
                kind: NoticeKind::Error,
                dismiss_event: "tenant_clear_modal_error",
                class: "mb-2",
                body: Html::text(error),
            })?);
        }
        let combo = Combobox::new(format!("{ANCHOR}-link-person"), "person_id")
            .label("Person")
            .placeholder("Search people…")
            .options(
                persons
                    .iter()
                    .map(|person| Choice::new(&person.label, person.id.get().to_string()))
                    .collect(),
            );
        let person = match link.person {
            Some(id) => combo.value(id.to_string()),
            None => combo,
        };
        let person = render(&person)?;
        let mut actions = render(&Button {
            id: &format!("{ANCHOR}-link-cancel"),
            event: "tenant_close_dialog",
            button_type: "button",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(&Button {
            id: &format!("{ANCHOR}-link-submit"),
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Linking…",
            body: Html::text("Link the Person"),
            ..Button::default()
        })?);
        body.push(&render(&Form {
            id: &format!("{ANCHOR}-link-form"),
            event,
            body: person,
            actions,
            ..Form::default()
        })?);
        render(&Modal {
            id: &format!("{ANCHOR}-link-dialog"),
            title: &format!("Link a Person to {}", link.account.name),
            description:
                "The Person is who this account is in the workspace; a desk belongs to that Person.",
            cancel_event: "tenant_close_dialog",
            close_icon: true,
            body,
            ..Modal::default()
        })
    }

    async fn submit_desk(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        company: i64,
        person: i64,
        assigned: bool,
    ) -> Result<()> {
        let call = Call {
            scope,
            credential,
            service: "core/user.pages",
            event,
            contract: "core.user.desk.set",
        };
        let written = if event == ASSIGN_OWN {
            // The self path takes no Person, so never answer another's with it.
            if scope.actor().person().map(|own| own.get()) != Some(person) {
                return Err(Error::Invalid);
            }
            self.pages
                .users
                .set_own_desk(db, scope, company)
                .await
                .map_err(ContractError::Backend)
        } else {
            self.pages
                .contracts
                .submit(
                    db,
                    &call,
                    json!({"company_id": company, "person_id": person, "assigned": assigned}),
                )
                .await
                .map(|_| ())
        };
        match written {
            Ok(_) => {
                self.notice = Some((
                    NoticeKind::Success,
                    if assigned {
                        "Desk given.".into()
                    } else {
                        "Desk removed.".into()
                    },
                ));
                if let Some(Dialog::Assign(assign)) = &mut self.dialog {
                    assign.error = None;
                }
                self.dialog = None;
            }
            Err(ContractError::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(error) => {
                let message = refusal(error);
                match &mut self.dialog {
                    Some(Dialog::Assign(assign)) => assign.error = Some(message),
                    _ => self.notice = Some((NoticeKind::Error, message)),
                }
            }
        }
        Ok(())
    }
}

/// Why a desk or Person link submit was refused, as the page says it.
fn refusal(error: ContractError) -> String {
    match error {
        ContractError::InvalidInput(fields) => fields
            .iter()
            .flat_map(|(field, messages)| {
                let subject = match field.as_str() {
                    "person_id" => "That Person",
                    "user_id" => "That account",
                    "company_id" => "That company",
                    _ => "This change",
                };
                messages.iter().map(move |message| {
                    if message.starts_with(char::is_lowercase) {
                        format!("{subject} {message}.")
                    } else {
                        message.clone()
                    }
                })
            })
            .collect::<Vec<_>>()
            .join(" "),
        ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
            "You do not have permission to make this change.".into()
        }
        ContractError::NotFound | ContractError::Backend(Error::NotFound) => {
            "That record is no longer available. Reload the page and try again.".into()
        }
        ContractError::Backend(error) => error.to_string(),
        _ => "The change could not be made.".into(),
    }
}

/// The assign picker's search line: the shared combobox in server-search mode.
#[derive(askama::Template)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::combobox(combo=combo, server_search=true, query=query, pick_event=pick_event) %}{% endcall %}"#,
    ext = "html"
)]
struct PersonSearch<'a> {
    combo: &'a Combobox,
    query: &'a str,
    pick_event: &'a str,
}

impl LiveState<Scope, Error> for TenantDesks {
    fn query_prefix(&self) -> &'static str {
        "desks_"
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.list =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                }
                LiveInput::Event(value) => {
                    let key = event(value)?;
                    match key {
                        "tenant_grid" => match self.columns.handle(
                            &params::string_values_checked(value, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        ) {
                            ColumnsOutcome::Sort(column) => {
                                self.list.next_sort(&column);
                            }
                            ColumnsOutcome::Update | ColumnsOutcome::Noop => {
                                self.rows_changed = false;
                            }
                        },
                        "tenant_filters" => self.list.apply_filters(
                            &params::form_values_checked(
                                value,
                                bilibi_ui::list_state::FILTERS_FORM,
                                params::FIELD_LIMIT,
                            )
                            .map_err(Error::refused)?,
                        ),
                        "tenant_page" => self.list.put_page(value["page"].as_str()),
                        "tenant_clear_notice" => self.notice = None,
                        "tenant_clear_modal_error" => match &mut self.dialog {
                            Some(Dialog::Assign(assign)) => assign.error = None,
                            Some(Dialog::Link(link)) => link.error = None,
                            None => {}
                        },
                        "tenant_open_assign" => {
                            self.dialog = Some(Dialog::Assign(Assign {
                                query: String::new(),
                                person: None,
                                company: None,
                                error: None,
                            }));
                            self.pending = None;
                            self.notice = None;
                        }
                        "tenant_open_assign_for" => {
                            let user =
                                params::positive_id(value["id"].as_str()).ok_or(Error::Invalid)?;
                            Self::require_manage(request.db, request.scope).await?;
                            let client = request.db.get().await?;
                            let account = Self::account(&**client, request.scope, user)
                                .await?
                                .ok_or(Error::NotFound)?;
                            let (person, name, email) = match (account.person, account.person_name)
                            {
                                (Some(person), Some(name)) => (person, name, account.email),
                                _ => return Err(Error::Invalid),
                            };
                            self.dialog = Some(Dialog::Assign(Assign {
                                query: String::new(),
                                person: Some((person, name, email)),
                                company: None,
                                error: None,
                            }));
                            self.pending = None;
                            self.notice = None;
                        }
                        "tenant_person_search" => {
                            if let Some(Dialog::Assign(assign)) = &mut self.dialog {
                                assign.query = value["query"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .chars()
                                    .take(200)
                                    .collect();
                            }
                        }
                        "tenant_person_pick" => {
                            if let Some(Dialog::Assign(assign)) = &mut self.dialog {
                                let id = params::positive_id(
                                    value["record"].as_str().or_else(|| value["value"].as_str()),
                                )
                                .ok_or(Error::Invalid)?;
                                Self::require_manage(request.db, request.scope).await?;
                                let client = request.db.get().await?;
                                let hit = client
                                    .query_opt(
                                        "SELECT u.person_id, p.name, min(i.email) \
                                         FROM users u \
                                         JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
                                         JOIN persons p ON p.tenant_id = u.tenant_id AND p.id = u.person_id AND p.retired_at IS NULL \
                                         WHERE u.tenant_id = $1 AND u.kind = 'staff' AND u.deleted_at IS NULL \
                                           AND u.status IN ('active', 'disabled') AND u.person_id = $2 \
                                         GROUP BY u.person_id, p.name",
                                        &[&request.scope.tenant(), &id],
                                    )
                                    .await?;
                                if let Some(row) = hit {
                                    assign.person = Some((row.get(0), row.get(1), row.get(2)));
                                    assign.error = None;
                                }
                            }
                        }
                        "tenant_person_clear" => {
                            if let Some(Dialog::Assign(assign)) = &mut self.dialog {
                                assign.person = None;
                            }
                        }
                        "tenant_assign" | ASSIGN_OWN => {
                            let assign = match &mut self.dialog {
                                Some(Dialog::Assign(assign)) => assign,
                                _ => return Err(Error::Invalid),
                            };
                            let company = params::positive_id(value["company_id"].as_str())
                                .ok_or_else(|| {
                                    Error::Refused("Choose a company for the desk.".into())
                                })?;
                            let person =
                                assign
                                    .person
                                    .as_ref()
                                    .map(|(id, _, _)| *id)
                                    .ok_or_else(|| {
                                        Error::Refused(
                                            "Choose the staff member for the desk.".into(),
                                        )
                                    })?;
                            assign.company = Some(company);
                            self.submit_desk(
                                request.db,
                                request.scope,
                                request.credential,
                                key,
                                company,
                                person,
                                true,
                            )
                            .await?;
                        }
                        "tenant_request_remove" => {
                            let id = value["id"].as_str().ok_or(Error::Invalid)?;
                            let (person, company) = id.split_once('-').ok_or(Error::Invalid)?;
                            let person = person.parse::<i64>().map_err(|_| Error::Invalid)?;
                            let company = company.parse::<i64>().map_err(|_| Error::Invalid)?;
                            Self::require_manage(request.db, request.scope).await?;
                            let client = request.db.get().await?;
                            let row = client
                                .query_opt(
                                    &format!(
                                        "SELECT d.person_name, d.company_name FROM {LIVE_DESKS} d \
                                         WHERE d.tenant_id = $1 AND d.person_id = $2 AND d.company_id = $3"
                                    ),
                                    &[&request.scope.tenant(), &person, &company],
                                )
                                .await?
                                .ok_or(Error::NotFound)?;
                            self.pending = Some(PendingRemoval {
                                person,
                                person_name: row.get(0),
                                company,
                                company_name: row.get(1),
                            });
                            self.dialog = None;
                        }
                        "tenant_cancel_remove" => self.pending = None,
                        "tenant_confirm_remove" => {
                            let pending = self.pending.take().ok_or(Error::Invalid)?;
                            self.submit_desk(
                                request.db,
                                request.scope,
                                request.credential,
                                key,
                                pending.company,
                                pending.person,
                                false,
                            )
                            .await?;
                        }
                        "tenant_open_link" => {
                            let user =
                                params::positive_id(value["id"].as_str()).ok_or(Error::Invalid)?;
                            let client = request.db.get().await?;
                            if !Self::links(&**client, request.scope).await? {
                                return Err(Error::Forbidden);
                            }
                            let account = Self::account(&**client, request.scope, user)
                                .await?
                                .ok_or(Error::NotFound)?;
                            if account.person.is_some() {
                                return Err(Error::Invalid);
                            }
                            self.dialog = Some(Dialog::Link(Link {
                                account,
                                person: None,
                                error: None,
                            }));
                            self.pending = None;
                            self.notice = None;
                        }
                        "tenant_link_submit" | LINK_SELF => {
                            let person = params::positive_id(value["person_id"].as_str())
                                .ok_or_else(|| Error::Refused("Choose a Person to link.".into()))?;
                            let (user, version) = match &mut self.dialog {
                                Some(Dialog::Link(link)) => {
                                    link.person = Some(person);
                                    (link.account.user, link.account.version)
                                }
                                _ => return Err(Error::Invalid),
                            };
                            let call = Call {
                                scope: request.scope,
                                credential: request.credential,
                                service: "core/user.pages",
                                event: key,
                                contract: UPDATE_ACCOUNT,
                            };
                            let person_id = PersonId::new(person).map_err(|_| Error::Invalid)?;
                            match self
                                .pages
                                .submit_person_link(
                                    request.db,
                                    &call,
                                    user,
                                    version,
                                    Some(person_id),
                                )
                                .await
                            {
                                Ok(_) => {
                                    self.dialog = None;
                                    self.notice =
                                        Some((NoticeKind::Success, "Person linked.".into()));
                                }
                                Err(ContractError::Backend(
                                    error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                                )) => return Err(error),
                                Err(error) => {
                                    let message = refusal(error);
                                    if let Some(Dialog::Link(link)) = &mut self.dialog {
                                        link.error = Some(message);
                                    }
                                }
                            }
                        }
                        "tenant_close_dialog" => self.dialog = None,
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
