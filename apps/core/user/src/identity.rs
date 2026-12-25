//! The account binder (K9): the one place an account becomes a Core identity.
//! A staff account belongs to its tenant and optionally names a Person; desks
//! supply its workplaces separately. A customer account may additionally name
//! a business affiliation and company (ADR 16). Every authentication re-proves
//! the stored identity through its owners' public reads, so browser and agent
//! requests carry the same actor facets. Nothing here grants a capability.
use crate::{
    contributions::{LIST, UPDATE, VIEW},
    password, CredentialError, UserService,
};
use bilibi_affiliation::identity::account_standing as affiliation_standing;
use bilibi_company::{account_eligibility, AccountEligibility};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_party_ids::{AffiliationId, OrganisationId, PersonId};
use bilibi_person::account_standing as person_standing;
use bilibi_security::{AccountIdentity, ActorVerifier, ProofClient, ProofFuture, Scope};
use bilibi_tenancy::{AccountKind, SignInEvidence};
use serde::Serialize;
use serde_json::json;
use tokio_postgres::{GenericClient, Row};

/// The account's party links as stored: owner output, never request input.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct AccountLinks {
    pub person: Option<PersonId>,
}
impl AccountLinks {
    fn from_row(row: &Row, first: usize) -> Result<Self> {
        let id = |index: usize| -> Result<Option<i64>> { Ok(row.get(index)) };
        Ok(Self {
            person: id(first)?
                .map(PersonId::new)
                .transpose()
                .map_err(|_| Error::Internal)?,
        })
    }
    fn json(&self) -> serde_json::Value {
        json!({
            "person_id": self.person.map(PersonId::get),
        })
    }
}

/// One account as an administrator reads it (`accounts.rs` composes its page
/// from this). `version` is what an inline edit carries back; a stale one is
/// refused.
#[derive(Clone, Debug, Serialize)]
pub struct Account {
    #[serde(skip)]
    pub(crate) identity_id: i64,
    #[serde(skip)]
    pub(crate) identity_active: bool,
    pub id: i64,
    pub name: String,
    pub email: String,
    pub status: String,
    pub email_verified: bool,
    pub email_verified_at: Option<std::time::SystemTime>,
    pub links: AccountLinks,
    pub version: i64,
    pub created_at: std::time::SystemTime,
    pub updated_at: std::time::SystemTime,
}

/// Why a live, correctly authenticated account still may not act.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Freeze {
    /// A business customer's affiliation company is archived: final.
    /// The portal sign-in page names this one.
    CompanyArchived,
    /// The account no longer stands on a live identity: its Person retired,
    /// or a customer's business affiliation no longer stands.
    Identity,
}
/// The authentication-edge answer for one account id.
pub enum Standing {
    Live(AccountIdentity),
    /// No active, undeleted account with that id in that tenant.
    Unknown,
    Frozen(Freeze),
}

