//! The History of the suppressions page.
use crate::{web::SERVICE, MANAGE, SUPPRESSIONS_VIEW, SUPPRESSION_RECORD};
use bilibi_authz::history::{HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "core/consent",
    SERVICE,
    ["suppressions"],
    Shows::Owner {
        owner: &Suppressions,
        query: &[]
    }
);

/// The suppressions of the companies where the reader may see and manage them.
struct Suppressions;
impl HistoryOwner for Suppressions {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        _address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let set = || TrailSet::new(SUPPRESSION_RECORD, "Suppression", &["address", "channel"]);
            if reader == Reader::Auditor {
                return Ok(Trail::sets(vec![set()]));
            }
            let client = db.get().await?;
            let seen =
                bilibi_company::work_companies(&**client, scope, &[SUPPRESSIONS_VIEW]).await?;
            let companies = bilibi_company::work_companies(&**client, scope, &[MANAGE]).await?;
            Ok(Trail::sets(
                companies
                    .iter()
                    .filter(|company| seen.iter().any(|seen| seen.id == company.id))
                    .map(|company| set().holding("company_id", company.id.get()))
                    .collect(),
            ))
        })
    }
}
