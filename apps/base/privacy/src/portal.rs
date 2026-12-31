//! Customer-scoped (`PortalScope`) door for self-service data-subject requests.
//!
//! A signed-in portal customer with [`PORTAL_REQUEST`] may list the status of
//! their own open and recent requests and submit an access, portability, or
//! erasure request for themselves. The subject person is derived solely from
//! `PortalScope::person()` and filed under the tenant's primary company.
//! Merged contacts are one person: the list, the check for an open request of
//! the same kind and the rolling 24-hour limit cover all of that person's
//! contacts (`crate::people`).
//! Requests enter the normal `received -> verified -> approved -> running ->
//! completed` Workflow flow with full staff verification and independent 2FA
//! erasure approval intact.
use crate::people::contacts_of;
use crate::requests::{evidence, load, DUE_DEFAULT, REQUEST_KIND, TIME};
use crate::{Privacy, RequestKind, DUE_DAYS};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_settings::Target;
use bilibi_tenancy::{PortalScope, Scope};
use serde::Serialize;
use serde_json::json;
use tokio_postgres::{Client, GenericClient};

/// Portal capability allowing a signed-in customer to read the status of and
/// submit their own personal-data requests. Never held by staff roles.
pub const PORTAL_REQUEST: &str = "privacy.request.portal.manage";
/// Tenant/global setting: maximum self-service requests one person may submit
/// in any rolling 24-hour window, all their merged contacts together.
pub const PORTAL_DAILY_LIMIT: &str = "privacy.portal.max_requests_per_day";
pub(crate) const PORTAL_DAILY_LIMIT_DEFAULT: i64 = 3;
const PORTAL_DAILY_LIMIT_MAX: i64 = 50;
const PORTAL_LIST_MAX: i64 = 100;

/// Customer-safe summary of one of the signed-in customer's own data-subject
/// requests. Omits staff actors, verification notes, refusal reasons, store
/// progress, and internal error details.
#[derive(Clone, Debug, Serialize)]
pub struct PortalRequestSummary {
    pub id: i64,
    pub kind: RequestKind,
    pub status: String,
    pub received_at: String,
    pub due_at: String,
    pub completed_at: Option<String>,
}

async fn live(
    privacy: &Privacy,
    client: &(impl GenericClient + Sync),
    portal: &PortalScope,
    session: impl std::future::Future<Output = Result<()>>,
) -> Result<PortalScope> {
    session.await?;
    let sealed = PortalScope::seal(
        privacy
            .authentication
            .reprove(client, portal.scope())
            .await?,
    )?;
    if sealed.person() != portal.person() {
        return Err(Error::Unauthorized);
    }
    bilibi_authz::authorize_portal(client, &sealed, PORTAL_REQUEST).await?;
    Ok(sealed)
}

pub(crate) async fn due_days(
    settings: &bilibi_settings::Settings,
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
) -> Result<i32> {
    let value = settings
        .get(client, scope, Target::Tenant, DUE_DAYS)
        .await?
        .value;
    Ok(value
        .as_i64()
        .filter(|days| (1..=365).contains(days))
        .unwrap_or(DUE_DEFAULT) as i32)
}

fn check_customer_context(tx: &MutationTransaction<'_>, scope: &Scope) -> Result<()> {
    let context = tx.context();
    if context.tenant != scope.tenant()
        || context.actor.kind != "user"
        || context.actor.id != scope.user().to_string()
        || context.actor_role.as_deref() != Some("customer")
        || context.impersonator.is_some()
        || context.actor_tenant.is_some()
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}

