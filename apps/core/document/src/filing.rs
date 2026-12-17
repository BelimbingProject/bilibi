//! A system principal files a document only under a company its grant names.
//! The capability decision stays tenant-wide. This check is the extra gate.
use crate::{WriteError, WriteResult, MANAGE};
use bilibi_company::{
    operating_standing, require_writable, OperatingStanding, WriteError as CompanyError,
};
use bilibi_database::Error;
use bilibi_tenancy::{ProofClient, Scope};

/// Proves `company` is one this principal may file under. A person is
/// refused before the company is read. On create, a non-positive id and an
/// archived company are field errors; later writes refuse them.
async fn admit(
    client: &dyn ProofClient,
    scope: &Scope,
    company: i64,
    lock: bool,
    creating: bool,
) -> WriteResult<i64> {
    let Some(principal) = scope.principal() else {
        return Err(WriteError::Forbidden);
    };
    if company <= 0 {
        return Err(if creating {
            WriteError::field("company", "must name a company")
        } else {
            WriteError::Forbidden
        });
    }
    require_writable(client, scope, company, lock)
        .await
        .map_err(|error| match error {
            CompanyError::NotFound => WriteError::NotFound,
            CompanyError::Archived => {
                if creating {
                    WriteError::field("company", "is archived and read-only")
                } else {
                    WriteError::Forbidden
                }
            }
            CompanyError::Access(error) => WriteError::Access(error),
            _ => WriteError::Access(Error::Internal),
        })?;
    match operating_standing(client, scope, company).await? {
        OperatingStanding::Operating => {}
        OperatingStanding::Trading => return Err(WriteError::Forbidden),
        OperatingStanding::Missing => return Err(WriteError::NotFound),
    }
    if !bilibi_authz::system_grant_names_company(client, scope.tenant(), principal, MANAGE, company)
        .await?
    {
        return Err(WriteError::Forbidden);
    }
    Ok(company)
}

pub(crate) async fn admit_create(
    client: &dyn ProofClient,
    scope: &Scope,
    company: i64,
    lock: bool,
) -> WriteResult<i64> {
    admit(client, scope, company, lock, true).await
}

/// The company on a document this principal already filed.
pub(crate) async fn admit_filed(
    client: &dyn ProofClient,
    scope: &Scope,
    company: i64,
    lock: bool,
) -> WriteResult<()> {
    admit(client, scope, company, lock, false).await.map(|_| ())
}
