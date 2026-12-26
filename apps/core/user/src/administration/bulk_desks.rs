//! Bulk `Add desks` modal and flash state for `/users`
//! (`core/user.administration-pages`). Every write runs through
//! `core.user.desk.set`, which checks authorization and provisions a fresh
//! Person for unlinked staff inside the same audited transaction.
use super::SERVICE;
use crate::{
    contributions::DESK_MANAGE, desk_list::ACCOUNTS, desks::manageable_operating_companies,
    panels::escape_like,
};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_company::OperatingCompany;
use bilibi_database::{Db, Error, Result};
use bilibi_security::Scope;
use bilibi_ui::{
    params, Attrs, Button, ButtonVariant, Choice, Combobox, FlashMap, Form, Html, Modal,
    MultiSelect, NoticeKind, PanelNotice, StatusKind,
};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

const PICKER_LIMIT: usize = 50;

/// The page's one flash message, by kind.
#[derive(Default)]
pub(super) struct Flash(pub(super) Option<(StatusKind, String)>);
impl Flash {
    pub(super) fn success(&mut self, message: String) {
        self.0 = Some((StatusKind::Success, message));
    }
    pub(super) fn error(&mut self, message: impl Into<String>) {
        self.0 = Some((StatusKind::Error, message.into()));
    }
    pub(super) fn dismiss(&mut self, key: Option<&str>) {
        if self
            .0
            .as_ref()
            .is_some_and(|(kind, _)| Some(kind.name()) == key)
        {
            self.0 = None;
        }
    }
    pub(super) fn map(&self) -> FlashMap<'_> {
        let mut flash = FlashMap::default();
        if let Some((kind, message)) = &self.0 {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        flash
    }
}

#[derive(Clone)]
struct PickedStaff {
    id: i64,
    label: String,
    detail: String,
}

#[derive(Default)]
pub(super) struct BulkDesksModal {
    company: Option<i64>,
    company_missing: bool,
    staff_missing: bool,
    query: String,
    selected: Vec<PickedStaff>,
    error: Option<String>,
}

pub(super) struct DeskAccess {
    pub manageable: Vec<OperatingCompany>,
    pub multi_company: bool,
}

fn render(template: &impl Template) -> Result<Html> {
    Html::render(template).map_err(|_| Error::Internal)
}

pub(super) async fn load_access(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    allowed: bool,
) -> Result<DeskAccess> {
    if !allowed {
        return Ok(DeskAccess {
            manageable: Vec::new(),
            multi_company: false,
        });
    }
    let manageable = manageable_operating_companies(client, scope).await?;
    if manageable.is_empty() {
        return Ok(DeskAccess {
            manageable,
            multi_company: false,
        });
    }
    let writable = bilibi_company::writable_operating_companies(client, scope).await?;
    Ok(DeskAccess {
        manageable,
        multi_company: writable.len() > 1,
    })
}

pub(super) fn header_button() -> Result<Html> {
    render(&Button {
        id: "users-open-add-desks",
        event: "open_add_desks",
        button_type: "button",
        body: Html::text("Add desks"),
        ..Button::default()
    })
}

async fn suggested_company(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    manageable: &[OperatingCompany],
) -> Result<Option<i64>> {
    let current = scope
        .current_company()
        .map(|id| id.get())
        .filter(|id| manageable.iter().any(|c| c.id == *id));
    if current.is_some() {
        return Ok(current);
    }
    Ok(bilibi_company::primary_company(client, scope.tenant())
        .await?
        .map(|company| company.id.get())
        .filter(|id| manageable.iter().any(|c| c.id == *id))
        .or_else(|| manageable.first().map(|company| company.id)))
}

async fn search_staff(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: Option<i64>,
    query: &str,
) -> Result<Vec<PickedStaff>> {
    let trimmed = query.trim();
    let pattern = (!trimmed.is_empty()).then(|| format!("%{}%", escape_like(trimmed)));
    let limit = PICKER_LIMIT as i64;
    let rows = client
        .query(
            &format!(
                "SELECT u.id, COALESCE(p.name, u.name) AS display_name, COALESCE(u.work_email,i.email) {ACCOUNTS} \
                   AND (u.person_id IS NULL OR p.id IS NOT NULL) \
                   AND ($2::bigint IS NULL OR u.person_id IS NULL OR NOT EXISTS ( \
                       SELECT 1 FROM user_desks d \
                       WHERE d.tenant_id = u.tenant_id AND d.company_id = $2 AND d.person_id = u.person_id)) \
                   AND ($3::text IS NULL OR COALESCE(p.name, u.name) ILIKE $3 OR u.name ILIKE $3 OR COALESCE(u.work_email,i.email) ILIKE $3) \
                 ORDER BY lower(COALESCE(p.name, u.name)), u.id \
                 LIMIT $4"
            ),
            &[&scope.tenant(), &company, &pattern, &limit],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| PickedStaff {
            id: row.get(0),
            label: row.get(1),
            detail: row.get(2),
        })
        .collect())
}