/// Re-proves the account and each stored link through its owner, on the
/// caller's connection, before any Scope exists. Called on every session
/// check and bearer proof (through [`AccountVerifier`]), at sign-in and when a
/// reset link is issued or redeemed. The result is read afresh each time and
/// never written back as a derived account status.
pub async fn standing(client: &dyn ProofClient, tenant: i64, user: i64) -> Result<Standing> {
    if tenant <= 0 || user <= 0 {
        return Ok(Standing::Unknown);
    }
    let Some(row) = client
        .query_opt(
            "SELECT u.name,COALESCE(u.work_email,i.email),u.person_id,u.affiliation_id,u.organisation_id,u.kind FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.deleted_at IS NULL AND i.status='active' WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL AND u.status='active' AND NOT EXISTS(SELECT 1 FROM user_scim_users s WHERE s.tenant_id=u.tenant_id AND s.user_id=u.id AND NOT s.active)",
            &[&tenant, &user],
        )
        .await?
    else {
        return Ok(Standing::Unknown);
    };
    let links = AccountLinks::from_row(&row, 2)?;
    let kind = AccountKind::parse(row.get(5)).ok_or(Error::Internal)?;
    let organisation = row
        .get::<_, Option<i64>>(4)
        .map(OrganisationId::new)
        .transpose()
        .map_err(|_| Error::Internal)?;
    let affiliation = row
        .get::<_, Option<i64>>(3)
        .map(AffiliationId::new)
        .transpose()
        .map_err(|_| Error::Internal)?;
    if let Some(organisation) = organisation.filter(|_| kind == AccountKind::Customer) {
        match account_eligibility(client, tenant, organisation).await? {
            AccountEligibility::Eligible => {}
            AccountEligibility::Archived => return Ok(Standing::Frozen(Freeze::CompanyArchived)),
            AccountEligibility::Missing => return Ok(Standing::Frozen(Freeze::Identity)),
        }
    }
    if let Some(affiliation) = affiliation.filter(|_| kind == AccountKind::Customer) {
        // The stored endpoints are what the foreign key guarantees; an
        // unlinked affiliation no longer proves the organisation facet.
        match affiliation_standing(client, tenant, affiliation).await? {
            Some((person, company))
                if Some(person) == links.person && Some(company) == organisation => {}
            _ => return Ok(Standing::Frozen(Freeze::Identity)),
        }
        // A business customer stands only while its affiliation is in effect
        // by its dates (ADR 16); staff keep the linked check above alone.
        if kind == AccountKind::Customer
            && !bilibi_affiliation::identity::current(client, tenant, affiliation).await?
        {
            return Ok(Standing::Frozen(Freeze::Identity));
        }
    }
    if let Some(person) = links.person {
        if !person_standing(client, tenant, person).await? {
            return Ok(Standing::Frozen(Freeze::Identity));
        }
    }
    Ok(Standing::Live(AccountIdentity {
        name: row.get(0),
        email: row.get(1),
        person: links.person,
        organisation: organisation.filter(|_| kind == AccountKind::Customer),
        affiliation: affiliation.filter(|_| kind == AccountKind::Customer),
        kind,
    }))
}

