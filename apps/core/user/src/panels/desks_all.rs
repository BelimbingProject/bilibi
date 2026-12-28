//! All-desks UI helpers for the Desks panels (`/users/{id}` toggle + confirm
//! dialog, and `/companies/{id}` badge + query).
use super::desks_dialog::write_refusal;
use super::render;
use crate::web::Pages;
use bilibi_database::{Db, Error, Result};
use bilibi_security::Scope;
use bilibi_ui::{
    Badge, BadgeKind, Button, Cluster, ConfirmDialog, EmptyState, Fact, Facts, Html, NoticeKind,
    Toggle,
};
use serde_json::json;
use tokio_postgres::{GenericClient, Row};

pub(super) struct UserAllDesks {
    pub all_desks: bool,
    pub can_manage_all: bool,
}

pub(super) async fn load_user_all_desks(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
) -> Result<UserAllDesks> {
    let all_desks: bool = client
        .query_opt(
            "SELECT all_desks FROM users WHERE tenant_id=$1 AND id=$2 AND kind='staff' AND deleted_at IS NULL",
            &[&scope.tenant(), &user_id],
        )
        .await?
        .ok_or(Error::NotFound)?
        .get(0);
    let can_manage_all = scope.setup_operator().is_none()
        && bilibi_authz::holds_proof(client, scope, crate::DESK_MANAGE).await?
        && (scope.principal().is_some()
            || bilibi_authz::holds_proof(client, scope, bilibi_company::TENANT_WIDE).await?);
    Ok(UserAllDesks {
        all_desks,
        can_manage_all,
    })
}

pub(super) async fn confirm_all_desks_off(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
) -> Result<bool> {
    let state = load_user_all_desks(client, scope, user_id).await?;
    if !state.can_manage_all {
        return Err(Error::Forbidden);
    }
    if !state.all_desks || crate::desks_all::viewed_through(scope, user_id) {
        return Ok(false);
    }
    let (lost_operating, lost_companies) =
        crate::desks_all::all_desks_revocation_impact(client, scope, user_id).await?;
    Ok((lost_operating || !lost_companies.is_empty())
        && crate::desks_all::has_operating_desk(client, scope, user_id, None).await?)
}

pub(super) fn render_all_desks_row(anchor: &str, state: &UserAllDesks) -> Result<Html> {
    if !state.can_manage_all && !state.all_desks {
        return Ok(Html::EMPTY);
    }
    let control = if state.can_manage_all {
        render(&Toggle {
            on: state.all_desks,
            label: "All desks",
            id: &format!("{anchor}-all-desks"),
            event: if state.all_desks {
                "desk_all_off"
            } else {
                "desk_all_on"
            },
            ..Toggle::default()
        })?
    } else {
        render(&Badge {
            kind: BadgeKind::Success,
            dot: false,
            class: "",
            body: Html::text("On"),
        })?
    };
    render(&Facts {
        id: &format!("{anchor}-all-desks-facts"),
        items: vec![Fact {
            title: "All desks",
            id: &format!("{anchor}-all-desks-value"),
            value: control,
        }],
    })
}

pub(super) fn render_confirm_off_dialog(anchor: &str) -> Result<Html> {
    render(
        &(ConfirmDialog {
            id: &format!("{anchor}-all-off"),
            consequence: "Turn off all desks?",
            detail: "They may lose access to companies and need to sign in again.",
            confirm: "Turn off",
            working: "Turning off…",
            confirm_event: "desk_all_confirm_off",
            cancel_event: "desk_all_cancel_off",
        }
        .destructive()),
    )
}

pub(super) fn render_company_user_name(name: Html, all_desks: bool) -> Result<Html> {
    if !all_desks {
        return Ok(name);
    }
    let badge = render(&Badge {
        kind: BadgeKind::Neutral,
        dot: false,
        class: "",
        body: Html::text("All desks"),
    })?;
    render(&Cluster {
        parts: vec![name, badge],
    })
}

pub(super) async fn query_company_desks(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
    order: &str,
    limit: i64,
    offset: i64,
    search_pattern: &Option<String>,
    can_view_user: bool,
) -> Result<Vec<Row>> {
    let archived: bool = client
        .query_opt(
            "SELECT status='archived' FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&scope.tenant(), &company_id],
        )
        .await?
        .is_none_or(|row| row.get(0));
    let operating = !archived
        && bilibi_company::operating_standing(client, scope, company_id).await?
            == bilibi_company::OperatingStanding::Operating;
    let sql = format!(
        "WITH roster AS (SELECT u.id, u.name, \
                CASE WHEN d.id IS NOT NULL OR $7 THEN COALESCE(u.work_email, i.email) END AS email, \
                CASE WHEN d.id IS NOT NULL OR $7 THEN (CASE \
                     WHEN u.work_email IS NULL THEN i.email_verified_at \
                     WHEN lower(u.work_email)=u.recovery_email THEN u.recovery_verified_at \
                 END IS NOT NULL) END AS verified, \
                false AS archived, \
                u.all_desks AS all_desks, (d.id IS NOT NULL) AS has_explicit \
         FROM users u \
         JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
         LEFT JOIN user_desks d ON d.tenant_id = u.tenant_id AND d.user_id = u.id AND d.company_id = $2 \
         WHERE u.tenant_id = $1 AND u.kind = 'staff' AND u.deleted_at IS NULL \
           AND (d.id IS NOT NULL OR ($6::bool AND u.all_desks))) \
         SELECT *, count(*) OVER () AS total FROM roster \
         WHERE ($5::text IS NULL OR name ILIKE $5 OR email ILIKE $5) \
         ORDER BY {order} LIMIT $3 OFFSET $4"
    );
    Ok(client
        .query(
            &sql,
            &[
                &scope.tenant(),
                &company_id,
                &limit,
                &offset,
                search_pattern,
                &operating,
                &can_view_user,
            ],
        )
        .await?)
}

