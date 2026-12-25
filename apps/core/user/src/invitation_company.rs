//! Desk selection for staff membership invitations. The invitation authorizes
//! the first desk(s) through the same `DESK_MANAGE` company-reach guard as
//! `core.user.desk.set`, and acceptance creates them in the membership
//! transaction.
use crate::{accounts::field_error, InvitationError, UserService};
use bilibi_company::{
    is_operating_in, operating_standing, require_writable_in, OperatingCompany, OperatingStanding,
    WriteError,
};
use bilibi_database::{Context, Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_person::{PersonInput, PersonKind};
use bilibi_tenancy::Scope;

/// Audit principal for an acceptance that seats a company. The invitation
/// authorised the Person and the desk; the invitee is not that authority.
pub(crate) const ACCEPT_PRINCIPAL: &str = "invitation-accept";

/// Upper bound on operating companies selected on one invitation.
pub(crate) const MAX_INVITATION_COMPANIES: usize = 50;

/// First-owner bootstrap keeps the owner as the actor. Ordinary acceptance
/// runs as the system because it can provision the Person and first desk.
pub(crate) fn accept_context(tenant: i64, user: i64, owner: bool) -> Context {
    if owner {
        Context::user(tenant, user, "user.invitation.accept")
    } else {
        Context::system(tenant, ACCEPT_PRINCIPAL, "user.invitation.accept")
    }
}

/// A contact name holds 160 characters. The account keeps the display name;
/// the Person receives this prefix, on a character boundary, so a longer
/// name still gets a desk.
pub(crate) fn contact_name(name: &str) -> String {
    name.trim()
        .chars()
        .take(160)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// The role-assignment sentence for a company that is not one of this tenant.
const GONE: &str = "is no longer available; choose another company";
/// The role-assignment sentence for an archived company.
const ARCHIVED: &str = "is archived and read-only; choose another company";
/// The role-assignment sentence for a trading partner (customer, vendor or prospect).
const TRADING_PARTNER: &str =
    "is a trading partner and cannot hold a staff desk; choose one of your companies";

/// Live, unarchived operating companies the inviter can manage with
/// `admin.user.desk.manage`. Archived companies, trading partners (customers,
/// vendors and prospects), and companies outside the inviter's desk-management
/// reach are never offered.
pub(crate) async fn companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> Result<Vec<OperatingCompany>> {
    crate::desks::manageable_operating_companies(client, scope).await
}

/// The sole eligible operating company, using at most two rows to detect
/// ambiguity. Trading partners (customers, vendors and prospects outside the
/// primary hierarchy) do not count as competing workplaces.
pub(crate) async fn sole_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
) -> Result<Option<i64>> {
    bilibi_company::sole_writable_operating_company(client, tenant).await
}

/// Suggests a default operating company from the inviter's manageable
/// operating companies: the inviter's current company when eligible, else the
/// sole manageable operating company. Returns `None` when the inviter cannot
/// manage any operating company or manages several without a current one.
pub(crate) async fn default_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> Result<Option<i64>> {
    let manageable = companies(client, scope).await?;
    if let Some(current) = scope.current_company() {
        if manageable.iter().any(|company| company.id == current.get()) {
            return Ok(Some(current.get()));
        }
    }
    Ok(match manageable.as_slice() {
        [sole] => Some(sole.id),
        _ => None,
    })
}

/// Authorizes one explicit operating company for an invitation through the
/// canonical `DESK_MANAGE` target guard, writability, and operating standing.
pub(crate) async fn resolve_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company: i64,
) -> std::result::Result<i64, InvitationError> {
    // Fail closed before inspecting any company ID when the inviter does not
    // hold desk-management capability at all.
    bilibi_authz::authorize_key(client, scope, crate::DESK_MANAGE).await?;
    let message = match require_writable_in(client, scope.tenant(), company, false).await {
        Ok(id) => match operating_standing(client, scope, id).await? {
            OperatingStanding::Operating => {
                bilibi_company::authorize_target(client, scope, id, crate::DESK_MANAGE).await?;
                return Ok(id);
            }
            OperatingStanding::Trading => TRADING_PARTNER,
            OperatingStanding::Missing => GONE,
        },
        Err(WriteError::Archived) => ARCHIVED,
        Err(WriteError::Access(error)) => return Err(error.into()),
        Err(_) => GONE,
    };
    Err(InvitationError::Validation(vec![field_error(
        "company_id",
        message,
    )]))
}

