//! Desks panels (`user.company-desks` on Company records,
//! `user.user-desks` on User records): every write calls
//! `core.user.desk.set`.
use super::desks_all::{
    confirm_all_desks_off, empty_desks_state, load_user_all_desks, query_desks_page,
    render_all_desks_row, render_company_user_name, render_confirm_off_dialog, submit_all_desks,
};
use super::desks_dialog::{
    add_dialog, resolve_dropped_staff, resolve_pick, write_refusal, AddDialog, PickedItem,
    PICKER_LIMIT,
};
use super::{event, render};
use crate::web::Pages;
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_party_ids::OrganisationId;
use bilibi_security::Scope;
use bilibi_tenancy::{OrganisationDirectory, OrganisationSearch};
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    params, status_badge, BadgeKind, BuiltinColumn, Card, Cell, ColumnsOutcome, ConfirmDialog,
    CreateButton, FilterToolbar, FlexRow, FlexTable, Html, IconButton, ListColumns, ListSpec,
    ListState, NoticeKind, Pagination, PanelNotice, RecordLink, SectionHeading, SortDir,
    TableEmpty, ToolbarControl,
};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "core/user",
    static USERS = bilibi_table_columns::TableColumns::new("users")
        .viewed_by(&[crate::contributions::VIEW, crate::contributions::LIST]);
    static COMPANIES = bilibi_table_columns::TableColumns::new("companies")
        .viewed_by(&[bilibi_company::VIEW, bilibi_company::LIST]);
}

/// The drop target of the company Desks panel: staff dropped on it open the
/// same Add desks review as its button.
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
    .expect("desks list spec")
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
    user_id: i64,
    label: String,
}

