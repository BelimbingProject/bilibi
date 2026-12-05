//! The company a membership invitation seats its member at.
//!
//! The company is a fact on the invitation, not a gate. A missing company, or
//! a company that can no longer take a desk, still accepts and leaves them
//! with no desk. When a company is named and can take a desk, acceptance
//! always creates the Person and the desk: the invitation authorised that
//! step, so the invitee's capabilities are not consulted.
use crate::{accounts::field_error, InvitationError, UserService};
use bilibi_company::{require_writable_in, WriteError};
use bilibi_database::{Context, Error, MutationTransaction, Result};
use bilibi_person::{PersonInput, PersonKind};
use bilibi_tenancy::Scope;

/// Audit principal for an acceptance that seats a company. The invitation
/// authorised the Person and the desk; the invitee is not that authority.
pub(crate) const ACCEPT_PRINCIPAL: &str = "invitation-accept";

/// A named company on a member invitation makes acceptance a system step.
/// An owner invitation keeps the accepting owner: that seating runs on their
/// transaction, and the invitation does not name a company.
pub(crate) fn accept_context(tenant: i64, user: i64, company: Option<i64>, owner: bool) -> Context {
    if company.is_some() && !owner {
        Context::system(tenant, ACCEPT_PRINCIPAL, "user.invitation.accept")
    } else {
        Context::user(tenant, user, "user.invitation.accept")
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

pub(crate) struct CompanyChoice {
    pub id: i64,
    pub name: String,
    pub code: String,
}

/// Live companies of the tenant, including pending ones. An archived company
/// never takes a new desk, so it is not offered.
pub(crate) async fn companies(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
) -> Result<Vec<CompanyChoice>> {
    Ok(client
        .query(
            "SELECT id, name, code FROM companies \
             WHERE tenant_id=$1 AND deleted_at IS NULL AND status<>'archived' \
             ORDER BY lower(name), id",
            &[&tenant],
        )
        .await?
        .into_iter()
        .map(|row| CompanyChoice {
            id: row.get(0),
            name: row.get(1),
            code: row.get::<_, Option<String>>(2).unwrap_or_default(),
        })
        .collect())
}

/// The inviter's current desk company, when that company can take a new desk.
/// No desk, or an archived one, is no company: the invitation still sends.
pub(crate) async fn default_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> Result<Option<i64>> {
    let Some(company) = scope.current_company() else {
        return Ok(None);
    };
    match require_writable_in(client, scope.tenant(), company.get(), false).await {
        Ok(id) => Ok(Some(id)),
        Err(WriteError::NotFound | WriteError::Archived) => Ok(None),
        Err(WriteError::Access(error)) => Err(error),
        Err(_) => Ok(None),
    }
}

/// Why `company` cannot be stored, or `None` when it can. No company is allowed.
pub(crate) async fn refusal(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    company: Option<i64>,
) -> Result<Option<&'static str>> {
    let Some(company) = company else {
        return Ok(None);
    };
    match require_writable_in(client, tenant, company, false).await {
        Ok(_) => Ok(None),
        Err(WriteError::Archived) => Ok(Some(ARCHIVED)),
        Err(WriteError::NotFound) => Ok(Some(GONE)),
        Err(WriteError::Access(error)) => Err(error),
        Err(_) => Ok(Some(GONE)),
    }
}

pub(crate) async fn require_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    company: Option<i64>,
) -> std::result::Result<(), InvitationError> {
    match refusal(client, tenant, company).await? {
        Some(message) => Err(InvitationError::Validation(vec![field_error(
            "company_id",
            message,
        )])),
        None => Ok(()),
    }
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
    let Some(company) = company else {
        return Ok(());
    };
    // The company row is locked. Gone or archived: no desk can be written,
    // and no contact is created for a desk that will not exist.
    match require_writable_in(tx.sql(), tenant, company, true).await {
        Ok(_) => {}
        Err(WriteError::NotFound | WriteError::Archived) => return Ok(()),
        Err(WriteError::Access(error)) => return Err(error),
        Err(_) => return Ok(()),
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
