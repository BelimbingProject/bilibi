//! Desk selection for staff membership invitations. The invitation authorizes
//! the first desk and acceptance creates it in the membership transaction.
use crate::{accounts::field_error, InvitationError, UserService};
use bilibi_company::{
    is_operating_in, operating_standing, require_writable_in, writable_operating_companies,
    OperatingCompany, OperatingStanding, WriteError,
};
use bilibi_database::{Context, Error, MutationTransaction, Result};
use bilibi_person::{PersonInput, PersonKind};
use bilibi_tenancy::Scope;

/// Audit principal for an acceptance that seats a company. The invitation
/// authorised the Person and the desk; the invitee is not that authority.
pub(crate) const ACCEPT_PRINCIPAL: &str = "invitation-accept";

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
fn contact_name(name: &str) -> String {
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

/// Live, unarchived operating companies of the tenant. Archived companies and
/// trading partners (customers, vendors and prospects) never take a staff desk,
/// so they are not offered.
pub(crate) async fn companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> Result<Vec<OperatingCompany>> {
    writable_operating_companies(client, scope).await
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

/// A single eligible company takes the desk automatically. When there are
/// several, suggest the inviter's current company if it is an operating
/// company that still takes desks.
pub(crate) async fn default_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> Result<Option<i64>> {
    if let Some(company) = scope.current_company() {
        match require_writable_in(client, scope.tenant(), company.get(), false).await {
            Ok(id)
                if operating_standing(client, scope, id).await? == OperatingStanding::Operating =>
            {
                return Ok(Some(id));
            }
            Err(WriteError::Access(error)) => return Err(error),
            _ => {}
        }
    }
    sole_company(client, scope.tenant()).await
}

pub(crate) async fn resolve_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    company: Option<i64>,
) -> std::result::Result<i64, InvitationError> {
    let company = match company {
        Some(company) => Some(company),
        None => default_company(client, scope).await?,
    };
    let message = if let Some(company) = company {
        match require_writable_in(client, scope.tenant(), company, false).await {
            Ok(id) => match operating_standing(client, scope, id).await? {
                OperatingStanding::Operating => return Ok(id),
                OperatingStanding::Trading => TRADING_PARTNER,
                OperatingStanding::Missing => GONE,
            },
            Err(WriteError::Archived) => ARCHIVED,
            Err(WriteError::Access(error)) => return Err(error.into()),
            Err(_) => GONE,
        }
    } else {
        "Choose the company for this staff member's desk."
    };
    Err(InvitationError::Validation(vec![field_error(
        "company_id",
        message,
    )]))
}

/// The company's name, for an invitation review. `None` when it is gone.
pub(crate) async fn company_name(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    company: i64,
) -> Result<Option<String>> {
    Ok(client
        .query_opt(
            "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&tenant, &company],
        )
        .await?
        .map(|row| row.get(0)))
}

/// After the membership is active: the Person the desk needs, then the desk
/// write `core.user.desk.set` uses (`desks::write_in` through
/// [`UserService::initialize_desk_in`]). `set_desk` is not this path: it also
/// demands desk administration, which the new member does not hold.
///
/// The Person is `provision_in` on this system transaction. The invitee's
/// `admin.person.create` is not consulted. A failure rolls the acceptance
/// back; it does not leave the membership without the desk.
pub(crate) async fn seat(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    user: i64,
    token_hash: &[u8],
) -> Result<()> {
    let company: Option<i64> = tx
        .sql()
        .query_opt(
            "SELECT company_id FROM user_invitations \
             WHERE tenant_id=$1 AND user_id=$2 AND token_hash=$3 AND accepted_at IS NOT NULL",
            &[&tenant, &user, &token_hash],
        )
        .await?
        .and_then(|row| row.get(0));
    // An invitation sent before the company was stored names none: the sole
    // company seats it, else the tenant's primary company, so acceptance never
    // leaves a staff member without a desk.
    let company = match company {
        Some(company) => Some(company),
        None => match sole_company(tx.sql(), tenant).await? {
            Some(company) => Some(company),
            None => bilibi_company::primary_company(tx.sql(), tenant)
                .await?
                .map(|company| company.id.get()),
        },
    }
    .ok_or_else(reissue)?;
    match require_writable_in(tx.sql(), tenant, company, true).await {
        Ok(_) if is_operating_in(tx.sql(), tenant, company).await? => {}
        Err(WriteError::Access(error)) => return Err(error),
        _ => return Err(reissue()),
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
    let organisation =
        bilibi_affiliation::OrganisationId::new(company).map_err(|_| Error::Internal)?;
    service
        .initialize_desk_in(tx, &scope, user, person, organisation)
        .await?;
    Ok(())
}

fn reissue() -> Error {
    Error::Refused("Ask the inviter to send a new invitation with a company for your desk.".into())
}