pub(crate) struct Desks {
    pages: Pages,
    anchor: String,
    id: i64,
    company: bool,
    framed: bool,
    list: ListState,
    columns: KeptColumns,
    repair: Option<crate::missing_desks::Repairs>,
    notice: Option<(NoticeKind, String)>,
    modal_error: Option<String>,
    pending: Option<PendingRemoval>,
    pending_all_off: bool,
    rows_changed: bool,
    adding: bool,
    picker_query: String,
    selected: Vec<PickedItem>,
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
                    .grid_field("users.name"),
                BuiltinColumn::new("email", "Email")
                    .sortable("email")
                    .grid_field("users.email"),
                BuiltinColumn::new("verified", "Email verified")
                    .grid_field("users.email_verified_at"),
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
        // columns: COMPANIES, USERS
        let columns = KeptColumns::later(
            pages.views.clone(),
            if company {
                "core-user-company-desks"
            } else {
                "core-user-desks"
            },
            ListColumns::mount(&table_id, builtins).map_err(|_| Error::Internal)?,
            &Default::default(),
        );
        Ok(Self {
            pages,
            anchor,
            id: params::positive_id(request.path.get("id").map(String::as_str))
                .ok_or(Error::Invalid)?,
            company,
            framed: request.framed,
            columns,
            list: ListState::parse(request.query, SPEC.clone()).map_err(|_| Error::Internal)?,
            repair: None,
            notice: None,
            modal_error: None,
            pending: None,
            pending_all_off: false,
            rows_changed: true,
            adding: false,
            picker_query: String::new(),
            selected: Vec::new(),
        })
    }

    /// Staff dropped on a company's Desks panel: the same Add desks review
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
            self.notice = Some((NoticeKind::Error, bilibi_ui::forbidden("change desks")));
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
                match resolve_dropped_staff(
                    &**client,
                    scope,
                    self.id,
                    user_id,
                    record.label.as_deref(),
                )
                .await?
                {
                    Ok(item) => picked.push(item),
                    Err(message) => refusal = Some(message),
                }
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

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        self.pages.require(db, scope, bilibi_company::VIEW).await?;
        if !self.company {
            self.pages
                .require(db, scope, crate::contributions::VIEW)
                .await?;
        }
        let client = db.get().await?;
        let can_view_user = self.company
            && bilibi_authz::holds_proof(&**client, scope, crate::contributions::VIEW).await?;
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
        let desc = self.list.sort_dir == Some(SortDir::Desc);
        let order = if self.company {
            match (self.list.sort_by.as_deref(), desc) {
                (Some("email"), false) => "lower(email) ASC, id ASC",
                (Some("email"), true) => "lower(email) DESC, id DESC",
                (_, true) => "lower(name) DESC, id DESC",
                _ => "lower(name) ASC, id ASC",
            }
        } else {
            match (self.list.sort_by.as_deref(), desc) {
                (Some("status"), false) => "c.status ASC, lower(c.name) ASC, c.id ASC",
                (Some("status"), true) => "c.status DESC, lower(c.name) ASC, c.id ASC",
                (_, true) => "lower(c.name) DESC, c.id DESC",
                _ => "lower(c.name) ASC, c.id ASC",
            }
        };
        // Read the rows, grant and repair eligibility from the same snapshot.
        let tx = db
            .get_mut_to_read()
            .await?
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let user_all = if self.company {
            None
        } else {
            Some(load_user_all_desks(&*tx, scope, self.id).await?)
        };
        let all_desks = user_all.as_ref().is_some_and(|user| user.all_desks);
        let entries = query_desks_page(
            &*tx,
            scope,
            self.company,
            self.id,
            order,
            &mut self.list,
            can_view_user,
        )
        .await?;
        let total = entries.first().map_or(0, |row| row.get::<_, i64>("total")) as u64;
        self.repair = if !self.company
            && !all_desks
            && total == 0
            && self.list.search.is_empty()
            && can_manage
        {
            crate::missing_desks::for_user(&*tx, scope, self.id).await?
        } else {
            None
        };
        tx.commit().await?;
        let client = db.get().await?;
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
                let email: Option<String> = row.get("email");
                let verified: Option<bool> = row.get("verified");
                let name_cell = if can_view_user {
                    let href = format!("/users/{id}");
                    render(&RecordLink {
                        workspace: self.framed,
                        kind: "core/user",
                        record_id: &id_str,
                        href: &href,
                        class: "font-medium text-ink-strong hover:underline",
                        body: Html::text(&name),
                    })?
                } else {
                    Html::text(&name)
                };
                let name_cell = render_company_user_name(name_cell, row.get("all_desks"))?;
                FlexRow::new(&id_str)
                    .slot("name", name_cell)
                    .cell("email", Cell::text(email.as_deref().unwrap_or_default()))
                    .slot(
                        "verified",
                        verified.map_or_else(Html::default, |verified| {
                            status_badge(
                                if verified {
                                    BadgeKind::Success
                                } else {
                                    BadgeKind::Warning
                                },
                                if verified { "verified" } else { "unverified" },
                            )
                        }),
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
            let removable = if self.company {
                row.get::<_, bool>("has_explicit")
            } else {
                manageable_company_ids.contains(&id)
                    || (archived
                        && bilibi_company::authorize_target(
                            &**client,
                            scope,
                            id,
                            crate::DESK_MANAGE,
                        )
                        .await
                        .is_ok())
            };
            if can_manage && removable {
                let remove_label = if self.company {
                    format!("Remove {name}'s desk")
                } else {
                    format!("Remove desk at {name}")
                };
                item.actions = render(&IconButton {
                    event: "desk_remove",
                    data_role: "write",
                    name: "id",
                    value: &id_str,
                    ..IconButton::delete(&remove_label)
                })?;
            }
            rows.push(item);
        }

        let heading_id = format!("{}-heading", self.anchor);
        let mut card_body = render(&SectionHeading {
            id: &heading_id,
            title: "Desks",
            count: (!all_desks).then_some(total as usize),
            description: if self.company {
                "Who can access this company?"
            } else {
                "Which companies can this person access?"
            },
            actions: if can_add {
                render(&CreateButton {
                    id: &format!("{}-open-add", self.anchor),
                    noun: "Desks",
                    event: "desk_open_add",
                    button_type: "button",
                    ..CreateButton::default()
                })?
            } else {
                Html::EMPTY
            },
            ..SectionHeading::default()
        })?;
        if let Some(state) = &user_all {
            card_body.push(&render_all_desks_row(&self.anchor, state)?);
        }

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
        let page_id = format!("{}-pages", self.anchor);
        let mut pagination = Pagination::new(&page_id, counts, &[25, 50, 100, 300]);
        pagination.page_event = "desk_page";
        pagination.filters_event = "desk_filters";
        pagination.target = &self.anchor;
        let table = if self.company { &USERS } else { &COMPANIES };
        let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
        table.load(db, scope, &mut self.columns, ids).await?;
        let client = db.get().await?;
        let mut table = FlexTable::new(&table_id, self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .pagination(pagination);
        if entries.is_empty() {
            let state = empty_desks_state(
                &self.anchor,
                &self.list.search,
                self.company,
                can_add,
                all_desks,
            )?;
            table.empty = Some(TableEmpty::State(state));
        }
        table.actions = can_manage;
        table.framed = false;
        table.caption = "Desks";
        table.target = &self.anchor;
        table.event = "desk_grid";
        self.columns.apply_to(&mut table);
        if let Some(repair) = &self.repair {
            card_body.push(&repair.detail(self.id)?);
        } else {
            card_body.push(&render(&table)?);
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
                    event: "desk_assign_many",
                },
            )
            .await?
        } else if let Some(pending) = &self.pending {
            let consequence = if self.company {
                format!("Remove {}’s desk?", pending.label)
            } else {
                format!("Remove desk at {}?", pending.label)
            };
            render(
                &(ConfirmDialog {
                    id: &format!("{}-remove", self.anchor),
                    consequence: &consequence,
                    detail: "They are signed out of that company and cannot choose it again.",
                    confirm: "Remove desk",
                    working: "Removing…",
                    confirm_event: "desk_confirm_remove",
                    cancel_event: "desk_cancel_remove",
                }
                .destructive()),
            )?
        } else if self.pending_all_off {
            render_confirm_off_dialog(&self.anchor)?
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
                        "repair_desk" => {
                            let call = bilibi_agent_api::page::Call {
                                scope: request.scope,
                                credential: request.credential,
                                service: "core/user.pages",
                                event: key,
                                contract: "core.user.desk.set",
                            };
                            let key = value["key"].as_str().ok_or(Error::Invalid)?;
                            let Some(repair) = &self.repair else {
                                self.notice = Some((
                                    NoticeKind::Error,
                                    "Check the updated desks before trying again.".into(),
                                ));
                                return self.view(request.db, request.scope).await;
                            };
                            self.notice = Some(
                                match repair
                                    .submit(request.db, &self.pages.contracts, &call, key)
                                    .await
                                {
                                    Ok((message, true)) => {
                                        return Ok(LiveBody {
                                            redirect: Some(format!("/users/{}", self.id)),
                                            flash: Some((bilibi_ui::StatusKind::Success, message)),
                                            ..LiveBody::default()
                                        });
                                    }
                                    Ok((message, false)) => (NoticeKind::Success, message),
                                    Err(bilibi_agent_api::Error::Backend(
                                        error
                                        @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                                    )) => return Err(error),
                                    Err(error) => (NoticeKind::Error, write_refusal(error)),
                                },
                            );
                        }
                        "desk_grid" => match self
                            .columns
                            .handle(
                                request.db,
                                request.scope,
                                &params::string_values_checked(value, params::FIELD_LIMIT)
                                    .map_err(Error::refused)?,
                            )
                            .await
                        {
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
                        "desk_assign_many" => {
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
                                // One's own first desk changes who the write
                                // runs as, so it cannot share a plan.
                                let mut own_first = false;
                                if ids.len() > 1 {
                                    let client = request.db.get().await?;
                                    if self.company {
                                        for &user_id in &ids {
                                            own_first |= crate::desks::is_own_first(
                                                &**client,
                                                request.scope,
                                                user_id,
                                            )
                                            .await?;
                                        }
                                    } else {
                                        own_first = crate::desks::is_own_first(
                                            &**client,
                                            request.scope,
                                            self.id,
                                        )
                                        .await?;
                                    }
                                }
                                let written = if own_first {
                                    Err(bilibi_agent_api::Error::Backend(Error::Refused(
                                        "Add your own first desk by itself, then add the rest."
                                            .into(),
                                    )))
                                } else {
                                    let inputs = ids
                                        .iter()
                                        .map(|&target| {
                                            if self.company {
                                                json!({"company_id": self.id, "user_id": target, "assigned": true})
                                            } else {
                                                json!({"company_id": target, "user_id": self.id, "assigned": true})
                                            }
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
                                            if count == 1 {
                                                "Desk assigned.".into()
                                            } else {
                                                format!("{count} desks assigned.")
                                            },
                                        ));
                                    }
                                    Err(bilibi_agent_api::Error::Backend(
                                        error
                                        @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                                    )) => return Err(error),
                                    Err(error) => self.modal_error = Some(write_refusal(error)),
                                }
                            }
                        }
                        "desk_all_on" if !self.company => {
                            self.notice = Some(
                                submit_all_desks(
                                    &self.pages,
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    key,
                                    self.id,
                                    true,
                                )
                                .await?,
                            );
                        }
                        "desk_all_cancel_off" if !self.company => self.pending_all_off = false,
                        "desk_all_off" | "desk_all_confirm_off" if !self.company => {
                            self.pending_all_off = if key == "desk_all_off" {
                                let client = request.db.get().await?;
                                confirm_all_desks_off(&**client, request.scope, self.id).await?
                            } else {
                                false
                            };
                            if !self.pending_all_off {
                                self.notice = Some(
                                    submit_all_desks(
                                        &self.pages,
                                        request.db,
                                        request.scope,
                                        request.credential,
                                        key,
                                        self.id,
                                        false,
                                    )
                                    .await?,
                                );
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
                                        "SELECT name FROM users WHERE tenant_id = $1 AND id = $2 AND kind = 'staff' AND deleted_at IS NULL",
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
                            let (company_id, user_id) = if self.company {
                                (self.id, target_id)
                            } else {
                                (target_id, self.id)
                            };
                            self.pending = Some(PendingRemoval {
                                company_id,
                                user_id,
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
                                        "user_id": pending.user_id,
                                        "assigned": false,
                                    }),
                                )
                                .await
                            {
                                Ok(_) => {
                                    self.notice =
                                        Some((NoticeKind::Success, "Desk removed.".into()))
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