/// Resolves and authorizes operating companies for a staff invitation.
/// - When explicit company IDs are supplied, every ID must pass the canonical
///   `DESK_MANAGE` target guard, writability, and operating standing.
/// - When no company is supplied:
///   - If the inviter cannot manage desks in any operating company (e.g., an
///     invite-only custom role without `admin.user.desk.manage`), returns an
///     empty list so the invitation succeeds without assigning a desk.
///   - If a default manageable operating company exists (current eligible desk
///     or sole manageable operating company), authorizes and returns it.
///   - If the inviter can manage multiple operating companies without a
///     current eligible desk, refuses and asks them to choose.
pub(crate) async fn resolve_companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    requested: &[i64],
) -> std::result::Result<Vec<i64>, InvitationError> {
    if requested.is_empty() {
        let manageable = companies(client, scope).await?;
        if manageable.is_empty() {
            return Ok(Vec::new());
        }
        let chosen = scope
            .default_company()
            .map_err(|withheld| {
                InvitationError::Validation(vec![field_error("company_id", withheld.refusal())])
            })?
            .map(|id| id.get())
            .filter(|id| manageable.iter().any(|company| company.id == *id))
            .or_else(|| (manageable.len() == 1).then(|| manageable[0].id));
        return match chosen {
            Some(id) => Ok(vec![resolve_company(client, scope, id).await?]),
            None => Err(InvitationError::Validation(vec![field_error(
                "company_id",
                "Choose the company for this staff member's desk.",
            )])),
        };
    }
    let mut unique = Vec::with_capacity(requested.len());
    for &id in requested {
        if id <= 0 {
            return Err(InvitationError::Validation(vec![field_error(
                "company_id",
                "must be a positive id",
            )]));
        }
        if !unique.contains(&id) {
            unique.push(id);
        }
    }
    if unique.len() > MAX_INVITATION_COMPANIES {
        return Err(InvitationError::Validation(vec![field_error(
            "company_id",
            format!("choose at most {MAX_INVITATION_COMPANIES} companies"),
        )]));
    }
    let mut resolved = Vec::with_capacity(unique.len());
    for id in unique {
        resolved.push(resolve_company(client, scope, id).await?);
    }
    Ok(resolved)
}

/// Persists all selected operating companies for one invitation inside the
/// invitation creation transaction.
pub(crate) async fn store_companies_in(
    sql: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    invitation_id: i64,
    companies: &[i64],
) -> Result<()> {
    for &company in companies {
        sql.execute(
            "INSERT INTO user_invitation_companies(tenant_id, invitation_id, company_id) \
             VALUES($1, $2, $3) ON CONFLICT DO NOTHING",
            &[&tenant, &invitation_id, &company],
        )
        .await?;
    }
    Ok(())
}

