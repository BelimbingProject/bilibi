//! Company access panels (`user.company-desks` on Company records,
//! `user.person-desks` on Person/User records): every write calls
//! `core.user.desk.set`.
use super::desks_dialog::{add_dialog, resolve_pick, AddDialog, PickedItem, PICKER_LIMIT};
use super::{event, render};
use crate::account_agent::ADD_OWN;
use crate::web::Pages;
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_security::Scope;
use bilibi_tenancy::{OrganisationDirectory, OrganisationSearch};
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    params, status_badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, Cell,
    ColumnsOutcome, ConfirmDialog, EmptyState, FilterToolbar, FlexRow, FlexTable, Html, IconButton,
    IconKind, ListColumns, ListSpec, ListState, NoticeKind, Pagination, PanelNotice, RecordLink,
    SectionHeading, SortDir, TableEmpty, ToolbarControl,
};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock},
};

/// The drop target of the company Access panel: staff dropped on it open the
/// same Add staff review as its button.
pub(crate) const COMPANY_DESKS_TARGET: &str = "user.company_desks";

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        param_prefix: "desks_".into(),
        sortable: BTreeMap::from([
            ("name".into(), SortDir::Asc),
            ("email".into(), SortDir::Asc),
            ("status".into(), SortDir::Asc),
        ]),
        default_sort: Some("name".into()),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("company access list spec")
});

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}"{{ drop }}>{{ notice }}{{ card }}{{ dialog }}</div>"#,
    ext = "html"
)]
struct View<'a> {
    id: &'a str,
    drop: Html,
    notice: Html,
    card: Html,
    dialog: Html,
}

struct PendingRemoval {
    company_id: i64,
    person_id: i64,
    label: String,
}

pub(crate) struct Desks {
    pages: Pages,
    anchor: String,
    id: i64,
    company: bool,
    framed: bool,
    list: ListState,
    columns: ListColumns,
    notice: Option<(NoticeKind, String)>,
    modal_error: Option<String>,
    pending: Option<PendingRemoval>,
    rows_changed: bool,
    adding: bool,
    picker_query: String,
    selected: Vec<PickedItem>,
}

pub(crate) fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