/// The one `ActorVerifier` bound into `base/tenancy.authentication`: it
/// answers every session check, live refresh and bearer proof with the same
/// [`standing`], so the sealed actor's facets are identical whichever edge
/// authenticated the request. A frozen account is indistinguishable from an
/// unknown one here; sign-in names the reason before a session exists.
pub struct AccountVerifier;
impl ActorVerifier for AccountVerifier {
    fn verify<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        tenant: i64,
        user: i64,
    ) -> ProofFuture<'a, AccountIdentity> {
        Box::pin(async move {
            match standing(client, tenant, user).await? {
                Standing::Live(identity) => Ok(identity),
                Standing::Unknown | Standing::Frozen(_) => Err(Error::Unauthorized),
            }
        })
    }
    fn hold_customer<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        tenant: i64,
        user: i64,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            tx.query_opt(
                "SELECT u.id FROM users u JOIN user_identities i ON i.id=u.identity_id
                 WHERE u.tenant_id=$1 AND u.id=$2
                   AND u.kind='customer' AND u.status='active' AND u.deleted_at IS NULL
                   AND i.kind='customer' AND i.status='active' AND i.deleted_at IS NULL
                 FOR SHARE OF u,i",
                &[&tenant, &user],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
            Ok(())
        })
    }
    fn lock_owner<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        tenant: i64,
        user: i64,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            // A writable transaction holds the receipt until its
            // owner-authorized work ends.
            bilibi_tenancy::held_row(
                client,
                "SELECT id FROM user_bootstrap WHERE id=1 AND tenant_id=$1 AND user_id=$2",
                "FOR SHARE",
                &[&tenant, &user],
            )
            .await?
            .ok_or(Error::Forbidden)?;
            Ok(())
        })
    }
    /// One read under the same standing rule as the staff search.
    fn live_staff<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        tenant: i64,
        accounts: &'a [i64],
    ) -> ProofFuture<'a, Vec<i64>> {
        Box::pin(crate::staff_choices::live_staff(client, tenant, accounts))
    }
    /// The chosen workplace is proved through Core Company's work-access seam:
    /// live and assigned as an explicit desk on this connection. An archived
    /// desk qualifies (read-only); the default desk prefers an unarchived one.
    fn reaches_company<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        company: OrganisationId,
    ) -> ProofFuture<'a, bool> {
        Box::pin(bilibi_company::reachable(client, scope, company))
    }
    /// The policy covers people linked to an enabled connection that requires
    /// company sign-in, except its emergency administrator. A browser session
    /// passes with a live external session; an AI connection passes with the
    /// link it was approved under while that link still exists.
    fn satisfies_sign_in<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        company: OrganisationId,
        evidence: SignInEvidence<'a>,
    ) -> ProofFuture<'a, bool> {
        let (session, link) = match evidence {
            SignInEvidence::Session(hash) => (Some(hash), None),
            SignInEvidence::Connection(link) => (None, link),
        };
        Box::pin(async move {
            let row = client.query_opt("SELECT NOT EXISTS(SELECT 1 FROM user_identity_providers p WHERE p.tenant_id=$1 AND p.company_id=$3 AND p.enabled AND p.enforce_sso AND p.break_glass_user IS DISTINCT FROM $2 AND EXISTS(SELECT 1 FROM user_external_identities i WHERE i.tenant_id=p.tenant_id AND i.provider_id=p.id AND i.user_id=$2)) OR EXISTS(SELECT 1 FROM user_external_sessions e JOIN user_identity_providers p ON p.tenant_id=e.tenant_id AND p.id=e.provider_id AND p.company_id=$3 AND p.enabled JOIN user_external_identities i ON i.tenant_id=e.tenant_id AND i.provider_id=e.provider_id AND i.user_id=e.user_id AND i.subject=e.subject WHERE e.tenant_id=$1 AND e.user_id=$2 AND e.session_hash=$4) OR EXISTS(SELECT 1 FROM user_external_identities i JOIN user_identity_providers p ON p.tenant_id=i.tenant_id AND p.id=i.provider_id AND p.company_id=$3 AND p.enabled WHERE i.tenant_id=$1 AND i.user_id=$2 AND i.id=$5)", &[&scope.tenant(), &scope.user(), &company.get(), &session, &link]).await?.ok_or(Error::Internal)?;
            Ok(row.get(0))
        })
    }
    fn company_name<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        company: OrganisationId,
    ) -> ProofFuture<'a, String> {
        Box::pin(async move {
            Ok(client
                .query_opt(
                    "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2",
                    &[&scope.tenant(), &company.get()],
                )
                .await?
                .ok_or(Error::Internal)?
                .get(0))
        })
    }
    fn default_company<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
    ) -> ProofFuture<'a, Option<OrganisationId>> {
        Box::pin(async move {
            let primary = bilibi_company::primary_company(client, scope.tenant())
                .await
                .ok()
                .flatten()
                .map(|company| company.id.get());
            let row = client
                .query_opt(
                    "SELECT ARRAY(
                         SELECT d.company_id
                         FROM user_desks d
                         JOIN users u ON u.tenant_id=d.tenant_id AND u.person_id=d.person_id AND u.id=$2
                         JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id
                         WHERE d.tenant_id=$1 AND u.kind='staff' AND u.deleted_at IS NULL AND c.deleted_at IS NULL
                         ORDER BY c.status='archived',
                                  (d.company_id=u.last_desk_id) DESC NULLS LAST,
                                  (d.company_id=$3::bigint) DESC NULLS LAST,
                                  d.id
                     )",
                    &[&scope.tenant(), &scope.user(), &primary],
                )
                .await?
                .ok_or(Error::Internal)?;
            for id in row.get::<_, Vec<i64>>(0) {
                let company = OrganisationId::new(id).map_err(|_| Error::Internal)?;
                let default = if scope.is_ai_connection() {
                    bilibi_company::reachable(client, scope, company).await?
                } else {
                    bilibi_tenancy::reaches_work_company(client, scope, company).await?
                };
                if default {
                    return Ok(Some(company));
                }
            }
            Ok(None)
        })
    }
    fn confirm_password<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        tenant: i64,
        user: i64,
        password: &'a str,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            if password.len() > password::MAX_LENGTH {
                return Ok(false);
            }
            let stored: Option<String> = client.query_opt("SELECT i.password_hash FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.deleted_at IS NULL AND i.status='active' WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL AND u.status='active' AND NOT EXISTS(SELECT 1 FROM user_scim_users s WHERE s.tenant_id=u.tenant_id AND s.user_id=u.id AND NOT s.active)", &[&tenant,&user]).await?.map(|row| row.get(0));
            password::verify(password, stored.as_deref()).await
        })
    }
}