async fn resolve_staff(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
) -> Result<Option<PickedStaff>> {
    let row = client
        .query_opt(
            &format!(
                "SELECT u.id, COALESCE(p.name, u.name) AS display_name, COALESCE(u.work_email,i.email) {ACCOUNTS} \
                   AND u.id = $2 AND (u.person_id IS NULL OR p.id IS NOT NULL)"
            ),
            &[&scope.tenant(), &user_id],
        )
        .await?;
    Ok(row.map(|row| PickedStaff {
        id: row.get(0),
        label: row.get(1),
        detail: row.get(2),
    }))
}

async fn is_own_first_staff(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
) -> Result<bool> {
    if scope.user() == user_id && scope.actor().person().is_none() {
        return Ok(true);
    }
    let person_id: Option<i64> = client
        .query_opt(
            "SELECT person_id FROM users WHERE tenant_id = $1 AND id = $2 AND kind = 'staff' AND deleted_at IS NULL",
            &[&scope.tenant(), &user_id],
        )
        .await?
        .and_then(|row| row.get(0));
    match person_id {
        Some(person) => crate::desks::is_own_first(client, scope, person).await,
        None => Ok(false),
    }
}

pub(super) async fn render_modal(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    modal: &BulkDesksModal,
    manageable: &[OperatingCompany],
) -> Result<Html> {
    let effective_company = match modal.company {
        Some(id) => Some(id),
        None if modal.company_missing => None,
        None => suggested_company(client, scope, manageable).await?,
    };
    let hits = search_staff(client, scope, effective_company, &modal.query).await?;
    let mut fields = Html::EMPTY;
    if let Some(error) = &modal.error {
        fields.push(&render(&PanelNotice {
            id: "users-add-desks-notice",
            kind: NoticeKind::Error,
            dismiss_event: "clear_add_desks_error",
            class: "",
            body: Html::text(error),
        })?);
    }
    let mut company = Combobox::new("users-add-desks-company", "company_id")
        .label("Company")
        .placeholder("Choose a company")
        .errors(if modal.company_missing {
            vec!["Choose a company for the desks.".into()]
        } else {
            Vec::new()
        })
        .options(
            manageable
                .iter()
                .map(|c| Choice::new(&c.name, c.id.to_string()).detail(&c.code))
                .collect(),
        );
    if let Some(id) = effective_company {
        company = company.value(id.to_string());
    }
    fields.push(&render(&company)?);
    let staff = MultiSelect::new("users-add-desks-staff", "selected_ids")
        .label("Staff")
        .placeholder("Search staff by name or email…")
        .server_search(
            "desks_picker_search",
            "desks_picker_pick",
            "desks_picker_remove",
        )
        .query(&modal.query)
        .selected(
            modal
                .selected
                .iter()
                .map(|item| Choice::new(&item.label, item.id.to_string()).detail(&item.detail))
                .collect(),
        )
        .results(
            hits.iter()
                .map(|item| Choice::new(&item.label, item.id.to_string()).detail(&item.detail))
                .collect(),
        )
        .errors(if modal.staff_missing {
            vec!["Select at least one staff member.".into()]
        } else {
            Vec::new()
        })
        .wrap_chips()
        .attrs(Attrs {
            autofocus: true,
            ..Attrs::default()
        });
    fields.push(&render(&staff)?);
    let mut actions = render(&Button {
        id: "users-add-desks-cancel",
        event: "close_add_desks",
        button_type: "button",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(&Button {
        id: "users-add-desks-submit",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Adding…",
        body: Html::text("Add desks"),
        ..Button::default()
    })?);
    let body = Form {
        id: "users-add-desks-form",
        event: "desks_company_change",
        change: true,
        body: fields,
        actions,
        ..Form::default()
    }
    .submit_event("assign_desks")
    .map_err(|_| Error::Internal)?;
    render(&Modal {
        id: "users-add-desks-dialog",
        title: "Add desks",
        description: "Assign desks in an operating company to the selected staff.",
        cancel_event: "close_add_desks",
        close_icon: true,
        body,
        ..Modal::default()
    })
}

pub(super) async fn handle_event(
    contracts: &PageContracts,
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    key: &str,
    value: &Value,
    modal: &mut Option<BulkDesksModal>,
    flash: &mut Flash,
) -> Result<bool> {
    match key {
        "open_add_desks" => {
            flash.0 = None;
            let client = db.get().await?;
            let allowed = bilibi_authz::holds_proof(&**client, scope, DESK_MANAGE).await?;
            let manageable = if allowed {
                manageable_operating_companies(&**client, scope).await?
            } else {
                Vec::new()
            };
            if manageable.is_empty() {
                flash.error(bilibi_ui::forbidden("assign desks"));
                *modal = None;
                return Ok(true);
            }
            let company = suggested_company(&**client, scope, &manageable).await?;
            *modal = Some(BulkDesksModal {
                company,
                ..BulkDesksModal::default()
            });
            Ok(true)
        }
        "close_add_desks" => {
            *modal = None;
            Ok(true)
        }
        "clear_add_desks_error" => {
            if let Some(state) = modal {
                state.error = None;
            }
            Ok(true)
        }
        "desks_company_change" => {
            if let Some(state) = modal {
                state.company = params::positive_id(value["company_id"].as_str());
                state.company_missing = false;
                state.error = None;
            }
            Ok(true)
        }
        "desks_picker_search" => {
            if let Some(state) = modal {
                state.query = value["query"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
            }
            Ok(true)
        }
        "desks_picker_pick" => {
            if let Some(state) = modal {
                let target_id = params::positive_id(
                    value["record"].as_str().or_else(|| value["value"].as_str()),
                )
                .ok_or(Error::Invalid)?;
                if let Some(pos) = state.selected.iter().position(|item| item.id == target_id) {
                    state.selected.remove(pos);
                } else if state.selected.len() < PICKER_LIMIT {
                    let client = db.get().await?;
                    if !bilibi_authz::holds_proof(&**client, scope, DESK_MANAGE).await? {
                        return Err(Error::Forbidden);
                    }
                    if let Some(picked) = resolve_staff(&**client, scope, target_id).await? {
                        state.selected.push(picked);
                        state.staff_missing = false;
                        state.error = None;
                    }
                }
            }
            Ok(true)
        }
        "desks_picker_remove" => {
            if let Some(state) = modal {
                let target_id = params::positive_id(
                    value["option"].as_str().or_else(|| value["value"].as_str()),
                )
                .ok_or(Error::Invalid)?;
                state.selected.retain(|item| item.id != target_id);
            }
            Ok(true)
        }
        "assign_desks" => {
            let Some(state) = modal.as_mut() else {
                return Ok(true);
            };
            if let Some(raw) = value.get("company_id") {
                state.company = params::positive_id(raw.as_str()).or_else(|| raw.as_i64());
            }
            let mut ids: Vec<i64> = state.selected.iter().map(|item| item.id).collect();
            if let Some(posted) = value["selected_ids[]"].as_array() {
                for raw in posted
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    ids.push(params::positive_id(Some(raw)).ok_or(Error::Invalid)?);
                }
            }
            ids.sort_unstable();
            ids.dedup();
            state.company_missing = state.company.is_none();
            state.staff_missing = ids.is_empty();
            let Some(company) = state.company else {
                return Ok(true);
            };
            if ids.is_empty() {
                return Ok(true);
            }
            if ids.len() > 1 {
                let client = db.get().await?;
                let mut own_first = false;
                for &user_id in &ids {
                    own_first |= is_own_first_staff(&**client, scope, user_id).await?;
                }
                if own_first {
                    state.error =
                        Some("Add your own first desk by itself, then add the rest.".into());
                    return Ok(true);
                }
            }
            let call = Call {
                scope,
                credential,
                service: SERVICE,
                event: "assign_desks",
                contract: "core.user.desk.set",
            };
            let mut inputs: Vec<Value> = ids
                .iter()
                .map(
                    |&user_id| json!({"company_id": company, "user_id": user_id, "assigned": true}),
                )
                .collect();
            let result = if inputs.len() == 1 {
                contracts.submit(db, &call, inputs.remove(0)).await
            } else {
                contracts.submit_many(db, &call, inputs).await
            };
            match result {
                Ok(_) => {
                    let count = ids.len();
                    *modal = None;
                    flash.success(if count == 1 {
                        "Desk assigned.".into()
                    } else {
                        format!("{count} desks assigned.")
                    });
                }
                Err(ContractError::Backend(
                    error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                )) => return Err(error),
                Err(error) => state.error = Some(write_refusal(error)),
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn write_refusal(error: ContractError) -> String {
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
            bilibi_ui::forbidden("assign desks")
        }
        ContractError::NotFound | ContractError::Backend(Error::NotFound) => {
            "That record is no longer available. Reload the page and try again.".into()
        }
        ContractError::Backend(error) => error.to_string(),
        _ => "The change could not be made.".into(),
    }
}
