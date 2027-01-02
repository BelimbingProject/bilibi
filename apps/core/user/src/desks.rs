//! Staff desks: owned by staff accounts (`user_id`), independent of contacts.
//! One desk check (`holds_desk`), one activation guarantee (`ensure_desk_in`),
//! one named-company seat (`ensure_desk_at`), and one operation
//! (`core.user.desk.set`) serve company, user and agents.
use crate::identity::{lock_staff_person, read_account, Account};
use bilibi_company::Directory;
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_tenancy::{OrganisationDirectory, OrganisationSearch, ProofClient, ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

async fn user_has_desk_row(
    client: &dyn ProofClient,
    tenant: i64,
    user: i64,
    company: i64,
) -> Result<bool> {
    Ok(bilibi_tenancy::held_row(
        client,
        "SELECT id FROM user_desks WHERE tenant_id=$1 AND user_id=$2 AND company_id=$3",
        "FOR KEY SHARE",
        &[&tenant, &user, &company],
    )
    .await?
    .is_some())
}

async fn user_has_all_desks(client: &dyn ProofClient, tenant: i64, user: i64) -> Result<bool> {
    Ok(bilibi_tenancy::held_row(
        client,
        "SELECT id FROM users WHERE tenant_id=$1 AND id=$2 AND kind='staff' AND deleted_at IS NULL AND all_desks",
        "FOR KEY SHARE",
        &[&tenant, &user],
    )
    .await?
    .is_some())
}

/// Whether `scope`'s staff account holds an explicit all-desks grant. While
/// impersonating, both the viewed account and the operator must hold it so an
/// operator never widens their own desk reach through impersonation.
pub(crate) async fn holds_all_desks(client: &dyn ProofClient, scope: &Scope) -> Result<bool> {
    if scope.actor().kind() != bilibi_tenancy::AccountKind::Staff {
        return Ok(false);
    }
    if !user_has_all_desks(client, scope.tenant(), scope.user()).await? {
        return Ok(false);
    }
    if let Some(impersonator) = scope.impersonator() {
        return user_has_all_desks(client, scope.tenant(), impersonator.user()).await;
    }
    Ok(true)
}

/// The single explicit-desk check: whether `scope`'s staff account holds an
/// explicit desk at `company` (and when impersonating, that both the viewed
/// account and the operator cover `company` by desk or all-desks, without
/// admitting a company neither has an explicit desk in — `holds_all_desks`
/// handles the both-all-desks case after Core Company proves operating standing).
pub(crate) async fn holds_desk(
    client: &dyn ProofClient,
    scope: &Scope,
    company: OrganisationId,
) -> Result<bool> {
    if scope.actor().kind() != bilibi_tenancy::AccountKind::Staff {
        return Ok(false);
    }
    let tenant = scope.tenant();
    let company_id = company.get();
    let Some(impersonator) = scope.impersonator() else {
        return user_has_desk_row(client, tenant, scope.user(), company_id).await;
    };
    let op = impersonator.user();
    let target_desk = user_has_desk_row(client, tenant, scope.user(), company_id).await?;
    let operator_desk = user_has_desk_row(client, tenant, op, company_id).await?;
    let missing_desk = match (target_desk, operator_desk) {
        (true, true) => return Ok(true),
        (true, false) => op,
        (false, true) => scope.user(),
        (false, false) => return Ok(false),
    };
    Ok(user_has_all_desks(client, tenant, missing_desk).await?
        && Directory
            .lookup(client, scope, company)
            .await?
            .is_some_and(|company| !company.archived))
}

impl bilibi_company::WorkAccess for crate::UserService {
    fn archived<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        company: OrganisationId,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let holders = bilibi_authz::grants::Grants::company_identity_role_holders(
                tx.sql(),
                scope,
                &[company.get()],
            )
            .await?;
            if holders.is_empty() {
                return Ok(());
            }
            let without_desk: Vec<i64> = tx
                .sql()
                .query(
                    "SELECT holder FROM unnest($3::bigint[]) AS holder
                     WHERE NOT EXISTS(SELECT 1 FROM user_desks d
                     WHERE d.tenant_id=$1 AND d.company_id=$2 AND d.user_id=holder)",
                    &[&scope.tenant(), &company.get(), &holders],
                )
                .await?
                .into_iter()
                .map(|row| row.get(0))
                .collect();
            self.sso_grants
                .revoke_company_identity_roles_in(tx, scope, company, &without_desk)
                .await?;
            Ok(())
        })
    }
    fn staffed<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<OrganisationId>> {
        Box::pin(async move {
            let row = client
                .query_opt(
                    "SELECT ARRAY(SELECT DISTINCT company_id FROM user_desks WHERE tenant_id=$1)",
                    &[&scope.tenant()],
                )
                .await?
                .ok_or(Error::Internal)?;
            row.get::<_, Vec<i64>>(0)
                .into_iter()
                .map(|id| OrganisationId::new(id).map_err(|_| Error::Internal))
                .collect()
        })
    }
    fn staffed_for_work<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        tenant: bilibi_company::WorkTenant,
        company: Option<OrganisationId>,
    ) -> ProofFuture<'a, Vec<OrganisationId>> {
        Box::pin(async move {
            let tenant = tenant.id();
            let staffed = "SELECT ARRAY(SELECT DISTINCT d.company_id FROM user_desks d
                           JOIN users u ON u.tenant_id=d.tenant_id AND u.id=d.user_id
                           WHERE d.tenant_id=$1 AND u.kind='staff' AND u.deleted_at IS NULL";
            let row = match company {
                Some(id) => {
                    client
                        .query_opt(
                            &format!("{staffed} AND d.company_id=$2)"),
                            &[&tenant, &id.get()],
                        )
                        .await?
                }
                None => client.query_opt(&format!("{staffed})"), &[&tenant]).await?,
            }
            .ok_or(Error::Internal)?;
            row.get::<_, Vec<i64>>(0)
                .into_iter()
                .map(|id| OrganisationId::new(id).map_err(|_| Error::Internal))
                .collect()
        })
    }
    fn companies<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<OrganisationId>> {
        Box::pin(async move {
            if scope.actor().kind() != bilibi_tenancy::AccountKind::Staff {
                return Ok(Vec::new());
            }
            let tenant = scope.tenant();
            let user = scope.user();
            let ids: Vec<i64> = if let Some(impersonator) = scope.impersonator() {
                let op = impersonator.user();
                let target_all = user_has_all_desks(client, tenant, user).await?;
                let op_all = user_has_all_desks(client, tenant, op).await?;
                client
                    .query_opt(
                        "SELECT ARRAY(SELECT c.id FROM companies c
                         LEFT JOIN user_desks td ON td.tenant_id=c.tenant_id AND td.company_id=c.id AND td.user_id=$2
                         LEFT JOIN user_desks od ON od.tenant_id=c.tenant_id AND od.company_id=c.id AND od.user_id=$3
                         WHERE c.tenant_id=$1 AND c.deleted_at IS NULL AND (
                           (td.id IS NOT NULL AND od.id IS NOT NULL)
                           OR (c.status<>'archived' AND ((td.id IS NOT NULL AND $5::bool) OR (od.id IS NOT NULL AND $4::bool)))
                         ))",
                        &[&tenant, &user, &op, &target_all, &op_all],
                    )
                    .await?
                    .ok_or(Error::Internal)?
                    .get(0)
            } else {
                client
                    .query_opt(
                        "SELECT ARRAY(SELECT company_id FROM user_desks WHERE tenant_id=$1 AND user_id=$2)",
                        &[&tenant, &user],
                    )
                    .await?
                    .ok_or(Error::Internal)?
                    .get(0)
            };
            ids.into_iter()
                .map(|id| OrganisationId::new(id).map_err(|_| Error::Internal))
                .collect()
        })
    }
    fn reaches<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        company: OrganisationId,
    ) -> ProofFuture<'a, bool> {
        Box::pin(holds_desk(client, scope, company))
    }
    fn has_all_desks<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, bool> {
        Box::pin(holds_all_desks(client, scope))
    }
    fn staff_reach<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        tenant: bilibi_company::WorkTenant,
        company: OrganisationId,
        accounts: &'a [i64],
    ) -> ProofFuture<'a, Option<(Vec<i64>, Vec<i64>)>> {
        Box::pin(async move {
            if accounts.is_empty() {
                return Ok(Some((Vec::new(), Vec::new())));
            }
            const DESKS: &str = "SELECT user_id FROM user_desks WHERE tenant_id=$1 AND company_id=$2 AND user_id=ANY($3) ORDER BY id";
            const ALL_DESKS: &str = "SELECT id FROM users WHERE tenant_id=$1 AND id=ANY($2) AND kind='staff' AND deleted_at IS NULL AND all_desks ORDER BY id";
            let desks = bilibi_tenancy::held_rows(
                client,
                DESKS,
                "FOR KEY SHARE",
                &[&tenant.id(), &company.get(), &accounts],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
            let all_desks = bilibi_tenancy::held_rows(
                client,
                ALL_DESKS,
                "FOR KEY SHARE",
                &[&tenant.id(), &accounts],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
            Ok(Some((desks, all_desks)))
        })
    }
}