/// Which sign-in form a password came through (ADR 16): the staff form finds
/// staff accounts only, by an address unique across the installation; the
/// portal form finds the customers of the one tenant whose portal address the
/// customer opened. A customer's credentials at the staff form, or a staff
/// member's at the portal, are refused as a wrong password is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Audience {
    Staff,
    Customer { tenant: i64 },
}
impl Audience {
    pub(crate) fn kind(self) -> AccountKind {
        match self {
            Self::Staff => AccountKind::Staff,
            Self::Customer { .. } => AccountKind::Customer,
        }
    }
    /// The one tenant a customer form looks in; staff are found anywhere.
    pub(crate) fn tenant(self) -> Option<i64> {
        match self {
            Self::Staff => None,
            Self::Customer { tenant } => Some(tenant),
        }
    }
}

/// Sign-in: a staff email is unique platform-wide, so no tenant is
/// asked; a customer names its tenant through the portal address instead.
/// The password is verified first, at the same cost for an unknown address,
/// and only then is the account's standing judged, so a frozen account is
/// named only to someone holding its credential. A locked account
/// (`sign_in`) is refused like a wrong password, even with the right one, and
/// a wrong password while locked is not counted: this is the password step,
/// before any second-factor challenge.
pub(crate) async fn password_identity(
    db: &mut Db,
    users: &UserService,
    audience: Audience,
    target_tenant: Option<i64>,
    email: &str,
    password: &str,
) -> std::result::Result<(i64, i64, String), CredentialError> {
    let Ok(email) = crate::reset::normalize_email(email) else {
        users.count_unproved_sign_in(audience, "unknown_address");
        return Err(CredentialError::Rejected);
    };
    if password.len() > password::MAX_LENGTH {
        users.count_unproved_sign_in(audience, "password_too_long");
        return Err(CredentialError::Rejected);
    }
    let client = db.get().await.map_err(Error::from)?;
    let tenant = audience.tenant();
    let rows = client
        .query(
            "SELECT u.id,u.tenant_id,i.password_hash FROM user_identities i JOIN users u ON u.identity_id=i.id JOIN tenants t ON t.id=u.tenant_id LEFT JOIN platform_operator o ON o.singleton AND o.tenant_id=u.tenant_id WHERE lower(i.email)=$1 AND i.deleted_at IS NULL AND i.status='active' AND u.deleted_at IS NULL AND u.status='active' AND t.deleted_at IS NULL AND t.status='active' AND i.kind=$2 AND u.kind=$2 AND ($3::bigint IS NULL OR i.tenant_id=$3) AND ($4::bigint IS NULL OR u.tenant_id=$4) ORDER BY (u.tenant_id=i.last_tenant_id) DESC,(o.tenant_id IS NOT NULL) DESC,u.tenant_id",
            &[&email, &audience.kind().as_str(), &tenant, &target_tenant],
        )
        .await
        .map_err(Error::from)?;
    // An unknown account still pays for one verification.
    let stored: Option<String> = rows.first().map(|row| row.get(2));
    let matched = password::verify(password, stored.as_deref()).await?;
    let Some(first) = rows.first() else {
        users.count_unproved_sign_in(audience, "unknown_address");
        return Err(CredentialError::Rejected);
    };
    let (first_user, first_tenant): (i64, i64) = (first.get(0), first.get(1));
    let kind = crate::credential_attempts::Kind::SignIn;
    if crate::credential_attempts::locked(&**client, first_tenant, first_user, kind)
        .await?
        .is_some()
    {
        db.release();
        users.record_sign_in_refused_async(first_tenant, first_user, audience, "locked");
        return Err(CredentialError::Rejected);
    }
    if !matched {
        let limits = users.sign_in_limits(&**client).await?;
        db.release();
        // Counted after the answer: the audited writes (and at the limit
        // the lock and its notice) would otherwise make a wrong password on
        // a real address measurably slower than on an unknown one.
        let mail = users.reset_mail();
        users
            .background
            .spawn("counting a wrong password", move |mut db| async move {
                if let Err(error) = mail
                    .sign_in_failed(&mut db, first_tenant, first_user, limits)
                    .await
                {
                    bilibi_module_registry::server_log!(
                        Error,
                        "sign-in: a wrong password for user {first_user} was not counted: {error}"
                    );
                }
            });
        return Err(CredentialError::Rejected);
    }
    let mut chosen: Option<(i64, i64)> = None;
    let mut first_refusal: Option<(CredentialError, i64, i64, &'static str)> = None;
    for row in &rows {
        let (candidate_user, candidate_tenant): (i64, i64) = (row.get(0), row.get(1));
        match standing(&**client, candidate_tenant, candidate_user).await? {
            Standing::Live(_) => {}
            Standing::Frozen(Freeze::CompanyArchived) => {
                first_refusal.get_or_insert((
                    CredentialError::CompanyArchived,
                    candidate_tenant,
                    candidate_user,
                    "company_archived",
                ));
                continue;
            }
            Standing::Frozen(Freeze::Identity) | Standing::Unknown => {
                first_refusal.get_or_insert((
                    CredentialError::WorkspaceUnavailable,
                    candidate_tenant,
                    candidate_user,
                    "workspace_unavailable",
                ));
                continue;
            }
        }
        if audience == Audience::Staff {
            let scope = match users
                .authentication
                .authenticate(&**client, candidate_tenant, candidate_user, String::new())
                .await
            {
                Ok(scope) => scope,
                Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => {
                    first_refusal.get_or_insert((
                        CredentialError::WorkspaceUnavailable,
                        candidate_tenant,
                        candidate_user,
                        "workspace_unavailable",
                    ));
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !users.password_sso_allowed(&**client, &scope).await? {
                first_refusal.get_or_insert((
                    CredentialError::CompanySignInRequired,
                    candidate_tenant,
                    candidate_user,
                    "company_sign_in_required",
                ));
                continue;
            }
        }
        chosen = Some((candidate_tenant, candidate_user));
        break;
    }
    let Some((tenant, user)) = chosen else {
        return match first_refusal {
            Some((error, tenant, user, reason)) => {
                crate::door_audit::sign_in_refused(&**client, tenant, user, audience, reason).await;
                Err(error)
            }
            None => Err(CredentialError::Rejected),
        };
    };
    db.release();
    users.sign_in_passed(db, tenant, user, audience).await?;
    Ok((tenant, user, stored.ok_or(CredentialError::Rejected)?))
}

/// Why a link command did not happen. `Access` is an authorization denial,
/// an owner's refusal to prove the target (retired or protected Person) or a
/// database fault.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("Not found")]
    NotFound,
    #[error(transparent)]
    Access(#[from] Error),
}
const ACCOUNT_COLUMNS: &str = "u.id AS user_id,u.name,COALESCE(u.work_email,i.email) AS email,u.status,CASE WHEN u.work_email IS NULL THEN i.email_verified_at END AS email_verified_at,u.person_id,u.version,u.created_at,u.updated_at,i.id AS identity_id,i.status='active' AND i.deleted_at IS NULL AS identity_active";

fn account_from_row(row: &Row) -> Result<Account> {
    let email_verified_at: Option<std::time::SystemTime> = row.get(4);
    Ok(Account {
        identity_id: row.get(9),
        identity_active: row.get(10),
        id: row.get(0),
        name: row.get(1),
        email: row.get(2),
        status: row.get(3),
        email_verified: email_verified_at.is_some(),
        email_verified_at,
        links: AccountLinks::from_row(row, 5)?,
        version: row.get(6),
        created_at: row.get(7),
        updated_at: row.get(8),
    })
}

pub(crate) async fn read_account(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user: i64,
    lock: bool,
) -> Result<Option<Account>> {
    let sql = format!(
        "SELECT {ACCOUNT_COLUMNS} FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2 AND u.kind='staff' AND u.deleted_at IS NULL{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    client
        .query_opt(&sql, &[&scope.tenant(), &user])
        .await?
        .map(|row| account_from_row(&row))
        .transpose()
}

/// One page of the tenant's staff accounts with their Person links;
/// `admin.user.list`. Search matches a case-insensitive part of the name or
/// sign-in email. Every statement carries the tenant predicate.
pub(crate) async fn list_accounts_on(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    search: Option<&str>,
    page: i64,
    page_size: i64,
) -> Result<(Vec<Account>, i64)> {
    if search.is_some_and(|text| text.chars().count() > 255)
        || !(1..=1_000_000).contains(&page)
        || !(1..=100).contains(&page_size)
    {
        return Err(Error::Invalid);
    }
    bilibi_authz::authorize_key(client, scope, LIST).await?;
    let filter = "u.tenant_id=$1 AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL AND i.status='active' AND i.deleted_at IS NULL AND ($2::text IS NULL OR strpos(lower(u.name), lower($2))>0 OR strpos(lower(COALESCE(u.work_email,i.email)), lower($2))>0)";
    // One statement: the page and its total read the same snapshot, and an
    // out-of-range page still reports the total through the left join.
    let rows = client
        .query(
            &format!(
                "WITH filtered AS (SELECT {ACCOUNT_COLUMNS} FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE {filter}), total AS (SELECT count(*) AS total FROM filtered) SELECT p.*, t.total FROM total t LEFT JOIN LATERAL (SELECT * FROM filtered ORDER BY lower(name),user_id LIMIT $3 OFFSET $4) p ON true"
            ),
            &[
                &scope.tenant(),
                &search,
                &page_size,
                &((page - 1) * page_size),
            ],
        )
        .await?;
    let total = rows.first().map_or(0, |row| row.get("total"));
    let accounts = rows
        .iter()
        .filter(|row| row.get::<_, Option<i64>>("user_id").is_some())
        .map(account_from_row)
        .collect::<Result<Vec<_>>>()?;
    Ok((accounts, total))
}

/// Writes the Person link, audited as the account, and ends the account's
/// sessions and AI connections when that Person changes: its identity and desk
/// reach would otherwise be stale until their next check. `own` is the holder's
/// own request: when it gives the account its first Person, the AI connections
/// and the session that asked stay and take that Person. Replacing or clearing
/// a Person ends them whoever asks. Announced only after the commit.
pub(crate) async fn save_links_keeping(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    id: i64,
    before: AccountLinks,
    links: AccountLinks,
    own: Option<&Scope>,
) -> Result<AccountLinks> {
    let tenant = tx.context().tenant;
    tx
        .mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE users SET person_id=$3,last_desk_id=CASE WHEN person_id IS NOT DISTINCT FROM $3 THEN last_desk_id ELSE NULL END,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 AND kind='staff'",
                    &[
                        &tenant,
                        &id,
                        &links.person.map(PersonId::get),

                    ],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: "user".into(),
                        id,
                        old: before.json(),
                        new: links.json(),
                    }],
                ))
            })
        })
        .await?;
    let first = before.person.is_none() && links.person.is_some();
    let ended = if before.person != links.person {
        match own.filter(|_| first) {
            Some(scope) if scope.user() == id => {
                service.sessions.revoke_other_sessions(tx, scope).await?
            }
            Some(_) => return Err(Error::Invalid),
            None => service.sessions.revoke(tx, id, None).await?,
        }
    } else {
        Vec::new()
    };
    let sessions = service.sessions.clone();
    tx.after_commit(move || sessions.announce(ended));
    Ok(links)
}

