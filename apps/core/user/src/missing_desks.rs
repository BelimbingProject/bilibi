//! One population for the Users error and filter, the home count and the
//! conditional write. The sign-in standing check belongs to live_staff_from.
use crate::staff_choices::live_staff_from;
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::{Db, Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{NamedOrganisation, OrganisationDirectory, OrganisationSearch, Scope};
use bilibi_ui::{Alert, Button, ButtonVariant, Cluster, Html, StatusKind};
use serde_json::json;
use tokio_postgres::GenericClient;

const STALE_REPAIR: &str = "Check the updated list of users without desks before trying again.";

pub(crate) async fn operating_ids(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<Vec<i64>> {
    Ok(bilibi_company::operating_companies(client, scope)
        .await?
        .into_iter()
        .map(|company| company.id.get())
        .collect())
}

pub(crate) fn missing_from(operating_parameter: usize) -> String {
    format!(
        "{} AND NOT u.all_desks AND NOT EXISTS (
             SELECT 1 FROM user_desks d
             WHERE d.tenant_id=u.tenant_id AND d.user_id=u.id
               AND d.company_id=ANY(${operating_parameter}::bigint[])
         )",
        live_staff_from!()
    )
}

async fn authorize(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<()> {
    bilibi_authz::authorize_key(client, scope, crate::DESK_MANAGE).await?;
    bilibi_authz::authorize_key(client, scope, crate::LIST).await
}

async fn missing(client: &(impl GenericClient + Sync), scope: &Scope, user: i64) -> Result<bool> {
    let companies = operating_ids(client, scope).await?;
    Ok(client
        .query_opt(
            &format!("SELECT 1 {} AND u.id=$2", missing_from(3)),
            &[&scope.tenant(), &user, &companies],
        )
        .await?
        .is_some())
}

pub(crate) async fn require_missing(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user: i64,
    assigned: bool,
) -> Result<()> {
    authorize(client, scope).await?;
    if !assigned {
        return Err(Error::Invalid);
    }
    if !missing(client, scope, user).await? {
        return Err(Error::Conflict);
    }
    Ok(())
}

pub(crate) fn count_label(total: i64) -> String {
    if total == 1 {
        "1 active user has no desk".to_string()
    } else {
        format!("{total} active users have no desk")
    }
}

/// Keep the company and the bounded set of accounts the administrator saw.
/// A stale click must never give a newly affected account access instead.
#[derive(Default)]
pub(crate) struct Repairs {
    company: Option<NamedOrganisation>,
    total: i64,
    batch: Vec<i64>,
    visible: Vec<i64>,
}

impl Repairs {
    pub(crate) async fn load(
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        users: &crate::UserService,
        page: &[i64],
    ) -> Result<Self> {
        let limit = users
            .settings
            .get_global(client, "agent_api.plan_max_operations")
            .await?
            .as_i64()
            .ok_or(Error::Internal)?;
        let companies = operating_ids(client, scope).await?;
        let row = client
            .query_one(
                &format!(
                    "WITH missing AS (SELECT u.id {})
                     SELECT count(*), ARRAY(SELECT id FROM missing WHERE id=ANY($2::bigint[])
                         ORDER BY array_position($2,id)) FROM missing",
                    missing_from(3)
                ),
                &[&scope.tenant(), &page, &companies],
            )
            .await?;
        let visible: Vec<i64> = row.get(1);
        // Keep the displayed order, including after sorting or changing pages.
        // Taking one's own first desk changes the authority for later writes.
        let batch = if visible.contains(&scope.user()) {
            vec![scope.user()]
        } else {
            visible.iter().copied().take(limit as usize).collect()
        };
        let company = if batch.is_empty() {
            None
        } else {
            target(client, scope).await?
        };
        Ok(Self {
            company,
            total: row.get(0),
            batch,
            visible,
        })
    }

    fn batch_key(&self) -> String {
        let ids: Vec<_> = self.batch.iter().map(i64::to_string).collect();
        format!("batch:{}", ids.join(","))
    }

    pub(crate) fn row(&self, user: i64) -> Result<Html> {
        if !self.visible.contains(&user) {
            return Ok(Html::text("—"));
        }
        let mut parts = vec![bilibi_ui::status_badge(
            bilibi_ui::BadgeKind::Danger,
            "No desk",
        )];
        if let Some(company) = &self.company {
            parts.push(button(company, &user.to_string(), "Add desk")?);
        }
        crate::panels::render(&Cluster { parts })
    }

    pub(crate) fn alert(&self, scope: &Scope, filtered: bool) -> Result<Html> {
        if self.total == 0 {
            return Ok(Html::EMPTY);
        }
        let mut parts = vec![Html::text(&count_label(self.total))];
        if let Some(company) = &self.company {
            let count = self.batch.len();
            let action = if self.batch.first() == Some(&scope.user()) {
                "Add my desk".to_string()
            } else if count == 1 {
                "Add 1 desk".to_string()
            } else {
                format!("Add {count} desks")
            };
            parts.push(button(
                company,
                &self.batch_key(),
                &format!("{action} in {}", company.name),
            )?);
        }
        if !filtered {
            parts.push(crate::panels::render(&Button {
                href: "/users?resetRequested=without_desk",
                body: Html::text("Show these users"),
                ..Button::default()
            })?);
        }
        alert("users-missing-desks", parts)
    }

    /// Taking one's own first desk changes the workplace the live socket is
    /// bound to. Reload immediately or the next click would only reconnect.
    pub(crate) async fn submit(
        &self,
        db: &mut Db,
        contracts: &PageContracts,
        call: &Call<'_>,
        key: &str,
    ) -> bilibi_agent_api::Result<(String, bool)> {
        let Some(company) = &self.company else {
            return Err(Error::Refused(STALE_REPAIR.into()).into());
        };
        let Some(key) = key.strip_prefix(&format!("{}:", company.id.get())) else {
            return Err(Error::Refused(STALE_REPAIR.into()).into());
        };
        let ids = if key.starts_with("batch:") {
            if key != self.batch_key() {
                return Err(Error::Refused(STALE_REPAIR.into()).into());
            }
            self.batch.clone()
        } else {
            let user = bilibi_ui::params::positive_id(Some(key))
                .filter(|id| self.visible.contains(id))
                .ok_or_else(|| Error::Refused(STALE_REPAIR.into()))?;
            vec![user]
        };
        let message = assign(db, contracts, call, company, &ids).await?;
        Ok((message, ids.contains(&call.scope.user())))
    }
}

async fn target(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<Option<NamedOrganisation>> {
    let Some(id) = crate::desks::resolve_fallback_company(
        client,
        scope.tenant(),
        scope.current_company().map(|id| id.get()),
    )
    .await?
    else {
        return Ok(None);
    };
    let company = OrganisationId::new(id).map_err(|_| Error::Internal)?;
    Ok(bilibi_company::Directory
        .selectable(
            client,
            scope,
            crate::DESK_MANAGE,
            OrganisationSearch::among(&[company]),
        )
        .await?
        .pop())
}

pub(crate) async fn for_user(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user: i64,
) -> Result<Option<Repairs>> {
    if !bilibi_authz::holds(client, scope, crate::LIST).await?
        || !missing(client, scope, user).await?
    {
        return Ok(None);
    }
    Ok(Some(Repairs {
        company: target(client, scope).await?,
        visible: vec![user],
        ..Default::default()
    }))
}

impl Repairs {
    pub(crate) fn detail(&self, user: i64) -> Result<Html> {
        let mut parts = vec![Html::text("This user has no desk")];
        if let Some(company) = &self.company {
            parts.push(button(
                company,
                &user.to_string(),
                &format!("Add desk in {}", company.name),
            )?);
        }
        alert("user-missing-desk", parts)
    }
}

fn alert(id: &str, parts: Vec<Html>) -> Result<Html> {
    crate::panels::render(&Alert {
        id,
        kind: StatusKind::Error,
        class: "",
        body: crate::panels::render(&Cluster { parts })?,
    })
}

fn button(company: &NamedOrganisation, key: &str, label: &str) -> Result<Html> {
    crate::panels::render(&Button {
        event: "repair_desk",
        data_key: &format!("{}:{key}", company.id.get()),
        variant: ButtonVariant::Secondary,
        button_type: "button",
        working: "Adding…",
        body: Html::text(label),
        ..Button::default()
    })
}

async fn assign(
    db: &mut Db,
    contracts: &PageContracts,
    call: &Call<'_>,
    company: &NamedOrganisation,
    ids: &[i64],
) -> bilibi_agent_api::Result<String> {
    if ids.is_empty() {
        return Err(Error::Invalid.into());
    }
    let mut ordered_ids = ids.to_vec();
    ordered_ids.sort_unstable();
    let inputs = ordered_ids
        .into_iter()
        .map(|id| json!({"user_id":id,"company_id":company.id.get(),"assigned":true,"if_missing":true}))
        .collect();
    // A failed preview wraps the refusal in the plan's per-operation results.
    // The page refreshes the affected users when it displays this message.
    match contracts.submit_many(db, call, inputs).await {
        Ok(_) => {}
        Err(bilibi_agent_api::Error::PlanRejected(results)) => {
            let mut failures = results.as_array().into_iter().flatten();
            if failures
                .clone()
                .any(|step| step["error"]["code"] == "missing_capability")
            {
                return Err(Error::Forbidden.into());
            }
            let message = if failures.any(|step| step["error"]["reason"] == "record_changed") {
                STALE_REPAIR
            } else {
                "Check the users and company before trying again."
            };
            return Err(Error::Refused(message.into()).into());
        }
        Err(error) => return Err(error),
    }
    Ok(if ids.len() == 1 {
        format!("1 user now has a desk in {}.", company.name)
    } else {
        format!("{} users now have a desk in {}.", ids.len(), company.name)
    })
}