/// The desks that are counted and listed: at a live company, of a staff
/// account that is not removed.
pub(crate) const LIVE_DESKS: &str = "(SELECT d.id,d.tenant_id,d.user_id,d.company_id,u.name AS user_name,c.name AS company_name FROM user_desks d JOIN users u ON u.tenant_id=d.tenant_id AND u.id=d.user_id AND u.kind='staff' AND u.deleted_at IS NULL JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id AND c.deleted_at IS NULL)";

/// Owner checks shared by preview and commit; the latter locks the company
/// and account so removal or archival cannot race the assignment. A desk is
/// workplace access, so the actor needs `admin.user.desk.manage` and reach
/// over the company (its current desk, or `admin.company.tenant-wide.manage`).
/// The desk key is also the company target proof: managing desks never needs
/// `admin.company.update`, which would let a desk manager edit the company's
/// records. An archived company keeps its desks (they let their people read
/// its records) and takes no new one, but a desk there can still be removed,
/// so access to an archived company only ever narrows.
pub(crate) async fn check(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    user_id: i64,
    lock: bool,
    assigned: bool,
    if_missing: bool,
) -> Result<()> {
    bilibi_company::authorize_target(client, scope, company, crate::DESK_MANAGE).await?;
    if assigned {
        writable(client, scope.tenant(), company, lock).await?;
        require_operating(client, scope.tenant(), company).await?;
    } else {
        let suffix = if lock { " FOR NO KEY UPDATE" } else { "" };
        client
            .query_opt(
                &format!("SELECT id FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL{suffix}"),
                &[&scope.tenant(), &company],
            )
            .await?
            .ok_or(Error::Forbidden)?;
    }
    let held_person = if lock && if_missing && assigned {
        Some(lock_staff_person(client, scope.tenant(), user_id).await?)
    } else {
        None
    };
    let account = check_user(client, scope, user_id, lock, assigned).await?;
    // A write that changes nothing fails at commit as a bare Invalid, so
    // preview and commit both say why here.
    let held = has_desk(client, scope.tenant(), company, user_id).await?;
    if assigned && held {
        return Err(already_seated());
    }
    if !assigned {
        if !held {
            return Err(Error::Refused(
                "This person has no desk in that company.".into(),
            ));
        }
        if !crate::desks_all::all_desks_enabled(client, scope, user_id).await?
            && !crate::desks_all::has_operating_desk(client, scope, user_id, Some(company)).await?
        {
            return Err(Error::Refused(
                "Assign another desk before removing this one.".into(),
            ));
        }
    }
    if if_missing {
        if held_person.is_some_and(|person| person != account.links.person.map(PersonId::get)) {
            return Err(Error::Conflict);
        }
        crate::missing_desks::require_missing(client, scope, user_id, assigned).await?;
    }
    Ok(())
}