impl Desks {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        let anchor = request.path.get("panel").cloned().ok_or(Error::Invalid)?;
        let table_id = format!("{anchor}-table");
        let company = request.operation == "company_desks";
        let builtins = if company {
            vec![
                BuiltinColumn::new("name", "Name")
                    .sortable("name")
                    .grid_field("persons.name"),
                BuiltinColumn::new("email", "Email").sortable("email"),
                BuiltinColumn::new("verified", "Email verified"),
            ]
        } else {
            vec![
                BuiltinColumn::new("name", "Company")
                    .sortable("name")
                    .grid_field("companies.name"),
                BuiltinColumn::new("code", "Code").grid_field("companies.code"),
                BuiltinColumn::new("status", "Status")
                    .sortable("status")
                    .grid_field("companies.status"),
            ]
        };
        Ok(Self {
            pages,
            anchor,
            id: params::positive_id(request.path.get("id").map(String::as_str))
                .ok_or(Error::Invalid)?,
            company,
            framed: request.framed,
            columns: ListColumns::mount(&table_id, builtins).map_err(|_| Error::Internal)?,
            list: ListState::parse(request.query, SPEC.clone()).map_err(|_| Error::Internal)?,
            notice: None,
            modal_error: None,
            pending: None,
            rows_changed: true,
            adding: false,
            picker_query: String::new(),
            selected: Vec::new(),
        })
    }

    /// The Add dialog's submit: one's own first desk, chosen alone, has its
    /// own event; everything else is the reviewed write.
    async fn add_event(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<&'static str> {
        let person = match self.selected.as_slice() {
            [picked] if self.company => picked.id,
            [_] => self.id,
            _ => return Ok("desk_assign_many"),
        };
        Ok(
            if crate::desks::is_own_first(client, scope, person).await? {
                ADD_OWN
            } else {
                "desk_assign_many"
            },
        )
    }

    /// Staff dropped on a company's Access panel: the same Add staff review
    /// as its button, with them chosen. A drop carries references only, so
    /// every record is re-read and re-checked here under the person's scope.
    async fn receive_drop(&mut self, db: &mut Db, scope: &Scope, text: &str) -> Result<()> {
        if !self.company {
            return Ok(());
        }
        let allowed = {
            let client = db.get().await?;
            bilibi_authz::holds_proof(&**client, scope, crate::DESK_MANAGE).await?
                && bilibi_company::authorize_target(&**client, scope, self.id, crate::DESK_MANAGE)
                    .await
                    .is_ok()
                && bilibi_company::require_writable(&**client, scope, self.id, false)
                    .await
                    .is_ok()
        };
        if !allowed {
            self.notice = Some((
                NoticeKind::Error,
                "You do not have permission to change company access.".into(),
            ));
            return Ok(());
        }
        let dropped = match self
            .pages
            .records
            .receive(db, scope, COMPANY_DESKS_TARGET, text)
            .await?
        {
            Ok(dropped) => dropped,
            Err(refusal) => {
                self.notice = Some((NoticeKind::Error, refusal.message()));
                return Ok(());
            }
        };
        let (picked, refusal) = {
            let client = db.get().await?;
            let mut picked = Vec::new();
            let mut refusal = None;
            for record in dropped {
                let Some(user_id) = record.id.parse::<i64>().ok() else {
                    refusal = Some("That drop did not name a person.".to_owned());
                    continue;
                };
                let Some(row) = client
                    .query_opt(
                        "SELECT u.person_id, i.email FROM users u JOIN user_identities i ON i.id = u.identity_id \
                         WHERE u.tenant_id = $1 AND u.id = $2 AND u.kind = 'staff' AND u.deleted_at IS NULL AND u.person_id IS NOT NULL",
                        &[&scope.tenant(), &user_id],
                    )
                    .await?
                else {
                    refusal = Some("That person has no staff account in this workspace.".to_owned());
                    continue;
                };
                let person_id: i64 = row.get(0);
                let email: String = row.get(1);
                let name = record.label.unwrap_or_else(|| email.clone());
                let already = client
                    .query_opt(
                        "SELECT 1 FROM user_desks WHERE tenant_id = $1 AND company_id = $2 AND person_id = $3",
                        &[&scope.tenant(), &self.id, &person_id],
                    )
                    .await?
                    .is_some();
                if already {
                    refusal = Some(format!("{name} already has access to this company."));
                    continue;
                }
                picked.push(PickedItem {
                    id: person_id,
                    label: name,
                    detail: email,
                });
            }
            (picked, refusal)
        };
        if !picked.is_empty() {
            self.adding = true;
            self.picker_query.clear();
            self.modal_error = None;
            self.notice = None;
            for item in picked {
                if !self.selected.iter().any(|selected| selected.id == item.id) {
                    self.selected.push(item);
                }
            }
        }
        if let Some(message) = refusal {
            self.notice = Some((NoticeKind::Error, message));
        }
        Ok(())
    }

    async fn view(&mut self, db: &Db, scope: &Scope) -> Result<LiveBody> {
        self.pages.require(db, scope, bilibi_company::VIEW).await?;
        if !self.company {
            let person = bilibi_party_ids::PersonId::new(self.id).map_err(|_| Error::Invalid)?;
            match self.pages.users.persons.read(db, scope, person).await {
                Ok(_) => {}
                // The account detail page mounts this panel for holders of
                // `admin.user.view` and `admin.company.view`, who may not hold
                // `core.person.view`. Prove that a live staff account in this
                // tenant is linked to the person before listing their desks.
                Err(Error::Forbidden)
                    if self
                        .pages
                        .allowed(db, scope, crate::contributions::VIEW)
                        .await? =>
                {
                    let client = db.get().await?;
                    let linked = client
                        .query_opt(
                            "SELECT 1 FROM users WHERE tenant_id=$1 AND person_id=$2 AND kind='staff' AND deleted_at IS NULL LIMIT 1",
                            &[&scope.tenant(), &self.id],
                        )
                        .await?
                        .is_some();
                    if !linked {
                        return Err(Error::NotFound);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let client = db.get().await?;
        let can_view_person = self.company
            && bilibi_authz::holds_proof(&**client, scope, bilibi_person::VIEW).await?;
        let can_manage = if !bilibi_authz::holds_proof(&**client, scope, crate::DESK_MANAGE).await?
        {
            false
        } else if self.company {
            bilibi_company::authorize_target(&**client, scope, self.id, crate::DESK_MANAGE)
                .await
                .is_ok()
        } else {
            !bilibi_company::Directory
                .selectable(
                    &**client,
                    scope,
                    crate::DESK_MANAGE,
                    OrganisationSearch::text("").limit(1),
                )
                .await?
                .is_empty()
        };
        let can_add = can_manage
            && (!self.company
                || bilibi_company::require_writable(&**client, scope, self.id, false)
                    .await
                    .is_ok());
        if !can_add {
            self.adding = false;
        }

        self.list.search = self.list.search.trim().chars().take(200).collect();
        let search_pattern =
            (!self.list.search.is_empty()).then(|| format!("%{}%", escape_like(&self.list.search)));
        let desc = self.list.sort_dir == Some(SortDir::Desc);
        let order = if self.company {
            match (self.list.sort_by.as_deref(), desc) {
                (Some("email"), false) => "lower(staff.email) ASC, p.id ASC",
                (Some("email"), true) => "lower(staff.email) DESC, p.id DESC",
                (_, true) => "lower(p.name) DESC, p.id DESC",
                _ => "lower(p.name) ASC, p.id ASC",
            }
        } else {
            match (self.list.sort_by.as_deref(), desc) {
                (Some("status"), false) => "c.status ASC, lower(c.name) ASC, c.id ASC",
                (Some("status"), true) => "c.status DESC, lower(c.name) ASC, c.id ASC",
                (_, true) => "lower(c.name) DESC, c.id DESC",
                _ => "lower(c.name) ASC, c.id ASC",
            }
        };
        let sql = if self.company {
            format!(
                "SELECT p.id, p.name, staff.email, staff.verified, count(*) OVER () AS total, false AS archived, ''::text AS code, 'active'::text AS status \
                 FROM user_desks d \
                 JOIN persons p ON p.tenant_id = d.tenant_id AND p.id = d.person_id \
                 JOIN LATERAL ( \
                     SELECT i.email, (i.email_verified_at IS NOT NULL) AS verified \
                     FROM users u \
                     JOIN user_identities i ON i.id = u.identity_id \
                     WHERE u.tenant_id = p.tenant_id AND u.person_id = p.id AND u.kind = 'staff' AND u.deleted_at IS NULL \
                     ORDER BY u.id LIMIT 1 \
                 ) staff ON true \
                 WHERE d.tenant_id = $1 AND d.company_id = $2 AND p.retired_at IS NULL \
                   AND ($5::text IS NULL OR p.name ILIKE $5 OR staff.email ILIKE $5) \
                 ORDER BY {order} LIMIT $3 OFFSET $4"
            )
        } else {
            format!(
                "SELECT c.id, c.name, ''::text AS email, false AS verified, count(*) OVER () AS total, (c.status = 'archived') AS archived, c.code, c.status \
                 FROM user_desks d \
                 JOIN companies c ON c.tenant_id = d.tenant_id AND c.id = d.company_id \
                 WHERE d.tenant_id = $1 AND d.person_id = $2 AND c.deleted_at IS NULL \
                   AND ($5::text IS NULL OR c.name ILIKE $5 OR c.code ILIKE $5 OR c.legal_name ILIKE $5) \
                 ORDER BY {order} LIMIT $3 OFFSET $4"
            )
        };
        let limit = self.list.page_size as i64;
        let offset = self.list.offset() as i64;
        let mut entries = client
            .query(
                &sql,
                &[&scope.tenant(), &self.id, &limit, &offset, &search_pattern],
            )
            .await?;
        if entries.is_empty() && self.list.page > 1 {
            self.list.page = 1;
            entries = client
                .query(
                    &sql,
                    &[&scope.tenant(), &self.id, &limit, &0_i64, &search_pattern],
                )
                .await?;
        }
        let total = entries.first().map_or(0, |row| row.get::<_, i64>("total")) as u64;
        let manageable_company_ids: HashSet<i64> = if self.company || !can_manage {
            HashSet::new()
        } else {
            let listed = entries
                .iter()
                .filter_map(|row| OrganisationId::new(row.get(0)).ok())
                .collect::<Vec<_>>();
            bilibi_company::Directory
                .selectable(
                    &**client,
                    scope,
                    crate::DESK_MANAGE,
                    OrganisationSearch::among(&listed),
                )
                .await?
                .into_iter()
                .map(|company| company.id.get())
                .collect()
        };
        let counts =
            bilibi_ui::list_state::PageCounts::new(self.list.page, self.list.page_size, total);
        if self.rows_changed {
            self.columns
                .load(&entries, |row| row.get::<_, i64>(0).to_string());
        }
        self.rows_changed = true;

        let mut rows = Vec::with_capacity(entries.len());
        for row in &entries {
            let id: i64 = row.get(0);
            let id_str = id.to_string();
            let name: String = row.get(1);
            let archived: bool = row.get("archived");
            let mut item = if self.company {
                let email: String = row.get("email");
                let verified: bool = row.get("verified");
                let name_cell = if can_view_person {
                    let href = format!("/contacts/{id}");
                    render(&RecordLink {
                        workspace: self.framed,
                        kind: "core/person",
                        record_id: &id_str,
                        href: &href,
                        class: "font-medium text-ink-strong hover:underline",
                        body: Html::text(&name),
                    })?
                } else {
                    Html::text(&name)
                };
                FlexRow::new(&id_str)
                    .slot("name", name_cell)
                    .cell("email", Cell::text(&email))
                    .slot(
                        "verified",
                        status_badge(
                            if verified {
                                BadgeKind::Success
                            } else {
                                BadgeKind::Warning
                            },
                            if verified { "verified" } else { "unverified" },
                        ),
                    )
            } else {
                let code: String = row.get("code");
                let status: String = row.get("status");
                let kind = match status.as_str() {
                    "active" => BadgeKind::Success,
                    "pending" => BadgeKind::Warning,
                    "suspended" => BadgeKind::Danger,
                    _ => BadgeKind::Neutral,
                };
                let href = format!("/companies/{id}");
                FlexRow::new(&id_str)
                    .slot(
                        "name",
                        render(&RecordLink {
                            workspace: self.framed,
                            kind: "core/company",
                            record_id: &id_str,
                            href: &href,
                            class: "font-medium text-ink-strong hover:underline",
                            body: Html::text(&name),
                        })?,
                    )
                    .cell("code", Cell::text(&code))
                    .slot("status", status_badge(kind, &status))
            };
            let removable = self.company
                || manageable_company_ids.contains(&id)
                || (archived
                    && bilibi_company::authorize_target(&**client, scope, id, crate::DESK_MANAGE)
                        .await
                        .is_ok());
            if can_manage && removable {
                let remove_label = if self.company {
                    format!("Remove {name}")
                } else {
                    format!("Remove access to {name}")
                };
                item.actions = render(&IconButton {
                    kind: IconKind::Danger,
                    event: "desk_remove",
                    name: "id",
                    value: &id_str,
                    ..IconButton::new("trash", &remove_label)
                })?;
            }
            rows.push(item);
        }

        let heading_id = format!("{}-heading", self.anchor);
        let mut card_body = render(&SectionHeading {
            id: &heading_id,
            title: if self.company {
                "Staff"
            } else {
                "Company access"
            },
            count: Some(total as usize),
            description: if self.company {
                "Staff who can work in this company."
            } else {
                "Companies this person can work in."
            },
            actions: if can_add {
                render(&Button {
                    id: &format!("{}-open-add", self.anchor),
                    event: "desk_open_add",
                    button_type: "button",
                    variant: ButtonVariant::Primary,
                    body: Html::text(if self.company {
                        "Add staff"
                    } else {
                        "Add companies"
                    }),
                    ..Button::default()
                })?
            } else {
                Html::EMPTY
            },
            ..SectionHeading::default()
        })?;

        let filters_id = format!("{}-filters", self.anchor);
        let search_id = format!("{}-search", self.anchor);
        let mut toolbar = FilterToolbar::new(
            &filters_id,
            vec![ToolbarControl::search(
                &search_id,
                "search",
                if self.company {
                    "Search staff"
                } else {
                    "Search companies"
                },
                &self.list.search,
                if self.company {
                    "Search by name or email…"
                } else {
                    "Search by company name or code…"
                },
            )],
        );
        toolbar.event = "desk_filters";
        toolbar.target = &self.anchor;
        if total > 0 || !self.list.search.is_empty() {
            card_body.push(&render(&toolbar)?);
        }

        let table_id = format!("{}-table", self.anchor);
        let mut table = FlexTable::new(&table_id, self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .counts(counts);
        if entries.is_empty() {
            let state = if !self.list.search.is_empty() {
                EmptyState::missing(
                    if self.company {
                        format!("No staff match “{}”.", self.list.search)
                    } else {
                        format!("No companies match “{}”.", self.list.search)
                    },
                    "Clear the search to see all current access.",
                )
                .action(render(&Button {
                    id: &format!("{}-clear-search", self.anchor),
                    event: "desk_clear_search",
                    button_type: "button",
                    body: Html::text("Clear search"),
                    ..Button::default()
                })?)
            } else if self.company {
                EmptyState::missing(
                    "No one has company access yet.",
                    if can_add {
                        "Add staff so they can choose this company and work here."
                    } else {
                        "Staff granted access to this company appear here."
                    },
                )
            } else {
                EmptyState::missing(
                    "No company access assigned.",
                    if can_add {
                        "Add companies so this person can choose them and work there."
                    } else {
                        "Companies this person can work in appear here."
                    },
                )
            };
            table.empty = Some(TableEmpty::State(state));
        }
        table.actions = can_manage;
        table.framed = false;
        table.caption = if self.company {
            "Staff"
        } else {
            "Company access"
        };
        table.target = &self.anchor;
        table.event = "desk_grid";
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        card_body.push(&render(&table)?);

        if total > 0 {
            let page_id = format!("{}-pages", self.anchor);
            let mut pagination = Pagination::new(&page_id, counts, &[25, 50, 100, 300]);
            pagination.page_event = "desk_page";
            pagination.filters_event = "desk_filters";
            pagination.target = &self.anchor;
            card_body.push(&render(&pagination)?);
        }

        let card = render(&Card {
            id: &format!("{}-card", self.anchor),
            role: "region",
            labelledby: &heading_id,
            body: card_body,
            ..Card::default()
        })?;
        let notice = self
            .notice
            .as_ref()
            .map(|(kind, message)| {
                render(&PanelNotice {
                    id: &format!("{}-notice", self.anchor),
                    kind: *kind,
                    dismiss_event: "desk_clear_notice",
                    class: "mb-2",
                    body: Html::text(message),
                })
            })
            .transpose()?
            .unwrap_or(Html::EMPTY);
        let dialog = if self.adding && can_add {
            add_dialog(
                &**client,
                scope,
                AddDialog {
                    anchor: &self.anchor,
                    company: self.company,
                    host_id: self.id,
                    picker_query: &self.picker_query,
                    selected: &self.selected,
                    modal_error: self.modal_error.as_deref(),
                    event: self.add_event(&**client, scope).await?,
                },
            )
            .await?
        } else if let Some(pending) = &self.pending {
            let consequence = if self.company {
                format!("Remove {}’s access to this company?", pending.label)
            } else {
                format!("Remove access to {}?", pending.label)
            };
            render(&(ConfirmDialog{ id: &format!("{}-remove", self.anchor),
                consequence: &consequence,
                detail: "They will no longer be able to choose that company, and any active session in it signs out immediately.",
                confirm: "Remove access",
                working: "Removing…",
                confirm_event: "desk_confirm_remove",
                cancel_event: "desk_cancel_remove",
            }.destructive()))?
        } else {
            Html::EMPTY
        };
        let drop = self
            .pages
            .records
            .drop_target(COMPANY_DESKS_TARGET)
            .filter(|_| self.company && can_add)
            .map(|target| target.zone().attributes())
            .unwrap_or_default();
        Ok(LiveBody {
            html: render(&View {
                id: &self.anchor,
                drop,
                notice,
                card,
                dialog,
            })?
            .to_string(),
            query: self.list.to_params(),
            rows: entries.len(),
            ..LiveBody::default()
        })
    }
}

impl LiveState<Scope, Error> for Desks {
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
                        "desk_grid" => match self.columns.handle(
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
                        "desk_filters" => self.list.apply_filters(
                            &params::form_values_checked(
                                value,
                                bilibi_ui::list_state::FILTERS_FORM,
                                params::FIELD_LIMIT,
                            )
                            .map_err(Error::refused)?,
                        ),
                        "desk_clear_search" => {
                            self.list
                                .apply_filters(&HashMap::from([("search".into(), "".into())]));
                        }
                        "desk_clear_notice" => self.notice = None,
                        bilibi_records::DROP_EVENT => {
                            let records = value["records"].as_str().unwrap_or_default();
                            self.receive_drop(request.db, request.scope, records)
                                .await?;
                        }
                        "desk_clear_modal_error" => self.modal_error = None,
                        "desk_page" => self.list.put_page(value["page"].as_str()),
                        "desk_open_add" => {
                            self.adding = true;
                            self.picker_query.clear();
                            self.selected.clear();
                            self.modal_error = None;
                            self.notice = None;
                        }
                        "desk_close_add" => {
                            self.adding = false;
                            self.picker_query.clear();
                            self.selected.clear();
                            self.modal_error = None;
                        }
                        "desk_picker_search" => {
                            self.picker_query = value["query"]
                                .as_str()
                                .unwrap_or_default()
                                .chars()
                                .take(200)
                                .collect();
                        }
                        "desk_picker_pick" => {
                            let target_id = params::positive_id(
                                value["record"].as_str().or_else(|| value["value"].as_str()),
                            )
                            .ok_or(Error::Invalid)?;
                            if let Some(pos) =
                                self.selected.iter().position(|item| item.id == target_id)
                            {
                                self.selected.remove(pos);
                            } else if self.selected.len() < PICKER_LIMIT {
                                let client = request.db.get().await?;
                                if let Some(picked) =
                                    resolve_pick(&**client, request.scope, self.company, target_id)
                                        .await?
                                {
                                    self.selected.push(picked);
                                    self.modal_error = None;
                                }
                            }
                        }
                        "desk_picker_remove" => {
                            let target_id = params::positive_id(
                                value["option"].as_str().or_else(|| value["value"].as_str()),
                            )
                            .ok_or(Error::Invalid)?;
                            self.selected.retain(|item| item.id != target_id);
                        }
                        "desk_assign_many" | ADD_OWN => {
                            let mut ids: Vec<i64> =
                                self.selected.iter().map(|item| item.id).collect();
                            if let Some(posted) = value["selected_ids[]"].as_array() {
                                for raw in posted
                                    .iter()
                                    .filter_map(|v| v.as_str())
                                    .filter(|v| !v.is_empty())
                                {
                                    ids.push(params::positive_id(Some(raw)).ok_or(Error::Invalid)?);
                                }
                            }
                            ids.sort_unstable();
                            ids.dedup();
                            if ids.is_empty() {
                                self.modal_error = Some(if self.company {
                                    "Select at least one person.".into()
                                } else {
                                    "Select at least one company.".into()
                                });
                            } else {
                                let call = bilibi_agent_api::page::Call {
                                    scope: request.scope,
                                    credential: request.credential,
                                    service: "core/user.pages",
                                    event: key,
                                    contract: "core.user.desk.set",
                                };
                                let pairs: Vec<(i64, i64)> = ids
                                    .iter()
                                    .map(|target| {
                                        if self.company {
                                            (self.id, *target)
                                        } else {
                                            (*target, self.id)
                                        }
                                    })
                                    .collect();
                                let mut own_first = false;
                                {
                                    let client = request.db.get().await?;
                                    for &(_, person) in &pairs {
                                        own_first |= crate::desks::is_own_first(
                                            &**client,
                                            request.scope,
                                            person,
                                        )
                                        .await?;
                                    }
                                }
                                let written = if key == ADD_OWN {
                                    // The self path takes no Person, so it
                                    // answers only one's own, chosen alone.
                                    match pairs.as_slice() {
                                        &[(company, person)]
                                            if request
                                                .scope
                                                .actor()
                                                .person()
                                                .map(|own| own.get())
                                                == Some(person) =>
                                        {
                                            self.pages
                                                .users
                                                .set_own_desk(
                                                    request.db,
                                                    request.scope,
                                                    request.credential,
                                                    company,
                                                )
                                                .await
                                                .map_err(bilibi_agent_api::Error::Backend)
                                        }
                                        _ => return Err(Error::Invalid),
                                    }
                                } else if own_first {
                                    // The reviewed write cannot include it, and
                                    // the others would follow under a stale identity.
                                    Err(bilibi_agent_api::Error::Backend(Error::Refused(
                                        "Add your own first desk by itself, then add the rest."
                                            .into(),
                                    )))
                                } else {
                                    let inputs = pairs
                                        .iter()
                                        .map(|(company, person)| {
                                            json!({"company_id": company, "person_id": person, "assigned": true})
                                        })
                                        .collect();
                                    self.pages
                                        .contracts
                                        .submit_many(request.db, &call, inputs)
                                        .await
                                        .map(|_| ())
                                };
                                match written {
                                    Ok(_) => {
                                        let count = ids.len();
                                        self.adding = false;
                                        self.picker_query.clear();
                                        self.selected.clear();
                                        self.modal_error = None;
                                        self.notice = Some((
                                            NoticeKind::Success,
                                            if self.company {
                                                if count == 1 {
                                                    "Company access granted.".into()
                                                } else {
                                                    format!(
                                                        "Company access granted to {count} staff."
                                                    )
                                                }
                                            } else if count == 1 {
                                                "Company access granted.".into()
                                            } else {
                                                format!("Access granted to {count} companies.")
                                            },
                                        ));
                                    }
                                    Err(bilibi_agent_api::Error::Backend(
                                        error
                                        @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                                    )) => return Err(error),
                                    Err(error) => self.modal_error = Some(error.to_string()),
                                }
                            }
                        }
                        "desk_cancel_remove" => self.pending = None,
                        "desk_remove" => {
                            let target_id =
                                params::positive_id(value["id"].as_str()).ok_or(Error::Invalid)?;
                            let client = request.db.get().await?;
                            let label = if self.company {
                                client
                                    .query_opt(
                                        "SELECT name FROM persons WHERE tenant_id = $1 AND id = $2",
                                        &[&request.scope.tenant(), &target_id],
                                    )
                                    .await?
                                    .map(|row| row.get::<_, String>(0))
                                    .unwrap_or_else(|| "this person".into())
                            } else {
                                client
                                    .query_opt(
                                        "SELECT name FROM companies WHERE tenant_id = $1 AND id = $2 AND deleted_at IS NULL",
                                        &[&request.scope.tenant(), &target_id],
                                    )
                                    .await?
                                    .map(|row| row.get::<_, String>(0))
                                    .unwrap_or_else(|| "this company".into())
                            };
                            let (company_id, person_id) = if self.company {
                                (self.id, target_id)
                            } else {
                                (target_id, self.id)
                            };
                            self.pending = Some(PendingRemoval {
                                company_id,
                                person_id,
                                label,
                            });
                        }
                        "desk_confirm_remove" => {
                            let pending = self.pending.take().ok_or(Error::Invalid)?;
                            let call = bilibi_agent_api::page::Call {
                                scope: request.scope,
                                credential: request.credential,
                                service: "core/user.pages",
                                event: key,
                                contract: "core.user.desk.set",
                            };
                            match self
                                .pages
                                .contracts
                                .submit(
                                    request.db,
                                    &call,
                                    json!({
                                        "company_id": pending.company_id,
                                        "person_id": pending.person_id,
                                        "assigned": false,
                                    }),
                                )
                                .await
                            {
                                Ok(_) => {
                                    self.notice = Some((
                                        NoticeKind::Success,
                                        "Company access removed.".into(),
                                    ))
                                }
                                Err(bilibi_agent_api::Error::Backend(
                                    error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                                )) => return Err(error),
                                Err(error) => {
                                    self.notice = Some((NoticeKind::Error, error.to_string()))
                                }
                            }
                        }
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
