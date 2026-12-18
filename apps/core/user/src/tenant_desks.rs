//! `/tenant` (`core/user.pages`, operation `tenant_desks`): a tenant's own page
//! for its staff and desks, offered by `tenancy.tenant.view`. Shows all tenant
//! staff in one unified `Staff & Desks` table: seated staff show their company
//! desk(s), and any genuinely deskless staff show `No desk` with a 1-click
//! `Add desk` action that auto-links or creates their `Person` behind the
//! scenes via `core.user.desk.set` (or `set_own_desk` for one's own first desk).
use crate::{
    account_agent::ASSIGN_OWN,
    contributions::{DESK_MANAGE, VIEW},
    desks::{manageable_operating_companies, LIVE_DESKS},
    panels::{escape_like, event, render},
    web::Pages,
};
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::{Db, Error, Result};
use bilibi_security::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    params, Alert, Attrs, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, Cell,
    Choice, ColumnsOutcome, Combobox, ConfirmDialog, CreateButton, EmptyState, FilterToolbar,
    FlexRow, FlexTable, Form, Header, Html, IconButton, ListColumns, ListSpec, ListState, Modal,
    NoticeKind, PageVariant, Pagination, PanelNotice, RecordLink, SectionHeading, SortDir,
    StatusKind, TableEmpty, ToolbarControl,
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
        sortable: BTreeMap::from([
            ("person".into(), SortDir::Asc),
            ("email".into(), SortDir::Asc),
            ("company".into(), SortDir::Asc),
        ]),
        default_sort: Some("person".into()),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("tenant desks list spec")
});

/// A staff account as a picker item names it (with or without a linked Person).
#[derive(Clone)]
struct StaffTarget {
    user: i64,
    person: Option<i64>,
    name: String,
    email: String,
}

/// One row of the unified `Staff & Desks` table: either a live desk or a
/// genuinely deskless staff account (`company == None`).
struct StaffDeskRow {
    user: Option<i64>,
    person: Option<i64>,
    display_name: String,
    email: String,
    company: Option<i64>,
    company_name: Option<String>,
    company_archived: bool,
}

impl StaffDeskRow {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            person: row.get(0),
            display_name: row.get(1),
            email: row.get::<_, Option<String>>(2).unwrap_or_default(),
            company: row.get(3),
            company_name: row.get(4),
            user: row.get(5),
            company_archived: row.get(6),
        }
    }

    fn key(&self) -> String {
        match (self.person, self.company, self.user) {
            (Some(person), Some(company), _) => format!("{person}-{company}"),
            (_, _, Some(user)) => format!("u-{user}"),
            (Some(person), None, None) => format!("p-{person}"),
            (None, None, None) => "0".into(),
            (None, Some(company), None) => format!("c-{company}"),
        }
    }
}

struct Assign {
    query: String,
    target: Option<StaffTarget>,
    company: Option<i64>,
    error: Option<String>,
    /// Set when Add desks is pressed with no staff member chosen; shown
    /// under the Staff member box, where the person is looking.
    staff_missing: bool,
    /// Set when Add desks is pressed with no company chosen; shown under
    /// the Company box, and the box stays empty instead of refilling.
    company_missing: bool,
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
    assign: Option<Assign>,
    pending: Option<PendingRemoval>,
    rows_changed: bool,
}

const ACCOUNTS: &str = "FROM users u \
     JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
     LEFT JOIN persons p ON p.tenant_id = u.tenant_id AND p.id = u.person_id AND p.retired_at IS NULL \
     WHERE u.tenant_id = $1 AND u.kind = 'staff' AND u.deleted_at IS NULL \
       AND u.status IN ('active', 'disabled')";

fn staff_target_from_row(row: &tokio_postgres::Row) -> StaffTarget {
    StaffTarget {
        user: row.get(0),
        person: row.get(1),
        name: row.get(2),
        email: row.get(3),
    }
}