fn already_seated() -> Error {
    Error::Refused("This person already has a desk in that company.".into())
}

pub(crate) async fn has_desk(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    user_id: i64,
) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=$1 AND company_id=$2 AND user_id=$3)",
            &[&tenant, &company, &user_id],
        )
        .await?
        .get(0))
}

/// The account half of a desk check: a live staff account (not still invited),
/// and never the caller removing their own desk. Shared with a preview whose
/// company is still a same-plan reference.
pub(crate) async fn check_user(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
    lock: bool,
    assigned: bool,
) -> Result<Account> {
    let account = staff_account(client, scope, user_id, lock).await?;
    if !assigned && scope.user() == user_id {
        return Err(Error::Refused(
            "You cannot remove your own desk. Ask your administrator.".into(),
        ));
    }
    Ok(account)
}

/// The staff account a desk is for. One whose invitation is still open has no
/// sign-in yet, so it is refused with that reason.
pub(crate) async fn staff_account(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
    lock: bool,
) -> Result<Account> {
    if let Some(account) = read_account(client, scope, user_id, lock).await? {
        return Ok(account);
    }
    let invited: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM users WHERE tenant_id=$1 AND id=$2 AND kind='staff' AND status='invited' AND deleted_at IS NULL)",
            &[&scope.tenant(), &user_id],
        )
        .await?
        .get(0);
    Err(if invited {
        Error::Refused(
            "This person has not accepted their invitation yet. They can have a desk once they accept."
                .into(),
        )
    } else {
        Error::NotFound
    })
}