impl Privacy {
    /// Lists the signed-in customer's own open and recent personal-data
    /// requests, whichever of their merged contacts each was filed on. Open
    /// requests come first, then requests closed in the last 90 days. Each
    /// group is newest first. `limit` must be 1–100.
    pub async fn portal_requests(
        &self,
        client: &(impl GenericClient + Sync),
        portal: &PortalScope,
        limit: i64,
    ) -> Result<Vec<PortalRequestSummary>> {
        if !(1..=PORTAL_LIST_MAX).contains(&limit) {
            return Err(Error::Invalid);
        }
        let portal = live(
            self,
            client,
            portal,
            self.sessions.check_current(client, portal.scope()),
        )
        .await?;
        let tenant = portal.scope().tenant();
        let contacts = contacts_of(client, tenant, portal.person()).await?.ids();
        let sql = format!(
            "SELECT id,kind,status,\
             to_char(received_at AT TIME ZONE 'UTC',{TIME}) AS received_at,\
             to_char(due_at AT TIME ZONE 'UTC',{TIME}) AS due_at,\
             to_char(completed_at AT TIME ZONE 'UTC',{TIME}) AS completed_at \
             FROM base_privacy_requests \
             WHERE tenant_id=$1 AND person_id=ANY($2) \
             AND (status NOT IN ('completed','refused') \
               OR coalesce(completed_at,refused_at) >= clock_timestamp() - interval '90 days') \
             ORDER BY (status NOT IN ('completed','refused')) DESC, received_at DESC, id DESC LIMIT $3"
        );
        let rows = client.query(&sql, &[&tenant, &contacts, &limit]).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(PortalRequestSummary {
                id: row.get("id"),
                kind: RequestKind::parse(row.get("kind"))?,
                status: row.get("status"),
                received_at: row.get("received_at"),
                due_at: row.get("due_at"),
                completed_at: row.get("completed_at"),
            });
        }
        Ok(out)
    }

    /// Submits a self-service personal-data request for the signed-in customer
    /// in a fresh audited transaction (`actor_role = customer`).
    pub async fn portal_submit(
        &self,
        client: &mut Client,
        portal: &PortalScope,
        kind: RequestKind,
    ) -> Result<PortalRequestSummary> {
        let mut tx = self
            .boundary
            .begin(
                client,
                portal.mutation_context("privacy.request.portal_submit"),
            )
            .await?;
        let created = self.portal_submit_in(&mut tx, portal, kind).await?;
        tx.commit().await?;
        Ok(created)
    }

    /// Submits a self-service personal-data request in the caller's
    /// transaction, which must be opened with `PortalScope::mutation_context`.
    ///
    /// Re-seals the customer proof, requires [`PORTAL_REQUEST`], derives the
    /// subject person solely from `PortalScope::person()`, files under the
    /// tenant's primary company, enforces one open request per kind and the
    /// rolling 24-hour rate limit (`privacy.portal.max_requests_per_day`), both
    /// across all of the person's merged contacts, and audits the write as
    /// `actor_role = customer`.
    pub async fn portal_submit_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        portal: &PortalScope,
        kind: RequestKind,
    ) -> Result<PortalRequestSummary> {
        check_customer_context(tx, portal.scope())?;
        let (tenant, person) = (portal.scope().tenant(), portal.person().get());
        // Accounts linked to different contacts of one person take one lock.
        let people = contacts_of(tx.sql(), tenant, portal.person()).await?;
        let (survivor, contacts) = (people.survivor().get(), people.ids());
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('privacy-portal-submit-' || $1::bigint::text || '-' || $2::bigint::text, 0))",
                &[&tenant, &survivor],
            )
            .await?;
        self.authentication.hold_customer(tx.sql(), portal).await?;
        let portal = live(
            self,
            tx.sql(),
            portal,
            self.sessions.hold_current(tx.sql(), portal.scope()),
        )
        .await?;
        let scope = portal.scope();
        self.parties
            .person(tx.sql(), scope, portal.person())
            .await?;
        let company = self
            .parties
            .primary_organisation(tx.sql(), scope)
            .await?
            .ok_or(Error::Invalid)?;
        self.parties.organisation(tx.sql(), scope, company).await?;
        let days = due_days(&self.settings, tx.sql(), scope).await?;
        let daily_limit = self
            .settings
            .get(tx.sql(), scope, Target::Tenant, PORTAL_DAILY_LIMIT)
            .await?
            .value
            .as_i64()
            .filter(|limit| (1..=PORTAL_DAILY_LIMIT_MAX).contains(limit))
            .unwrap_or(PORTAL_DAILY_LIMIT_DEFAULT);
        let (kind_str, company_id, user) = (kind.as_str(), company.get(), scope.user());
        let duplicate = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM base_privacy_requests \
                 WHERE tenant_id=$1 AND person_id=ANY($2) AND kind=$3 \
                 AND status NOT IN ('completed','refused') LIMIT 1",
                &[&tenant, &contacts, &kind_str],
            )
            .await?
            .is_some();
        if duplicate {
            return Err(Error::Refused(
                "You already have an open request of this type.".into(),
            ));
        }
        let recent: i64 = tx
            .sql()
            .query_one(
                "SELECT count(*) FROM base_privacy_requests \
                 WHERE tenant_id=$1 AND person_id=ANY($2) AND source='portal' \
                 AND received_at >= clock_timestamp() - interval '24 hours'",
                &[&tenant, &contacts],
            )
            .await?
            .get(0);
        if recent >= daily_limit {
            return Err(Error::Refused(
                "Too many personal-data requests submitted in the last 24 hours. Please try again later.".into(),
            ));
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let id: i64 = sql
                    .query_one(
                        "INSERT INTO base_privacy_requests(\
                         tenant_id,kind,person_id,company_id,received_by,due_at,source\
                         ) VALUES($1,$2,$3,$4,$5,clock_timestamp()+make_interval(days => $6::int),'portal') \
                         RETURNING id",
                        &[&tenant, &kind_str, &person, &company_id, &user, &days],
                    )
                    .await?
                    .get(0);
                let created = load(sql, tenant, id, false).await?;
                let summary = PortalRequestSummary {
                    id: created.id,
                    kind: created.kind,
                    status: created.status.clone(),
                    received_at: created.received_at.clone(),
                    due_at: created.due_at.clone(),
                    completed_at: created.completed_at.clone(),
                };
                let change = Change {
                    kind: REQUEST_KIND.into(),
                    id,
                    old: json!({}),
                    new: evidence(&created),
                };
                Ok((summary, vec![change]))
            })
        })
        .await
    }
}