impl TenantDesks {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            pages,
            framed: request.framed,
            list: ListState::parse(request.query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: ListColumns::mount(
                "tenant-desks-table",
                vec![
                    BuiltinColumn::new("person", "Person").sortable("person"),
                    BuiltinColumn::new("email", "Email").sortable("email"),
                    BuiltinColumn::new("company", "Company").sortable("company"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            notice: None,
            assign: None,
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

    async fn manages(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<bool> {
        Ok(bilibi_authz::holds_proof(client, scope, VIEW).await?
            && bilibi_authz::holds_proof(client, scope, DESK_MANAGE).await?
            && !manageable_operating_companies(client, scope)
                .await?
                .is_empty())
    }

    async fn require_manage(db: &Db, scope: &Scope) -> Result<()> {
        let client = db.get().await?;
        if !Self::manages(&**client, scope).await? {
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    /// Staff matching the assign picker's query (both with and without a Person).
    async fn staff_hits(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        query: &str,
    ) -> Result<Vec<StaffTarget>> {
        let trimmed = query.trim();
        let pattern = (!trimmed.is_empty()).then(|| format!("%{}%", escape_like(trimmed)));
        let limit = PICKER_LIMIT as i64;
        Ok(client
            .query(
                &format!(
                    "SELECT u.id, p.id, COALESCE(p.name, u.name) AS display_name, i.email {ACCOUNTS} \
                       AND ($2::text IS NULL OR COALESCE(p.name, u.name) ILIKE $2 OR u.name ILIKE $2 OR i.email ILIKE $2) \
                     ORDER BY lower(COALESCE(p.name, u.name)), u.id LIMIT $3"
                ),
                &[&scope.tenant(), &pattern, &limit],
            )
            .await?
            .into_iter()
            .map(|row| staff_target_from_row(&row))
            .collect())
    }

    async fn staff_target(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        user: i64,
    ) -> Result<Option<StaffTarget>> {
        Ok(client
            .query_opt(
                &format!(
                    "SELECT u.id, p.id, COALESCE(p.name, u.name) AS display_name, i.email {ACCOUNTS} AND u.id = $2"
                ),
                &[&scope.tenant(), &user],
            )
            .await?
            .map(|row| staff_target_from_row(&row)))
    }

    async fn view(&mut self, db: &Db, scope: &Scope) -> Result<LiveBody> {
        self.pages.require(db, scope, bilibi_tenancy::VIEW).await?;
        let tenant = scope.tenant();
        let (tenant_name, can_read, can_manage, can_view_person, may_view_workflows, manageable) = {
            let client = db.get().await?;
            let tenant_name = Self::tenant_name(&**client, tenant).await?;
            let can_read = bilibi_authz::holds_proof(&**client, scope, VIEW).await?;
            let manageable =
                if can_read && bilibi_authz::holds_proof(&**client, scope, DESK_MANAGE).await? {
                    manageable_operating_companies(&**client, scope).await?
                } else {
                    Vec::new()
                };
            let can_manage = !manageable.is_empty();
            let can_view_person = can_read
                && bilibi_authz::holds_proof(&**client, scope, bilibi_person::VIEW).await?;
            let may_view_workflows =
                bilibi_authz::holds_proof(&**client, scope, bilibi_workflow::DEFINITIONS_VIEW)
                    .await?;
            (
                tenant_name,
                can_read,
                can_manage,
                can_view_person,
                may_view_workflows,
                manageable,
            )
        };

        let (entries, total, desk_total, companies, deskless_total) = if can_read {
            let client = db.get().await?;
            self.list.search = self.list.search.trim().chars().take(200).collect();
            let pattern = (!self.list.search.is_empty())
                .then(|| format!("%{}%", escape_like(&self.list.search)));
            let desc = self.list.sort_dir == Some(SortDir::Desc);
            let order = match (self.list.sort_by.as_deref(), desc) {
                (Some("email"), false) => "lower(email) ASC, lower(display_name) ASC, sort_id ASC",
                (Some("email"), true) => {
                    "lower(email) DESC, lower(display_name) DESC, sort_id DESC"
                }
                (Some("company"), false) => {
                    "company_name IS NULL ASC, lower(COALESCE(company_name, '')) ASC, lower(display_name) ASC, sort_id ASC"
                }
                (Some("company"), true) => {
                    "company_name IS NULL DESC, lower(COALESCE(company_name, '')) DESC, lower(display_name) DESC, sort_id DESC"
                }
                (_, true) => {
                    "lower(display_name) DESC, lower(COALESCE(company_name, '')) DESC, sort_id DESC"
                }
                _ => "lower(display_name) ASC, lower(COALESCE(company_name, '')) ASC, sort_id ASC",
            };
            let limit = self.list.page_size as i64;
            let offset = self.list.offset() as i64;
            let sql = format!(
                "WITH unified AS ( \
                     SELECT d.person_id AS person_id, d.person_name AS display_name, \
                            COALESCE(staff.email, '') AS email, d.company_id AS company_id, \
                            d.company_name AS company_name, staff.user_id AS user_id, \
                            (c.status = 'archived') AS company_archived, d.id AS sort_id \
                     FROM {LIVE_DESKS} d \
                     JOIN companies c ON c.tenant_id = d.tenant_id AND c.id = d.company_id \
                     LEFT JOIN LATERAL ( \
                         SELECT u.id AS user_id, i.email AS email \
                         FROM users u \
                         JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
                         WHERE u.tenant_id = d.tenant_id AND u.person_id = d.person_id \
                           AND u.kind = 'staff' AND u.deleted_at IS NULL \
                         ORDER BY u.id LIMIT 1 \
                     ) staff ON true \
                     WHERE d.tenant_id = $1 \
                     UNION ALL \
                     SELECT p.id AS person_id, COALESCE(p.name, u.name) AS display_name, \
                            i.email AS email, NULL::bigint AS company_id, \
                            NULL::text AS company_name, u.id AS user_id, \
                            false AS company_archived, u.id AS sort_id \
                     {ACCOUNTS} \
                       AND (u.person_id IS NULL OR NOT EXISTS ( \
                           SELECT 1 FROM {LIVE_DESKS} d \
                           WHERE d.tenant_id = u.tenant_id AND d.person_id = u.person_id)) \
                 ) \
                 SELECT person_id, display_name, email, company_id, company_name, user_id, \
                        company_archived, count(*) OVER () AS total \
                 FROM unified \
                 WHERE ($4::text IS NULL OR display_name ILIKE $4 OR email ILIKE $4 \
                        OR COALESCE(company_name, 'No desk') ILIKE $4) \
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
            let total = rows.first().map_or(0, |row| row.get::<_, i64>(7));
            let entries: Vec<StaffDeskRow> = rows.iter().map(StaffDeskRow::from_row).collect();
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
            let deskless_total: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) {ACCOUNTS} \
                           AND (u.person_id IS NULL OR NOT EXISTS ( \
                               SELECT 1 FROM {LIVE_DESKS} d \
                               WHERE d.tenant_id = u.tenant_id AND d.person_id = u.person_id))"
                    ),
                    &[&tenant],
                )
                .await?
                .get(0);
            (entries, total, desk_total, companies, deskless_total)
        } else {
            (Vec::new(), 0, 0, 0, 0)
        };

        let mut header_actions = Html::EMPTY;
        if may_view_workflows {
            header_actions.push(&render(&Button {
                href: bilibi_workflow::DEFINITIONS_PATH,
                id: "tenant-workflows",
                body: Html::text("Workflows"),
                ..Button::default()
            })?);
        }
        if can_manage {
            header_actions.push(&render(&CreateButton {
                id: &format!("{ANCHOR}-open-add"),
                noun: "Desks",
                event: "tenant_open_assign",
                button_type: "button",
                ..CreateButton::default()
            })?);
        }
        let subtitle = if can_read {
            let base = format!(
                "{desk_total} desk{} in {companies} compan{}.",
                if desk_total == 1 { "" } else { "s" },
                if companies == 1 { "y" } else { "ies" },
            );
            if deskless_total > 0 {
                format!("{base} {deskless_total} unassigned.")
            } else {
                base
            }
        } else {
            "You can read this tenant, but not its staff and desks.".to_owned()
        };

        let mut body = render(&Header {
            title: Html::text(&tenant_name),
            subtitle: &subtitle,
            actions: header_actions,
            ..Header::default()
        })?;

        if scope.actor().kind() == bilibi_tenancy::AccountKind::Staff
            && scope.current_company().is_none()
        {
            let guidance = if can_manage {
                "Your account has no desk yet. Use + Desks above to start working in a company."
            } else {
                "Your account has no desk yet. Ask a tenant administrator to assign you a desk in a company."
            };
            body.push(&render(&Alert {
                id: "tenant-no-desk-notice",
                kind: StatusKind::Info,
                body: Html::text(guidance),
                ..Alert::default()
            })?);
        }
        if let Some((kind, message)) = self.notice.as_ref() {
            body.push(&render(&PanelNotice {
                id: &format!("{ANCHOR}-notice"),
                kind: *kind,
                dismiss_event: "tenant_clear_notice",
                body: Html::text(message),
                ..PanelNotice::default()
            })?);
        }

        // Unified Staff & Desks table.
        let mut card_body = Html::EMPTY;
        if can_read {
            let heading_id = format!("{ANCHOR}-heading");
            card_body.push(&render(&SectionHeading {
                id: &heading_id,
                title: "Staff & Desks",
                count: Some(total as usize),
                description: "Staff members and the operating companies they work in.",
                ..SectionHeading::default()
            })?);
            let filters_id = format!("{ANCHOR}-filters");
            let search_id = format!("{ANCHOR}-search");
            card_body.push(&render(&{
                let mut toolbar = FilterToolbar::new(
                    &filters_id,
                    vec![ToolbarControl::search(
                        &search_id,
                        "search",
                        "Search staff and desks",
                        &self.list.search,
                        "Search by person, email or company…",
                    )],
                );
                toolbar.event = "tenant_filters";
                toolbar
            })?);
            let sole = (manageable.len() == 1).then(|| &manageable[0]);
            let manageable_ids: std::collections::HashSet<i64> =
                manageable.iter().map(|company| company.id).collect();
            let archived_removable: std::collections::HashSet<i64> = if can_manage {
                let client = db.get().await?;
                let mut allowed = std::collections::HashSet::new();
                for cid in entries
                    .iter()
                    .filter(|entry| entry.company_archived)
                    .filter_map(|entry| entry.company)
                {
                    if bilibi_company::authorize_target(&**client, scope, cid, DESK_MANAGE)
                        .await
                        .is_ok()
                    {
                        allowed.insert(cid);
                    }
                }
                allowed
            } else {
                std::collections::HashSet::new()
            };
            let mut rows = Vec::with_capacity(entries.len());
            for entry in &entries {
                let key = entry.key();
                let person = match (entry.person, entry.user) {
                    (Some(pid), _) if can_view_person => {
                        let pid_str = pid.to_string();
                        render(&RecordLink {
                            workspace: self.framed,
                            kind: "core/person",
                            record_id: &pid_str,
                            href: &format!("/contacts/{pid_str}"),
                            class: "font-medium text-ink-strong hover:underline",
                            body: Html::text(&entry.display_name),
                        })?
                    }
                    (_, Some(uid)) => {
                        let uid_str = uid.to_string();
                        render(&RecordLink {
                            workspace: self.framed,
                            kind: "user",
                            record_id: &uid_str,
                            href: &format!("/users/{uid_str}"),
                            class: "font-medium text-ink-strong hover:underline",
                            body: Html::text(&entry.display_name),
                        })?
                    }
                    _ => Html::text(&entry.display_name),
                };
                let company_slot = match (entry.company, entry.company_name.as_deref()) {
                    (Some(company_id), Some(company_name)) => {
                        let company_str = company_id.to_string();
                        render(&RecordLink {
                            workspace: self.framed,
                            kind: "core/company",
                            record_id: &company_str,
                            href: &format!("/companies/{company_str}"),
                            class: "font-medium text-ink-strong hover:underline",
                            body: Html::text(company_name),
                        })?
                    }
                    _ => render(&Badge {
                        kind: BadgeKind::Neutral,
                        dot: false,
                        body: Html::text("No desk"),
                        ..Badge::default()
                    })?,
                };
                let mut row = FlexRow::new(&key)
                    .slot("person", person)
                    .cell("email", Cell::text(&entry.email))
                    .slot("company", company_slot);
                if can_manage {
                    if let Some(company_id) = entry.company {
                        if manageable_ids.contains(&company_id)
                            || archived_removable.contains(&company_id)
                        {
                            row.actions = render(&IconButton {
                                event: "tenant_request_remove",
                                name: "id",
                                value: &key,
                                ..IconButton::delete(&format!(
                                    "Remove {}'s desk",
                                    entry.display_name
                                ))
                            })?;
                        }
                    } else if let Some(user_id) = entry.user {
                        let uid_str = user_id.to_string();
                        let (event_name, title) = match sole {
                            Some(company) if user_id == scope.user() => (
                                ASSIGN_OWN,
                                format!("Add desk for yourself in {}", company.name),
                            ),
                            Some(company) => (
                                "tenant_quick_assign",
                                format!("Add desk for {} in {}", entry.display_name, company.name),
                            ),
                            None => (
                                "tenant_open_assign_for",
                                format!("Add desk for {}", entry.display_name),
                            ),
                        };
                        row.actions = render(&IconButton {
                            id: &format!("{ANCHOR}-give-desk-{user_id}"),
                            event: event_name,
                            name: "id",
                            value: &uid_str,
                            title: &title,
                            class: "ui-named-action",
                            ..IconButton::new("building-office-2", "Add desk")
                        })?;
                    }
                }
                rows.push(row);
            }
            let counts = bilibi_ui::list_state::PageCounts::new(
                self.list.page,
                self.list.page_size,
                total as u64,
            );
            let page_id = format!("{ANCHOR}-pages");
            let mut pagination = Pagination::new(&page_id, counts, &[25, 50, 100, 300]);
            pagination.page_event = "tenant_page";
            pagination.filters_event = "tenant_filters";
            let mut table = FlexTable::new("tenant-desks-table", self.columns.flex_columns(), rows)
                .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
                .pagination(pagination);
            table.actions = can_manage;
            table.framed = false;
            table.caption = "Staff & Desks";
            table.event = "tenant_grid";
            table.zoom = self.columns.zoom;
            table.suggestions = self.columns.flex_suggestions();
            if entries.is_empty() {
                table.empty = Some(TableEmpty::State(if self.list.search.is_empty() {
                    EmptyState::missing(
                        "No desks yet.",
                        if can_manage {
                            "Add desks so staff can work in a company."
                        } else {
                            "Staff and their company desks appear here."
                        },
                    )
                } else {
                    EmptyState::missing(
                        format!("No staff or desks match “{}”.", self.list.search),
                        "Clear the search to see all staff and desks.",
                    )
                }));
            }
            card_body.push(&render(&table)?);
        } else {
            card_body.push(&render(&EmptyState::forbidden("view staff"))?);
        }
        if self.rows_changed {
            self.columns.load(&entries, StaffDeskRow::key);
        }
        self.rows_changed = true;
        body.push(&render(&Card {
            id: "tenant-desks-card",
            role: "region",
            labelledby: &format!("{ANCHOR}-heading"),
            body: card_body,
            ..Card::default()
        })?);

        // Dialogs stay inside ui::page so data-shared-ui protects their controls.
        let dialog = match &self.assign {
            Some(assign) if can_manage => {
                let client = db.get().await?;
                self.assign_dialog(&**client, scope, assign, &manageable)
                    .await?
            }
            _ => match self.pending.as_ref().filter(|_| can_manage) {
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
        body.push(&dialog);

        Ok(LiveBody {
            html: render(&bilibi_ui::Page {
                id: ANCHOR,
                variant: PageVariant::List,
                body,
                ..bilibi_ui::Page::default()
            })?
            .to_string(),
            query: self.list.to_params(),
            rows: entries.len(),
            ..LiveBody::default()
        })
    }

    async fn assign_dialog(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        assign: &Assign,
        manageable: &[bilibi_company::OperatingCompany],
    ) -> Result<Html> {
        let hits = Self::staff_hits(client, scope, &assign.query).await?;
        let target_person = assign.target.as_ref().and_then(|target| target.person);
        let companies: Vec<&bilibi_company::OperatingCompany> = match target_person {
            Some(person) => {
                let assigned: std::collections::HashSet<i64> = client
                    .query(
                        "SELECT company_id FROM user_desks WHERE tenant_id = $1 AND person_id = $2",
                        &[&scope.tenant(), &person],
                    )
                    .await?
                    .into_iter()
                    .map(|row| row.get(0))
                    .collect();
                manageable
                    .iter()
                    .filter(|company| !assigned.contains(&company.id))
                    .collect()
            }
            None => manageable.iter().collect(),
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
        if let Some(target) = &assign.target {
            body.push(&Html::text(&format!(
                "Adding a desk for {} ({}). ",
                target.name, target.email
            )));
            body.push(&render(&Button {
                id: &format!("{ANCHOR}-person-clear"),
                event: "tenant_person_clear",
                button_type: "button",
                body: Html::text("Choose someone else"),
                ..Button::default()
            })?);
        } else {
            let search = Combobox::new(format!("{ANCHOR}-person"), "query")
                .label("Staff member")
                .placeholder("Search staff by name or email…")
                .errors(if assign.staff_missing {
                    vec!["Choose the staff member for the desk.".into()]
                } else {
                    Vec::new()
                })
                .options(
                    hits.iter()
                        .map(|hit| Choice::new(&hit.name, hit.user.to_string()).detail(&hit.email))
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
        }
        let company = Combobox::new(format!("{ANCHOR}-company"), "company_id")
            .label("Company")
            .hint(if companies.is_empty() && assign.target.is_some() {
                "This person already has a desk in every operating company you can manage."
            } else {
                ""
            })
            .placeholder("Choose a company")
            .errors(if assign.company_missing {
                vec!["Choose a company for the desk.".into()]
            } else {
                Vec::new()
            })
            .options(
                companies
                    .iter()
                    .map(|company| {
                        Choice::new(&company.name, company.id.to_string()).detail(&company.code)
                    })
                    .collect(),
            );
        let suggested = match assign.company {
            Some(id) => Some(id),
            None if assign.company_missing => None,
            None => {
                let current = scope
                    .current_company()
                    .map(|id| id.get())
                    .filter(|id| companies.iter().any(|c| c.id == *id));
                match current {
                    Some(id) => Some(id),
                    None => bilibi_company::primary_company(client, scope.tenant())
                        .await?
                        .map(|company| company.id.get())
                        .filter(|id| companies.iter().any(|c| c.id == *id))
                        .or_else(|| (companies.len() == 1).then(|| companies[0].id)),
                }
            }
        };
        let company = match suggested {
            Some(id) => company.value(id.to_string()),
            None => company,
        };
        let company = render(&company)?;
        let is_own_first = match assign.target.as_ref() {
            Some(target) if target.user == scope.user() => match target.person {
                Some(person) => crate::desks::is_own_first(client, scope, person).await?,
                None => scope.current_company().is_none(),
            },
            _ => false,
        };
        let event_name = if is_own_first {
            ASSIGN_OWN
        } else {
            "tenant_assign"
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
            working: "Adding…",
            body: Html::text("Add desks"),
            ..Button::default()
        })?);
        body.push(&render(&Form {
            id: &format!("{ANCHOR}-assign-form"),
            event: event_name,
            body: company,
            actions,
            ..Form::default()
        })?);
        render(&Modal {
            id: &format!("{ANCHOR}-assign-dialog"),
            title: "Add desks",
            description: "A desk lets a staff member work in an operating company.",
            cancel_event: "tenant_close_dialog",
            close_icon: true,
            body,
            ..Modal::default()
        })
    }

    async fn finish_write(
        &mut self,
        written: bilibi_agent_api::Result<()>,
        assigned: bool,
    ) -> Result<()> {
        match written {
            Ok(()) => {
                self.notice = Some((
                    NoticeKind::Success,
                    if assigned {
                        "Desk assigned.".into()
                    } else {
                        "Desk removed.".into()
                    },
                ));
                self.assign = None;
            }
            Err(ContractError::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(error) => {
                let message = refusal(error);
                if let Some(assign) = &mut self.assign {
                    assign.error = Some(message);
                } else {
                    self.notice = Some((NoticeKind::Error, message));
                }
            }
        }
        Ok(())
    }
}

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
                        "tenant_clear_modal_error" => {
                            if let Some(assign) = &mut self.assign {
                                assign.error = None;
                            }
                        }
                        "tenant_open_assign" => {
                            self.assign = Some(Assign {
                                query: String::new(),
                                target: None,
                                company: None,
                                error: None,
                                staff_missing: false,
                                company_missing: false,
                            });
                            self.pending = None;
                            self.notice = None;
                        }
                        "tenant_open_assign_for" => {
                            let user =
                                params::positive_id(value["id"].as_str()).ok_or(Error::Invalid)?;
                            Self::require_manage(request.db, request.scope).await?;
                            let client = request.db.get().await?;
                            let target = Self::staff_target(&**client, request.scope, user)
                                .await?
                                .ok_or(Error::NotFound)?;
                            self.assign = Some(Assign {
                                query: String::new(),
                                target: Some(target),
                                company: None,
                                error: None,
                                staff_missing: false,
                                company_missing: false,
                            });
                            self.pending = None;
                            self.notice = None;
                        }
                        "tenant_person_search" => {
                            if let Some(assign) = &mut self.assign {
                                assign.query = value["query"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .chars()
                                    .take(200)
                                    .collect();
                            }
                        }
                        "tenant_person_pick" => {
                            if let Some(assign) = &mut self.assign {
                                let id = params::positive_id(
                                    value["record"].as_str().or_else(|| value["value"].as_str()),
                                )
                                .ok_or(Error::Invalid)?;
                                Self::require_manage(request.db, request.scope).await?;
                                let client = request.db.get().await?;
                                if let Some(target) =
                                    Self::staff_target(&**client, request.scope, id).await?
                                {
                                    assign.target = Some(target);
                                    assign.error = None;
                                    assign.staff_missing = false;
                                }
                            }
                        }
                        "tenant_person_clear" => {
                            if let Some(assign) = &mut self.assign {
                                assign.target = None;
                            }
                        }
                        "tenant_quick_assign" => {
                            let user =
                                params::positive_id(value["id"].as_str()).ok_or(Error::Invalid)?;
                            Self::require_manage(request.db, request.scope).await?;
                            let companies = {
                                let client = request.db.get().await?;
                                manageable_operating_companies(&**client, request.scope).await?
                            };
                            let [sole] = companies.as_slice() else {
                                return Err(Error::Refused(
                                    "Choose which operating company to assign this desk in.".into(),
                                ));
                            };
                            let call = Call {
                                scope: request.scope,
                                credential: request.credential,
                                service: "core/user.pages",
                                event: key,
                                contract: "core.user.desk.set",
                            };
                            let written = self
                                .pages
                                .contracts
                                .submit(
                                    request.db,
                                    &call,
                                    json!({"company_id": sole.id, "user_id": user, "assigned": true}),
                                )
                                .await
                                .map(|_| ());
                            self.finish_write(written, true).await?;
                        }
                        ASSIGN_OWN => 'own: {
                            let company = match params::positive_id(value["company_id"].as_str()) {
                                Some(company) => {
                                    if let Some(assign) = &mut self.assign {
                                        if assign
                                            .target
                                            .as_ref()
                                            .is_some_and(|t| t.user != request.scope.user())
                                        {
                                            return Err(Error::Invalid);
                                        }
                                        assign.company = Some(company);
                                        assign.company_missing = false;
                                    }
                                    company
                                }
                                None if self.assign.is_none() => {
                                    // 1-click self-assign in a single-operating-company tenant.
                                    let companies = {
                                        let client = request.db.get().await?;
                                        manageable_operating_companies(&**client, request.scope)
                                            .await?
                                    };
                                    match companies.as_slice() {
                                        [sole] => sole.id,
                                        _ => {
                                            return Err(Error::Refused(
                                                "Choose a company for the desk.".into(),
                                            ));
                                        }
                                    }
                                }
                                None => {
                                    if let Some(assign) = &mut self.assign {
                                        assign.company = None;
                                        assign.company_missing = true;
                                    }
                                    break 'own;
                                }
                            };
                            let written = self
                                .pages
                                .users
                                .set_own_desk(
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    company,
                                )
                                .await
                                .map_err(ContractError::Backend);
                            self.finish_write(written, true).await?;
                        }
                        "tenant_assign" => 'assign: {
                            let assign = self.assign.as_mut().ok_or(Error::Invalid)?;
                            // Keep the chosen company before the missing checks: the
                            // accepted form is reset to what the server renders.
                            assign.company = params::positive_id(value["company_id"].as_str());
                            assign.company_missing = assign.company.is_none();
                            assign.staff_missing = assign.target.is_none();
                            let (Some(target), Some(company)) =
                                (assign.target.clone(), assign.company)
                            else {
                                break 'assign;
                            };
                            let payload = match target.person {
                                Some(person) => {
                                    json!({"company_id": company, "person_id": person, "assigned": true})
                                }
                                None => {
                                    json!({"company_id": company, "user_id": target.user, "assigned": true})
                                }
                            };
                            let call = Call {
                                scope: request.scope,
                                credential: request.credential,
                                service: "core/user.pages",
                                event: key,
                                contract: "core.user.desk.set",
                            };
                            let written = self
                                .pages
                                .contracts
                                .submit(request.db, &call, payload)
                                .await
                                .map(|_| ());
                            self.finish_write(written, true).await?;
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
                            self.assign = None;
                        }
                        "tenant_cancel_remove" => self.pending = None,
                        "tenant_confirm_remove" => {
                            let pending = self.pending.take().ok_or(Error::Invalid)?;
                            let call = Call {
                                scope: request.scope,
                                credential: request.credential,
                                service: "core/user.pages",
                                event: key,
                                contract: "core.user.desk.set",
                            };
                            let written = self
                                .pages
                                .contracts
                                .submit(
                                    request.db,
                                    &call,
                                    json!({
                                        "company_id": pending.company,
                                        "person_id": pending.person,
                                        "assigned": false
                                    }),
                                )
                                .await
                                .map(|_| ());
                            self.finish_write(written, false).await?;
                        }
                        "tenant_close_dialog" => self.assign = None,
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