pub(crate) async fn write_in(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    user_id: i64,
) -> Result<Value> {
    write_record(tx, scope.tenant(), company, user_id).await
}

/// Writes one desk row inside an already-authorized transaction (e.g.
/// invitation acceptance).
pub(crate) async fn write_record_in(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    company: i64,
    user_id: i64,
) -> Result<Value> {
    write_record(tx, tenant, company, user_id).await
}

/// System provisioning is already authorized by the locked SSO/SCIM connection.
/// It creates the first desk in the same transaction as that new account.
pub(crate) async fn provision_in(
    tx: &mut MutationTransaction<'_>,
    company: i64,
    user_id: i64,
) -> Result<Value> {
    if tx.context().actor.kind != "system" {
        return Err(Error::Forbidden);
    }
    write_record(tx, tx.context().tenant, company, user_id).await
}

/// Picks the company an activation path seats a staff account at when none was
/// chosen explicitly: `preferred` when it is a live, unarchived operating
/// company of `tenant`, else the tenant's primary company.
pub(crate) async fn resolve_fallback_company(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    preferred: Option<i64>,
) -> Result<Option<i64>> {
    if let Some(company) = preferred {
        let writable = bilibi_company::require_writable_in(client, tenant, company, false)
            .await
            .is_ok();
        if writable && bilibi_company::is_operating_in(client, tenant, company).await? {
            return Ok(Some(company));
        }
    }
    let Some(primary) = bilibi_company::primary_company(client, tenant).await? else {
        return Ok(None);
    };
    let id = primary.id.get();
    if bilibi_company::require_writable_in(client, tenant, id, false)
        .await
        .is_ok()
    {
        Ok(Some(id))
    } else {
        Ok(None)
    }
}

/// Applies the rule that an active staff account has a desk at a live company,
/// inside the caller's transaction. `Ok(None)` means a live desk already
/// exists. Otherwise assigns a desk at `preferred` when it is a live,
/// unarchived operating company, or else the tenant's primary company.
/// Refuses when the account has no desk and neither company can take one.
pub(crate) async fn ensure_desk_in(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    user_id: i64,
    preferred: Option<i64>,
) -> Result<Option<i64>> {
    if seated(tx.sql(), tenant, user_id).await? {
        return Ok(None);
    }
    let Some(company) = resolve_fallback_company(tx.sql(), tenant, preferred).await? else {
        return Err(Error::Refused(
            "No operating company can take a desk.".into(),
        ));
    };
    write_record(tx, tenant, company, user_id).await?;
    Ok(Some(company))
}

