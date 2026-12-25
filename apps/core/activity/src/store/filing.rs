//! Resolving and authorizing the filing company for a new activity.
use crate::{FieldError, WriteError, WriteResult, MANAGE};
use bilibi_database::Error;
use bilibi_tenancy::{ReadClient, Scope};

/// The company an activity is filed under by default: the desk the creator
/// works at, else their own company. It grants no access. A company withheld
/// from an AI connection is not replaced by either.
pub(crate) fn filing_company(scope: &Scope) -> Option<i64> {
    scope
        .default_company()
        .ok()?
        .or(scope.actor().organisation())
        .map(|company| company.get())
}

/// Resolves the filing company for a create: an explicit `company` choice is
/// checked as a writable operating company where `scope` holds `MANAGE`.
/// Otherwise the current desk (or actor company) is used, refusing when none
/// is selected or when an AI connection's company is withheld.
pub(crate) async fn resolve_filing_company(
    client: &dyn ReadClient,
    scope: &Scope,
    explicit: Option<i64>,
    lock: bool,
) -> WriteResult<i64> {
    if let Some(company_id) = explicit {
        if company_id <= 0 {
            return Err(invalid_company("choose an operating company"));
        }
        if let Err(error) =
            bilibi_company::authorize_work_target(client, scope, company_id, MANAGE).await
        {
            return Err(map_company_error(error));
        }
        if let Err(error) = bilibi_company::require_writable(client, scope, company_id, lock).await
        {
            return Err(match error {
                bilibi_company::WriteError::Archived => {
                    invalid_company("is archived and read-only")
                }
                bilibi_company::WriteError::NotFound => {
                    invalid_company("choose an operating company you can work in")
                }
                bilibi_company::WriteError::Access(error) => map_company_error(error),
                other => invalid_company(other.to_string()),
            });
        }
        return Ok(company_id);
    }
    if let Some(company_id) = filing_company(scope) {
        return Ok(company_id);
    }
    Err(invalid_company(scope.withheld_company().map_or_else(
        || "choose an operating company".to_owned(),
        |withheld| withheld.refusal(),
    )))
}

fn invalid_company(message: impl Into<String>) -> WriteError {
    WriteError::Invalid(vec![FieldError::new("company", message.into())])
}

fn map_company_error(error: Error) -> WriteError {
    match error {
        Error::Unauthorized | Error::StepUpRequired { .. } => WriteError::Access(error),
        Error::Refused(message) => invalid_company(message),
        Error::Forbidden | Error::NotFound | Error::Invalid => {
            invalid_company("choose an operating company you can work in")
        }
        other => WriteError::Access(other),
    }
}