/// Reads the companies stored for an invitation, keeping `primary` first when
/// present.
pub(crate) async fn load_companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    invitation_id: i64,
    primary: Option<i64>,
) -> Result<Vec<i64>> {
    let mut ids: Vec<i64> = client
        .query(
            "SELECT company_id FROM user_invitation_companies \
             WHERE tenant_id=$1 AND invitation_id=$2 ORDER BY company_id",
            &[&tenant, &invitation_id],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    if let Some(primary) = primary {
        if let Some(pos) = ids.iter().position(|id| *id == primary) {
            ids.remove(pos);
        }
        ids.insert(0, primary);
    }
    Ok(ids)
}

/// The company names, for an invitation review.
pub(crate) async fn company_names(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    companies: &[i64],
) -> Result<Vec<String>> {
    if companies.is_empty() {
        return Ok(Vec::new());
    }
    let rows = client
        .query(
            "SELECT id, name FROM companies WHERE tenant_id=$1 AND id = ANY($2::bigint[]) AND deleted_at IS NULL",
            &[&tenant, &companies],
        )
        .await?;
    let mut names = Vec::with_capacity(companies.len());
    for id in companies {
        if let Some(row) = rows.iter().find(|row| row.get::<_, i64>(0) == *id) {
            names.push(row.get(1));
        }
    }
    Ok(names)
}

/// After the membership is active: when the invitation carries authorized
/// operating companies, provisions a fresh Person (if the account has none)
/// through `PersonService::provision_in` and assigns desks in every stored
/// company via [`UserService::initialize_desks_in`].
///
/// An invitation with no stored companies (for example, sent by an invite-only
/// role without `admin.user.desk.manage`) leaves the member deskless rather
/// than inventing an unauthorized desk. Existing unlinked contacts are never
/// claimed by email.
pub(crate) async fn seat(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    user: i64,
    token_hash: &[u8],
) -> Result<()> {
    let row = tx
        .sql()
        .query_opt(
            "SELECT id, company_id FROM user_invitations \
             WHERE tenant_id=$1 AND user_id=$2 AND token_hash=$3 AND accepted_at IS NOT NULL",
            &[&tenant, &user, &token_hash],
        )
        .await?;
    let companies = match row {
        Some(row) => {
            let invitation_id: i64 = row.get(0);
            let primary: Option<i64> = row.get(1);
            load_companies(tx.sql(), tenant, invitation_id, primary).await?
        }
        None => Vec::new(),
    };
    if companies.is_empty() {
        return Ok(());
    }
    let mut organisations = Vec::with_capacity(companies.len());
    for company in companies {
        match require_writable_in(tx.sql(), tenant, company, true).await {
            Ok(_) if is_operating_in(tx.sql(), tenant, company).await? => {}
            Err(WriteError::Access(error)) => return Err(error),
            _ => return Err(reissue()),
        }
        organisations.push(OrganisationId::new(company).map_err(|_| Error::Internal)?);
    }
    let scope = service
        .authentication
        .authenticate(tx.sql(), tenant, user, String::new())
        .await?;
    let person = if let Some(person) = scope.actor().person() {
        person
    } else {
        service
            .persons
            .provision_in(
                tx,
                &PersonInput {
                    name: contact_name(&scope.user_name),
                    kind: PersonKind::Human,
                    email: Some(scope.email.clone()),
                    phone: None,
                },
            )
            .await
            .map_err(|error| match error {
                bilibi_person::WriteError::Backend(error) => error,
                _ => Error::Invalid,
            })?
            .id
    };
    service
        .initialize_desks_in(tx, &scope, user, person, &organisations)
        .await?;
    Ok(())
}

/// Shared SELECT for open staff invitations with their stored operating companies.
pub(crate) const OPEN_INVITATION: &str = "SELECT v.id,v.user_id,u.name,v.email,to_char(v.created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),to_char(v.expires_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),v.expires_at<=clock_timestamp(),v.company_id,ARRAY(SELECT c.company_id FROM user_invitation_companies c WHERE c.tenant_id=v.tenant_id AND c.invitation_id=v.id ORDER BY c.company_id),v.delivery,to_char(v.delivery_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') FROM user_invitations v JOIN users u ON u.tenant_id=v.tenant_id AND u.id=v.user_id WHERE v.tenant_id=$1 AND v.accepted_at IS NULL AND v.revoked_at IS NULL AND u.status='invited' AND u.deleted_at IS NULL";

pub(crate) fn open_invitation(row: &tokio_postgres::Row) -> crate::Result<crate::OpenInvitation> {
    let company: Option<i64> = row.get(7);
    let mut companies: Vec<i64> = row.get(8);
    if companies.is_empty() {
        companies.extend(company);
    }
    Ok(crate::OpenInvitation {
        id: row.get(0),
        user: row.get(1),
        name: row.get(2),
        email: row.get(3),
        sent_at: row.get(4),
        expires_at: row.get(5),
        expired: row.get(6),
        company,
        companies,
        delivery: crate::InvitationDelivery::parse(&row.get::<_, String>(9))
            .ok_or(Error::Internal)?,
        delivery_at: row.get(10),
    })
}

fn reissue() -> Error {
    Error::Refused("Ask the inviter to send a new invitation with a company for your desk.".into())
}