/// Seats `user_id` at `company`. A desk at another company does not count.
/// `Ok(None)` when that desk already exists. Refuses when `company` cannot
/// take a new desk.
pub(crate) async fn ensure_desk_at(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    user_id: i64,
    company: i64,
) -> Result<Option<i64>> {
    let present: bool = tx
        .sql()
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_desks d JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id AND c.deleted_at IS NULL WHERE d.tenant_id=$1 AND d.user_id=$2 AND d.company_id=$3)",
            &[&tenant, &user_id, &company],
        )
        .await?
        .get(0);
    if present {
        return Ok(None);
    }
    if !bilibi_company::is_operating_in(tx.sql(), tenant, company).await? {
        return Err(Error::Refused(
            "No operating company can take a desk.".into(),
        ));
    }
    match write_record(tx, tenant, company, user_id).await {
        Ok(_) => Ok(Some(company)),
        Err(Error::Forbidden) => Err(Error::Refused(
            "No operating company can take a desk.".into(),
        )),
        Err(error) => Err(error),
    }
}

/// Whether the staff account has a desk at a company that still exists (or holds
/// an explicit all-desks grant).
pub(crate) async fn seated(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    user_id: i64,
) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM users u WHERE u.tenant_id=$1 AND u.id=$2 AND u.kind='staff' AND u.deleted_at IS NULL AND u.all_desks) \
             OR EXISTS(SELECT 1 FROM user_desks d JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id AND c.deleted_at IS NULL WHERE d.tenant_id=$1 AND d.user_id=$2)",
            &[&tenant, &user_id],
        )
        .await?
        .get(0))
}

/// Whether giving `user_id` a desk is the signed-in person taking their own
/// first reachable one. It changes the workplace the write runs as, so it is a
/// write of its own (`WriteHandler::begins_caller_workplace`).
pub(crate) async fn is_own_first(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
) -> Result<bool> {
    Ok(scope.user() == user_id
        && (scope.current_company().is_none() || !seated(client, scope.tenant(), user_id).await?))
}

async fn require_operating(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
) -> Result<()> {
    if !bilibi_company::is_operating_in(client, tenant, company).await? {
        return Err(Error::Refused(
            "Trading partners cannot hold a staff desk; choose one of your operating companies."
                .into(),
        ));
    }
    Ok(())
}

/// Writable operating companies the actor may manage desks in (intersection of
/// `Directory::selectable(..., DESK_MANAGE)` and `writable_operating_companies`).
/// Excludes archived companies and trading partners (customers, vendors, prospects).
pub(crate) async fn manageable_operating_companies(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<Vec<bilibi_company::OperatingCompany>> {
    let selectable: std::collections::HashSet<i64> = bilibi_company::Directory
        .selectable(
            client,
            scope,
            crate::DESK_MANAGE,
            OrganisationSearch::text("").limit(500),
        )
        .await?
        .into_iter()
        .map(|company| company.id.get())
        .collect();
    if selectable.is_empty() {
        return Ok(Vec::new());
    }
    Ok(bilibi_company::writable_operating_companies(client, scope)
        .await?
        .into_iter()
        .filter(|company| selectable.contains(&company.id))
        .collect())
}

/// The one archived guard every new desk passes, whichever path creates it
/// (assignment, a new account, provider provisioning): a desk is read access
/// to the company's records, so an archived company never takes a new one.
/// The company row is locked against a concurrent archive.
async fn writable(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    lock: bool,
) -> Result<()> {
    match bilibi_company::require_writable_in(client, tenant, company, lock).await {
        Ok(_) => Ok(()),
        Err(bilibi_company::WriteError::Access(error)) => Err(error),
        Err(_) => Err(Error::Forbidden),
    }
}

async fn write_record(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    company: i64,
    user_id: i64,
) -> Result<Value> {
    writable(tx.sql(), tenant, company, true).await?;
    if !bilibi_company::is_operating_in(tx.sql(), tenant, company).await? {
        return Err(Error::Forbidden);
    }
    let value = json!({"user_id": user_id, "company_id": company, "assigned": true});
    let result = value.clone();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let row = sql
                .query_opt(
                    "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES($1,$2,$3) ON CONFLICT(tenant_id,user_id,company_id) DO NOTHING RETURNING id",
                    &[&tenant, &user_id, &company],
                )
                .await?;
            let changes = row
                .into_iter()
                .map(|row| Change {
                    kind: "user.desk".into(),
                    id: row.get(0),
                    old: Value::Null,
                    new: value.clone(),
                })
                .collect();
            Ok((result, changes))
        })
    })
    .await
}