pub(super) async fn query_user_desks(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
    order: &str,
    limit: i64,
    offset: i64,
    search_pattern: &Option<String>,
) -> Result<Vec<Row>> {
    let sql = format!(
        "SELECT c.id, c.name, ''::text AS email, false AS verified, count(*) OVER () AS total, (c.status = 'archived') AS archived, c.code, c.status \
         FROM user_desks d \
         JOIN companies c ON c.tenant_id = d.tenant_id AND c.id = d.company_id \
         WHERE d.tenant_id = $1 AND d.user_id = $2 AND c.deleted_at IS NULL \
           AND ($5::text IS NULL OR c.name ILIKE $5 OR c.code ILIKE $5 OR c.legal_name ILIKE $5) \
         ORDER BY {order} LIMIT $3 OFFSET $4"
    );
    Ok(client
        .query(
            &sql,
            &[&scope.tenant(), &user_id, &limit, &offset, search_pattern],
        )
        .await?)
}

pub(super) async fn query_desks_page(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: bool,
    host_id: i64,
    order: &str,
    list: &mut bilibi_ui::ListState,
    can_view_user: bool,
) -> Result<Vec<Row>> {
    let search_pattern =
        (!list.search.is_empty()).then(|| bilibi_database::like_contains(&list.search));
    let limit = list.page_size as i64;
    let offset = list.offset() as i64;
    let mut entries = if company {
        query_company_desks(
            client,
            scope,
            host_id,
            order,
            limit,
            offset,
            &search_pattern,
            can_view_user,
        )
        .await?
    } else {
        query_user_desks(
            client,
            scope,
            host_id,
            order,
            limit,
            offset,
            &search_pattern,
        )
        .await?
    };
    if entries.is_empty() && list.page > 1 {
        let first = if company {
            query_company_desks(
                client,
                scope,
                host_id,
                order,
                limit,
                0,
                &search_pattern,
                can_view_user,
            )
            .await?
        } else {
            query_user_desks(client, scope, host_id, order, limit, 0, &search_pattern).await?
        };
        let total = first.first().map_or(0, |row| row.get::<_, i64>("total")) as u64;
        if list.clamp_total(total) && list.page > 1 {
            let last_offset = list.offset() as i64;
            entries = if company {
                query_company_desks(
                    client,
                    scope,
                    host_id,
                    order,
                    limit,
                    last_offset,
                    &search_pattern,
                    can_view_user,
                )
                .await?
            } else {
                query_user_desks(
                    client,
                    scope,
                    host_id,
                    order,
                    limit,
                    last_offset,
                    &search_pattern,
                )
                .await?
            };
        } else {
            entries = first;
        }
    }
    Ok(entries)
}

pub(super) fn empty_desks_state(
    anchor: &str,
    search: &str,
    company: bool,
    can_add: bool,
    all_desks: bool,
) -> Result<EmptyState> {
    if !search.is_empty() {
        return Ok(EmptyState::missing(
            format!("No desks match “{search}”."),
            "Clear the search to see all desks.",
        )
        .action(render(&Button {
            id: &format!("{anchor}-clear-search"),
            event: "desk_clear_search",
            button_type: "button",
            body: Html::text("Clear search"),
            ..Button::default()
        })?));
    }
    if !company && all_desks {
        return Ok(EmptyState::missing(
            "Access to every operating company.",
            "Specific desks added here stay if All desks is turned off.",
        ));
    }
    Ok(EmptyState::missing(
        "No desks yet.",
        if company {
            if can_add {
                "Add desks so staff can choose this company and work here."
            } else {
                "Staff with a desk in this company appear here."
            }
        } else if can_add {
            "Add desks so this person can choose those companies and work there."
        } else {
            "Companies where this person has a desk appear here."
        },
    ))
}

pub(super) async fn submit_all_desks(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    event: &str,
    user_id: i64,
    all_desks: bool,
) -> Result<(NoticeKind, String)> {
    let call = bilibi_agent_api::page::Call {
        scope,
        credential,
        service: "core/user.pages",
        event,
        contract: "core.user.desk.all.set",
    };
    match pages
        .contracts
        .submit(
            db,
            &call,
            json!({ "user_id": user_id, "all_desks": all_desks }),
        )
        .await
    {
        Ok(_) => Ok((
            NoticeKind::Success,
            if all_desks {
                "All desks turned on.".into()
            } else {
                "All desks turned off.".into()
            },
        )),
        Err(bilibi_agent_api::Error::Backend(
            error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
        )) => Err(error),
        Err(error) => Ok((NoticeKind::Error, write_refusal(error))),
    }
}