async fn save_links(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    id: i64,
    before: AccountLinks,
    links: AccountLinks,
) -> Result<AccountLinks> {
    save_links_keeping(service, tx, id, before, links, None).await
}

/// Authorizes linking a Person to an account: AI Connect and non-Web callers
/// require `admin.person.list`, while a browser caller on an already-viewable
/// Contact (`admin.person.view`) or the Users picker (`admin.person.list`)
/// succeeds with either.
pub(crate) async fn authorize_person_link(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<()> {
    if scope.channel() == bilibi_tenancy::Channel::Web {
        match bilibi_authz::authorize_key(client, scope, bilibi_person::VIEW).await {
            Ok(()) => return Ok(()),
            Err(Error::Forbidden) => {}
            Err(error) => return Err(error),
        }
    }
    bilibi_authz::authorize_key(client, scope, bilibi_person::LIST).await
}

impl UserService {
    /// One account of the actor's tenant with its party links; `admin.user.view`.
    pub async fn account(&self, db: &Db, scope: &Scope, user: i64) -> Result<Account> {
        let client = db.get().await?;
        self.account_on(&**client, scope, user).await
    }

    pub(crate) async fn account_on(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        user: i64,
    ) -> Result<Account> {
        let scope = self.fresh(client, scope).await?;
        bilibi_authz::authorize_key(client, &scope, VIEW).await?;
        read_account(client, &scope, user, false)
            .await?
            .ok_or(Error::NotFound)
    }
    /// Refresh account/tenant eligibility without renewing idle sessions, as
    /// the other Core owners do; HTTP adapters validated the credential already.
    pub(crate) async fn fresh(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Scope> {
        // Keeps the impersonator and agent facet the edge sealed.
        self.authentication.reprove(client, scope).await
    }
    /// Names the Person a staff account signs in as. The Person owner proves
    /// and locks a live, non-system identity. Desks remain separate.
    pub async fn link_person(
        &self,
        db: &mut Db,
        scope: &Scope,
        user: i64,
        person: PersonId,
    ) -> std::result::Result<AccountLinks, LinkError> {
        self.set_person_link(db, scope, user, Some(person)).await
    }
    /// Initializes a new staff account's person and desk in the creator's transaction.
    pub(crate) async fn initialize_desk_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
        person: PersonId,
        company: OrganisationId,
    ) -> Result<AccountLinks> {
        self.initialize_desks_in(tx, scope, user, person, &[company])
            .await
    }
    /// Initializes a new staff account's person and one or more desks in the
    /// creator's transaction.
    pub(crate) async fn initialize_desks_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
        person: PersonId,
        companies: &[OrganisationId],
    ) -> Result<AccountLinks> {
        let row = tx
            .sql()
            .query_opt(
                "SELECT person_id FROM users WHERE tenant_id=$1 AND id=$2 AND kind='staff'
                 AND deleted_at IS NULL AND identity_id IS NOT NULL FOR UPDATE",
                &[&scope.tenant(), &user],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let before = AccountLinks::from_row(&row, 0)?;
        let links = AccountLinks {
            person: Some(person),
        };
        save_links(self, tx, user, before, links).await?;
        for company in companies {
            crate::desks::write_in(tx, scope, company.get(), person.get()).await?;
        }
        Ok(links)
    }
    /// Removes the staff account's Person link. Its sessions end because the
    /// identity and the desks reached through that Person have changed.
    pub async fn unlink(
        &self,
        db: &mut Db,
        scope: &Scope,
        user: i64,
    ) -> std::result::Result<AccountLinks, LinkError> {
        self.set_person_link(db, scope, user, None).await
    }

    async fn set_person_link(
        &self,
        db: &mut Db,
        scope: &Scope,
        user: i64,
        person: Option<PersonId>,
    ) -> std::result::Result<AccountLinks, LinkError> {
        let action = if person.is_some() {
            "user.link_person"
        } else {
            "user.unlink"
        };
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context(action))
            .await?;
        let (links, _) = self
            .set_person_link_in(&mut tx, scope, user, person, None)
            .await?;
        tx.commit().await?;
        Ok(links)
    }

    pub(crate) async fn set_own_person(
        &self,
        db: &mut Db,
        scope: &Scope,
        version: i64,
        person: Option<PersonId>,
    ) -> std::result::Result<(), LinkError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context(crate::account_agent::UPDATE_ACCOUNT),
            )
            .await?;
        self.set_person_link_in(&mut tx, scope, scope.user(), person, Some(version))
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Replaces a Person link in a caller-owned reviewed transaction.
    pub(crate) async fn set_person_link_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
        person: Option<PersonId>,
        version: Option<i64>,
    ) -> std::result::Result<(AccountLinks, i64), LinkError> {
        let scope = self.fresh(tx.sql(), scope).await?;
        crate::accounts::reject_impersonation(&scope)
            .map_err(|error| Error::Refused(error.to_string()))?;
        bilibi_authz::authorize_key(tx.sql(), &scope, UPDATE).await?;
        if person.is_some() {
            authorize_person_link(tx.sql(), &scope).await?;
        }
        self.sessions
            .lock_account_credentials(tx.sql(), scope.tenant(), user)
            .await?;
        if user == scope.user() {
            self.sessions.hold_current(tx.sql(), &scope).await?;
        }
        if let Some(person) = person {
            bilibi_person::lock_for_account_binding(tx, &scope, person)
                .await
                .map_err(|error| match error {
                    Error::NotFound => LinkError::NotFound,
                    other => LinkError::Access(other),
                })?;
        }
        let account = read_account(tx.sql(), &scope, user, true)
            .await?
            .ok_or(LinkError::NotFound)?;
        if bilibi_authz::holds_owner_authority(tx.sql(), &scope, user).await? {
            return Err(Error::Refused(crate::AccountError::Outranked.to_string()).into());
        }
        if version.is_some_and(|version| account.version != version) {
            return Err(Error::Conflict.into());
        }
        if account.links.person == person {
            return Ok((account.links, account.version));
        }
        let links = save_links_keeping(
            self,
            tx,
            account.id,
            account.links,
            AccountLinks { person },
            (user == scope.user()).then_some(&scope),
        )
        .await?;
        if let Some(person) = person {
            crate::desks::seat_sole_in(tx, scope.tenant(), person.get()).await?;
        }
        Ok((links, account.version + 1))
    }
}