/// Rechecks workplace standing after deleting the desk because the removed
/// assignment itself may have kept a trading company open.
async fn remove_desk_in(
    tx: &mut MutationTransaction<'_>,
    service: &crate::UserService,
    scope: &Scope,
    company: OrganisationId,
    user_id: i64,
) -> Result<bool> {
    let tenant = scope.tenant();
    let company_id = company.get();
    let rows = tx
        .sql()
        .query(
            "SELECT id FROM user_desks WHERE tenant_id=$1 AND company_id=$2 AND user_id=$3 ORDER BY id FOR UPDATE",
            &[&tenant, &company_id, &user_id],
        )
        .await?;
    if rows.is_empty() {
        return Ok(false);
    }
    let can_use_all_desks = crate::desks_all::all_desks_enabled(tx.sql(), scope, user_id).await?
        && Directory
            .lookup(tx.sql(), scope, company)
            .await?
            .is_some_and(|company| !company.archived);
    let removed_desks: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute(
                "DELETE FROM user_desks WHERE tenant_id=$1 AND company_id=$2 AND user_id=$3",
                &[&tenant, &company_id, &user_id],
            )
            .await?;
            Ok((
                (),
                removed_desks
                    .into_iter()
                    .map(|id| Change {
                        kind: "user.desk".into(),
                        id,
                        old: json!({"user_id": user_id, "company_id": company_id}),
                        new: Value::Null,
                    })
                    .collect(),
            ))
        })
    })
    .await?;
    let operating = bilibi_company::is_operating_in(tx.sql(), tenant, company_id).await?;
    let removed = (!(can_use_all_desks && operating)).then_some(user_id);
    let mut affected = if operating {
        Vec::new()
    } else {
        closed_workplace(tx, scope, &service.sso_grants, company, removed).await?
    };
    if let Some(user) = removed {
        if operating {
            clear_lost_desk(tx, scope, &service.sso_grants, company, &[user]).await?;
        }
        affected.push(user);
    }
    end_lost_workplace_sessions(tx, scope, &service.sessions, affected).await?;
    Ok(true)
}

