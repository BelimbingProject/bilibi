//! Staff desks: an extension to Core User's account panels and
//! Core Company's directory. One operation serves company, person and agents.
use crate::identity::{read_account, save_links_keeping, Account, AccountLinks};
use bilibi_affiliation::{AffiliationInput, EffectiveDates};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_person::{PersonInput, PersonKind};
use bilibi_tenancy::{OrganisationDirectory, OrganisationSearch, ProofClient, ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

impl bilibi_company::WorkAccess for crate::UserService {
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
    fn companies<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Vec<OrganisationId>> {
        Box::pin(async move {
            if scope.actor().kind() != bilibi_tenancy::AccountKind::Staff {
                return Ok(Vec::new());
            }
            let Some(person) = scope.actor().person() else {
                return Ok(Vec::new());
            };
            let row=client.query_opt("SELECT ARRAY(SELECT company_id FROM user_desks WHERE tenant_id=$1 AND person_id=$2)", &[&scope.tenant(), &person.get()]).await?.ok_or(Error::Internal)?;
            row.get::<_, Vec<i64>>(0)
                .into_iter()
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
        Box::pin(async move {
            if scope.actor().kind() != bilibi_tenancy::AccountKind::Staff {
                return Ok(false);
            }
            let Some(person) = scope.actor().person() else {
                return Ok(false);
            };
            let mode = client
                .query_opt("SHOW transaction_read_only", &[])
                .await?
                .ok_or(Error::Internal)?;
            let sql = if mode.get::<_, &str>(0) == "on" {
                "SELECT id FROM user_desks WHERE tenant_id=$1 AND person_id=$2 AND company_id=$3"
            } else {
                "SELECT id FROM user_desks WHERE tenant_id=$1 AND person_id=$2 AND company_id=$3 FOR KEY SHARE"
            };
            Ok(client
                .query_opt(sql, &[&scope.tenant(), &person.get(), &company.get()])
                .await?
                .is_some())
        })
    }
}
/// The desks that are counted and listed: at a live company, of a live Person
/// with a staff account that is not removed.
pub(crate) const LIVE_DESKS: &str = "(SELECT d.id,d.tenant_id,d.person_id,d.company_id,p.name AS person_name,c.name AS company_name FROM user_desks d JOIN persons p ON p.tenant_id=d.tenant_id AND p.id=d.person_id AND p.retired_at IS NULL JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id AND c.deleted_at IS NULL WHERE EXISTS(SELECT 1 FROM users u WHERE u.tenant_id=d.tenant_id AND u.person_id=d.person_id AND u.kind='staff' AND u.deleted_at IS NULL))";

/// Owner checks shared by preview and commit; the latter locks the company
/// and person so retirement or archival cannot race the assignment. A desk is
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
    person: i64,
    lock: bool,
    assigned: bool,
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
    check_person(client, scope, person, lock, assigned).await?;
    // A write that changes nothing fails at commit as a bare Invalid, so
    // preview and commit both say why here.
    let held = has_desk(client, scope.tenant(), company, person).await?;
    if assigned && held {
        return Err(already_seated());
    }
    if !assigned {
        if !held {
            return Err(Error::Refused(
                "This person has no desk in that company.".into(),
            ));
        }
        let last: bool = client.query_one(
            "SELECT NOT EXISTS(SELECT 1 FROM user_desks d JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id WHERE d.tenant_id=$1 AND d.person_id=$2 AND d.company_id<>$3 AND c.deleted_at IS NULL)",
            &[&scope.tenant(), &person, &company],
        ).await?.get(0);
        if last {
            return Err(Error::Refused(
                "Assign another desk before removing this one.".into(),
            ));
        }
    }
    Ok(())
}
fn already_seated() -> Error {
    Error::Refused("This person already has a desk in that company.".into())
}
async fn has_desk(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: i64,
    person: i64,
) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=$1 AND company_id=$2 AND person_id=$3)",
            &[&tenant, &company, &person],
        )
        .await?
        .get(0))
}
/// The Person half of a desk check: a live Person of a live staff account, and
/// never the caller removing their own desk. Shared with a preview whose
/// company is still a same-plan reference.
pub(crate) async fn check_person(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    person: i64,
    lock: bool,
    assigned: bool,
) -> Result<()> {
    let suffix = if lock { " FOR UPDATE OF p" } else { "" };
    client.query_opt(&format!("SELECT p.id FROM persons p WHERE p.tenant_id=$1 AND p.id=$2 AND p.retired_at IS NULL AND EXISTS(SELECT 1 FROM users u WHERE u.tenant_id=p.tenant_id AND u.person_id=p.id AND u.kind='staff' AND u.deleted_at IS NULL){suffix}"), &[&scope.tenant(), &person]).await?.ok_or(Error::NotFound)?;
    if !assigned && scope.actor().person().map(|own| own.get()) == Some(person) {
        return Err(Error::Refused(
            "You cannot remove your own desk; ask another desk manager.".into(),
        ));
    }
    Ok(())
}
pub(crate) async fn write_in(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    company: i64,
    person: i64,
) -> Result<Value> {
    write_record(tx, scope.tenant(), company, person).await
}
/// System provisioning is already authorized by the locked SSO/SCIM connection.
/// It creates the first desk in the same transaction as that new account.
pub(crate) async fn provision_in(
    tx: &mut MutationTransaction<'_>,
    company: i64,
    person: i64,
) -> Result<Value> {
    if tx.context().actor.kind != "system" {
        return Err(Error::Forbidden);
    }
    write_record(tx, tx.context().tenant, company, person).await
}
/// A Person just linked to a staff account takes a desk in the tenant's sole
/// company that can take one, unless they already have a desk. With several
/// companies, someone has to choose.
pub(crate) async fn seat_sole_in(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    person: i64,
) -> Result<()> {
    let Some(company) = crate::invitation_company::sole_company(tx.sql(), tenant).await? else {
        return Ok(());
    };
    if !seated(tx.sql(), tenant, person).await? {
        write_record(tx, tenant, company, person).await?;
    }
    Ok(())
}
/// Whether the Person has a desk at a company that still exists.
async fn seated(client: &(impl GenericClient + Sync), tenant: i64, person: i64) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_desks d JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id AND c.deleted_at IS NULL WHERE d.tenant_id=$1 AND d.person_id=$2)",
            &[&tenant, &person],
        )
        .await?
        .get(0))
}
/// Whether giving `person` a desk is the signed-in person taking their own
/// first reachable one. It changes the identity the write runs as, so it is a
/// write of its own (`WriteHandler::begins_caller_workplace`).
pub(crate) async fn is_own_first(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    person: i64,
) -> Result<bool> {
    Ok(scope.actor().person().map(|own| own.get()) == Some(person)
        && (scope.current_company().is_none() || !seated(client, scope.tenant(), person).await?))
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
/// Preview checks for giving a desk to a staff account by `user_id`, including
/// provisioning a fresh Person when the account has none linked yet.
pub(crate) async fn check_staff_desk(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company: i64,
    user_id: i64,
) -> Result<()> {
    bilibi_company::authorize_target(client, scope, company, crate::DESK_MANAGE).await?;
    writable(client, scope.tenant(), company, false).await?;
    require_operating(client, scope.tenant(), company).await?;
    if let Some(person) = check_staff_account(client, scope, user_id, Some(company)).await? {
        if has_desk(client, scope.tenant(), company, person).await? {
            return Err(already_seated());
        }
    }
    Ok(())
}
/// The account half of a staff desk check: an existing staff account, its
/// Person when linked (a live staff Person), and for an unlinked one
/// [`check_unlinked`]. `company` is `None` while it is still a same-plan
/// reference. Returns the linked Person, if any.
pub(crate) async fn check_staff_account(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
    company: Option<i64>,
) -> Result<Option<i64>> {
    let account = staff_account(client, scope, user_id, false).await?;
    if let Some(person) = account.links.person {
        check_person(client, scope, person.get(), false, true).await?;
        return Ok(Some(person.get()));
    }
    check_unlinked(client, scope, user_id, company).await?;
    Ok(None)
}
/// The staff account a desk is for. One whose invitation is still open has no
/// sign-in yet, so it is refused with that reason.
async fn staff_account(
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
/// Who may give an account with no Person its first desk, which creates that
/// Person: the holder of `admin.user.update`, for themselves or for someone
/// they do not rank below. The platform operator on the tenant's setup
/// (ADR 36) holds no account update there and may seat only their own sign-in
/// ([`check_setup_owner`]).
async fn check_unlinked(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
    company: Option<i64>,
) -> Result<()> {
    crate::accounts::reject_impersonation(scope)
        .map_err(|error| Error::Refused(error.to_string()))?;
    if let Some(operator) = scope.setup_operator() {
        return check_setup_owner(client, scope, operator, user_id, company).await;
    }
    bilibi_authz::authorize_key(client, scope, crate::contributions::UPDATE).await?;
    if scope.user() != user_id
        && bilibi_authz::holds_owner_authority(client, scope, user_id).await?
    {
        return Err(Error::Refused(crate::AccountError::Outranked.to_string()));
    }
    Ok(())
}
/// The operator seats the membership their own sign-in holds in this tenant,
/// as its first owner or as staff since its creation, in its primary company: what opening the tenant in
/// the browser does (`UserService::seat_first_entry_in`). Nobody else's
/// account, an owner added with another operator's sign-in included.
async fn check_setup_owner(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    operator: &Scope,
    user_id: i64,
    company: Option<i64>,
) -> Result<()> {
    let first = client
        .query_opt(
            "SELECT c.id,c.name,b.seated FROM (SELECT tenant_id,user_id,company_id,true AS seated FROM user_tenant_owner_bootstraps WHERE invitation_id IS NULL
                 UNION ALL SELECT j.tenant_id,j.user_id,j.company_id,EXISTS (SELECT 1 FROM authz_roles_for(j.tenant_id,j.user_id,NULL) p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id
                     WHERE r.is_system AND r.code=$5 AND p.company_id IS NULL AND p.via IS NULL) FROM user_operator_joins j) b
             JOIN users u ON u.tenant_id=b.tenant_id AND u.id=b.user_id AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL
             JOIN users own ON own.identity_id=u.identity_id AND own.tenant_id=$3 AND own.id=$4 AND own.status='active' AND own.deleted_at IS NULL
             JOIN companies c ON c.tenant_id=b.tenant_id AND c.id=b.company_id AND c.deleted_at IS NULL
             WHERE b.tenant_id=$1 AND b.user_id=$2",
            &[
                &scope.tenant(),
                &user_id,
                &operator.tenant(),
                &operator.user(),
                &bilibi_authz::STAFF_ROLE,
            ],
        )
        .await?
        .ok_or_else(|| {
            Error::Refused(
                "From here you can give a first desk only to your own sign-in. This person gets theirs when they first open the tenant, or from an administrator there."
                    .into(),
            )
        })?;
    // The same rule as the first visit: staff whose Staff role the tenant has
    // taken away get a desk only from an administrator there.
    if !first.get::<_, bool>(2) {
        return Err(Error::Refused(
            "Your account there no longer has the Staff role. An administrator of that tenant decides on your desk."
                .into(),
        ));
    }
    if company.is_some_and(|company| company != first.get::<_, i64>(0)) {
        return Err(Error::Refused(format!(
            "Your first desk there is in {}. Give that one first, then add other companies.",
            first.get::<_, String>(1)
        )));
    }
    Ok(())
}
/// Maps a `bilibi_person::WriteError` inside a desk-assignment transaction.
fn person_write_error(error: bilibi_person::WriteError) -> Error {
    match error {
        bilibi_person::WriteError::Backend(error) => error,
        _ => Error::Invalid,
    }
}
/// Provisions a fresh Person for an unlinked staff account inside the acting
/// desk manager's audited transaction. Never claims an existing contact by
/// email; [`check_unlinked`] has admitted the caller, and
/// `PersonService::provision_for_staff_desk_in` checks its capabilities.
async fn provision_person_in(
    service: &crate::UserService,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    name: &str,
    email: &str,
) -> Result<PersonId> {
    Ok(service
        .persons
        .provision_for_staff_desk_in(
            tx,
            scope,
            &PersonInput {
                name: crate::invitation_company::contact_name(name),
                kind: PersonKind::Human,
                email: Some(email.to_owned()),
                phone: None,
            },
        )
        .await
        .map_err(person_write_error)?
        .id)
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
    person: i64,
) -> Result<Value> {
    writable(tx.sql(), tenant, company, true).await?;
    let value = json!({"person_id":person,"company_id":company,"assigned":true});
    let result = value.clone();
    tx.mutate(move |sql| Box::pin(async move {
        let row = sql.query_opt("INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES($1,$2,$3) ON CONFLICT(tenant_id,person_id,company_id) DO NOTHING RETURNING id", &[&tenant,&person,&company]).await?;
        let changes = row.into_iter().map(|row| Change {kind:"user.desk".into(), id:row.get(0), old:Value::Null, new:value.clone()}).collect();
        Ok((result,changes))
    })).await
}

/// Removes one person's desk at `company`: that company's provider-sourced
/// roles for the person's accounts are revoked and their sessions end in the
/// same transaction. `false` when the person had no desk there.
async fn remove_desk_in(
    tx: &mut MutationTransaction<'_>,
    service: &crate::UserService,
    scope: &Scope,
    company: OrganisationId,
    person: i64,
) -> Result<bool> {
    let tenant = scope.tenant();
    let company_id = company.get();
    let rows = tx
        .sql()
        .query(
            "SELECT id FROM user_desks WHERE tenant_id=$1 AND company_id=$2 AND person_id=$3 ORDER BY id FOR UPDATE",
            &[&tenant, &company_id, &person],
        )
        .await?;
    if rows.is_empty() {
        return Ok(false);
    }
    let removed_desks: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
    tx.mutate(move |sql| Box::pin(async move {
        sql.execute("DELETE FROM user_desks WHERE tenant_id=$1 AND company_id=$2 AND person_id=$3", &[&tenant,&company_id,&person]).await?;
        sql.execute("UPDATE users SET last_desk_id=NULL WHERE tenant_id=$1 AND person_id=$2 AND last_desk_id=$3", &[&tenant,&person,&company_id]).await?;
        Ok(((),removed_desks.into_iter().map(|id| Change {kind:"user.desk".into(),id,old:json!({"person_id":person,"company_id":company_id}),new:Value::Null}).collect()))
    })).await?;
    let users: Vec<i64> = tx
        .sql()
        .query(
            "SELECT id FROM users WHERE tenant_id=$1 AND person_id=$2 AND kind='staff' AND deleted_at IS NULL ORDER BY id FOR UPDATE",
            &[&tenant, &person],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    service
        .sso_grants
        .revoke_company_identity_roles_in(tx, scope, company, &users)
        .await?;
    let mut ended = Vec::new();
    for user in users {
        ended.extend(service.sessions.revoke(tx, user, None).await?);
    }
    let sessions = service.sessions.clone();
    tx.after_commit(move || sessions.announce(ended));
    Ok(true)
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
        person: i64,
        assigned: bool,
    ) -> Result<Value> {
        let target = OrganisationId::new(company).map_err(|_| Error::Invalid)?;
        bilibi_company::lock_work_context_and_target(tx.sql(), scope, target).await?;
        let live = self.authentication.reprove(tx.sql(), scope).await?;
        check(tx.sql(), &live, company, person, true, assigned).await?;
        let result = if assigned {
            if live.actor().person().map(|own| own.get()) == Some(person) {
                if let Some(current) = live.current_company() {
                    self.sessions
                        .pin_default_company(tx.sql(), &live, current.get())
                        .await?;
                }
            }
            write_in(tx, &live, company, person).await?
        } else {
            let removed = remove_desk_in(tx, self, &live, target, person).await?;
            if !removed {
                return Err(Error::Invalid);
            }
            json!({"person_id":person,"company_id":company,"assigned":false})
        };
        Ok(result)
    }
    /// Gives a desk to a staff account by `user_id` inside the caller's audited
    /// transaction. When the account has no linked Person yet, provisions a
    /// fresh Person in the same transaction (never claiming an existing contact
    /// by email). That account may be the caller's own, or the owner account
    /// the platform operator's own sign-in holds in a tenant it sets up.
    pub async fn set_staff_desk_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        user_id: i64,
    ) -> Result<Value> {
        let target = OrganisationId::new(company).map_err(|_| Error::Invalid)?;
        // Canonical lock order: Credentials -> Sessions -> Company -> Person -> User.
        self.sessions
            .lock_account_credentials(tx.sql(), scope.tenant(), user_id)
            .await?;
        bilibi_company::lock_work_context_and_target(tx.sql(), scope, target).await?;
        let live = self.authentication.reprove(tx.sql(), scope).await?;
        bilibi_company::authorize_target(tx.sql(), &live, company, crate::DESK_MANAGE).await?;
        writable(tx.sql(), live.tenant(), company, true).await?;
        require_operating(tx.sql(), live.tenant(), company).await?;
        let account = staff_account(tx.sql(), &live, user_id, true).await?;
        let person = if let Some(person) = account.links.person {
            check(tx.sql(), &live, company, person.get(), true, true).await?;
            if live.actor().person() == Some(person) {
                if let Some(current) = live.current_company() {
                    self.sessions
                        .pin_default_company(tx.sql(), &live, current.get())
                        .await?;
                }
            }
            person
        } else {
            check_unlinked(tx.sql(), &live, user_id, Some(company)).await?;
            let person =
                provision_person_in(self, tx, &live, &account.name, &account.email).await?;
            let setup = live.setup_operator().is_some();
            if setup {
                self.affiliations
                    .provision_for_setup_desk_in(
                        tx,
                        &live,
                        &AffiliationInput {
                            person_id: person,
                            organisation_id: target,
                            title: None,
                            work_email: None,
                            work_phone: None,
                            dates: EffectiveDates::new(None, None).map_err(|_| Error::Internal)?,
                        },
                    )
                    .await?;
            }
            save_links_keeping(
                self,
                tx,
                account.id,
                account.links,
                AccountLinks {
                    person: Some(person),
                },
                // Taking one's own first desk does not end the session or AI
                // connection that takes it.
                (!setup && live.user() == user_id).then_some(scope),
            )
            .await?;
            person
        };
        write_in(tx, &live, company, person.get()).await?;
        Ok(
            json!({"user_id": user_id, "person_id": person.get(), "company_id": company, "assigned": true}),
        )
    }
    pub async fn set_desk(
        &self,
        db: &mut Db,
        scope: &Scope,
        company: i64,
        person: i64,
        assigned: bool,
    ) -> Result<Value> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("user.desk.set"))
            .await?;
        let result = self
            .set_desk_in(&mut tx, scope, company, person, assigned)
            .await?;
        tx.commit().await?;
        Ok(result)
    }
}