pub(crate) async fn staffed_workplaces(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    users: &[i64],
) -> Result<Vec<i64>> {
    Ok(client
        .query(
            "SELECT c.id FROM companies c WHERE c.tenant_id=$1 AND c.deleted_at IS NULL
             AND EXISTS(SELECT 1 FROM user_desks d JOIN users u ON u.tenant_id=d.tenant_id AND u.id=d.user_id
             WHERE d.tenant_id=c.tenant_id AND d.company_id=c.id AND d.user_id=ANY($2)
             AND u.kind='staff' AND u.deleted_at IS NULL)
             ORDER BY c.id",
            &[&scope.tenant(), &users],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}

pub(crate) async fn staffing_accounts(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
    users: &[i64],
) -> Result<Vec<i64>> {
    let mut accounts =
        bilibi_authz::grants::Grants::company_identity_role_holders(client, scope, companies)
            .await?;
    accounts.extend(
        client
            .query(
                "SELECT id FROM users WHERE tenant_id=$1 AND kind='staff' AND deleted_at IS NULL
         AND last_desk_id=ANY($2)",
                &[&scope.tenant(), &companies],
            )
            .await?
            .into_iter()
            .map(|row| row.get::<_, i64>(0)),
    );
    accounts.extend_from_slice(users);
    accounts.sort_unstable();
    accounts.dedup();
    Ok(accounts)
}

/// Lock credentials and sessions before companies and accounts. Reject a
/// newly affected company or account instead of taking a late lock out of order.
pub(crate) async fn lock_staffing_transition(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    sessions: &bilibi_session::Sessions,
    users: &[i64],
    target: Option<OrganisationId>,
) -> Result<Vec<OrganisationId>> {
    let sql = tx.sql();
    let tenant = scope.tenant();
    let workplaces = match target {
        Some(company) => vec![company.get()],
        None => staffed_workplaces(sql, scope, users).await?,
    };
    let accounts = staffing_accounts(sql, scope, &workplaces, users).await?;
    let credentials: Vec<_> = accounts.iter().map(|&user| (tenant, user)).collect();
    sessions
        .lock_plan_credentials(sql, &credentials, None)
        .await?;
    let mut companies = workplaces.clone();
    companies.extend(scope.current_company().map(OrganisationId::get));
    sql.query(
        "SELECT id FROM companies WHERE tenant_id=$1 AND id=ANY($2) ORDER BY id FOR NO KEY UPDATE",
        &[&tenant, &companies],
    )
    .await?;
    sql.query(
        "SELECT id FROM users WHERE tenant_id=$1 AND id=ANY($2) ORDER BY id FOR NO KEY UPDATE",
        &[&tenant, &accounts],
    )
    .await?;
    let new_workplace = target.is_none()
        && staffed_workplaces(sql, scope, users)
            .await?
            .iter()
            .any(|company| !workplaces.contains(company));
    let new_account = staffing_accounts(sql, scope, &workplaces, users)
        .await?
        .iter()
        .any(|user| accounts.binary_search(user).is_err());
    if new_workplace || new_account {
        return Err(Error::Conflict);
    }
    workplaces
        .into_iter()
        .map(|id| OrganisationId::new(id).map_err(|_| Error::Internal))
        .collect()
}

pub(crate) async fn end_unstaffed_workplaces(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    grants: &bilibi_authz::grants::Grants,
    sessions: &std::sync::Arc<bilibi_session::Sessions>,
    companies: Vec<OrganisationId>,
) -> Result<()> {
    let mut affected = Vec::new();
    for company in companies {
        if !bilibi_company::is_operating_in(tx.sql(), scope.tenant(), company.get()).await? {
            affected.extend(closed_workplace(tx, scope, grants, company, None).await?);
        }
    }
    end_lost_workplace_sessions(tx, scope, sessions, affected).await
}

async fn closed_workplace(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    grants: &bilibi_authz::grants::Grants,
    company: OrganisationId,
    removed: Option<i64>,
) -> Result<Vec<i64>> {
    let tenant = scope.tenant();
    let users: Vec<i64> = tx
        .sql()
        .query(
            "SELECT id FROM users WHERE tenant_id=$1 AND kind='staff' AND deleted_at IS NULL
         AND (all_desks OR id=$2) ORDER BY id",
            &[&tenant, &removed],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    clear_lost_desk(tx, scope, grants, company, &users).await
}

async fn clear_lost_desk(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    grants: &bilibi_authz::grants::Grants,
    company: OrganisationId,
    users: &[i64],
) -> Result<Vec<i64>> {
    let tenant = scope.tenant();
    let company_id = company.get();
    let remembered: Vec<i64> = tx
        .sql()
        .query(
            "SELECT id FROM users WHERE tenant_id=$1 AND id=ANY($2) AND last_desk_id=$3
         ORDER BY id",
            &[&tenant, &users, &company_id],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    if !remembered.is_empty() {
        tx.mutate(move |sql| Box::pin(async move {
            sql.execute(
                "UPDATE users SET last_desk_id=NULL WHERE tenant_id=$1 AND id=ANY($2) AND last_desk_id=$3",
                &[&tenant, &remembered, &company_id],
            ).await?;
            Ok(((), remembered.into_iter().map(|id| Change {
                kind: "user.desk_choice".into(),
                id,
                old: json!({"company_id": company_id}),
                new: json!({"company_id": null}),
            }).collect()))
        })).await?;
    }
    grants
        .revoke_company_identity_roles_in(tx, scope, company, users)
        .await
}

async fn end_lost_workplace_sessions(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    sessions: &std::sync::Arc<bilibi_session::Sessions>,
    mut users: Vec<i64>,
) -> Result<()> {
    users.sort_unstable();
    users.dedup();
    if users.is_empty() {
        return Ok(());
    }
    if users
        .iter()
        .any(|&user| crate::desks_all::viewed_through(scope, user))
    {
        return Err(Error::Refused(
            "Stop viewing as someone else before removing workplace access for this account."
                .into(),
        ));
    }
    let mut ended = Vec::new();
    for user in users {
        let revoked = if user == scope.user() && scope.principal().is_none() {
            sessions.revoke_others(tx, scope).await?
        } else {
            sessions.revoke(tx, user, None).await?
        };
        ended.extend(revoked);
    }
    let sessions = sessions.clone();
    tx.after_commit(move || sessions.announce(ended));
    Ok(())
}

impl crate::UserService {
    /// Desk counts per tenant for the platform operator's tenant directory.
    /// Counts only: no name or record leaves a tenant. Operator standing and
    /// the tenant-list capability are proved here, so the cross-tenant read is
    /// explicit.
    pub async fn tenant_desk_counts(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        tenants: &[i64],
    ) -> Result<std::collections::HashMap<i64, i64>> {
        bilibi_authz::authorize_operator(client, scope, bilibi_tenancy::LIST).await?;
        let rows = client
            .query(
                &format!("SELECT d.tenant_id, count(*) FROM {LIVE_DESKS} d WHERE d.tenant_id = ANY($1) GROUP BY d.tenant_id"),
                &[&tenants],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    }

    /// Shared desk write used by the reviewed operation on its audited transaction.
    pub async fn set_desk_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        user_id: i64,
        assigned: bool,
    ) -> Result<Value> {
        self.change_desk_in(tx, scope, company, user_id, assigned, false)
            .await
    }

    pub(crate) async fn change_desk_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        user_id: i64,
        assigned: bool,
        if_missing: bool,
    ) -> Result<Value> {
        let target = OrganisationId::new(company).map_err(|_| Error::Invalid)?;
        if assigned {
            if scope.user() == user_id {
                self.sessions
                    .lock_account_credentials(tx.sql(), scope.tenant(), user_id)
                    .await?;
            }
            bilibi_company::lock_work_context_and_target(tx.sql(), scope, target).await?;
        } else {
            lock_staffing_transition(tx, scope, &self.sessions, &[user_id], Some(target)).await?;
        }
        let live = self.authentication.reprove(tx.sql(), scope).await?;
        check(
            tx.sql(),
            &live,
            company,
            user_id,
            true,
            assigned,
            if_missing,
        )
        .await?;
        let result = if assigned {
            if live.user() == user_id {
                if let Some(current) = live.current_company() {
                    self.sessions
                        .pin_default_company(tx.sql(), &live, current.get())
                        .await?;
                }
            }
            write_in(tx, &live, company, user_id).await?
        } else {
            let removed = remove_desk_in(tx, self, &live, target, user_id).await?;
            if !removed {
                return Err(Error::Invalid);
            }
            json!({"user_id": user_id, "company_id": company, "assigned": false})
        };
        Ok(result)
    }

    pub async fn set_desk(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        user_id: i64,
        assigned: bool,
    ) -> Result<Value> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("user.desk.set"))
            .await?;
        let result = self
            .set_desk_in(&mut tx, scope, company, user_id, assigned)
            .await?;
        tx.commit().await?;
        Ok(result)
    }
}
