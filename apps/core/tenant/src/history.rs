//! The History of the tenant pages.
use crate::{oversight_web, PAGES, SETUP_PAGES};
use bilibi_authz::history::{
    holds_any, Editors, HistoryOwner, HistorySet, Reader, RecordEditors, Shows, Trail, TrailSet,
};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{
    prove_operator, ProofFuture, Scope, LIST, OVERSIGHT_MANAGE, REACTIVATE, RENAME, SUSPEND,
};
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "core/tenant",
    PAGES,
    ["tenants"],
    Shows::Owner {
        owner: &Tenants,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/tenant",
    SETUP_PAGES,
    ["tenant"],
    Shows::Record {
        kinds: &["tenancy.tenant"],
        id: "id",
        editors: Editors::Owner(&Operators),
    }
);
bilibi_authz::page_history!(
    "core/tenant",
    oversight_web::PAGES,
    ["given"],
    Shows::Sets(&[HistorySet::new(
        "tenancy.oversight",
        "Oversight",
        &[],
        &[OVERSIGHT_MANAGE]
    )])
);
bilibi_authz::page_history!(
    "core/tenant",
    oversight_web::PAGES,
    ["received"],
    Shows::None("Shows what other workspaces granted; each edits its own grant.")
);

/// The platform operator, who suspends and reactivates any tenant.
struct Operators;
impl RecordEditors for Operators {
    fn may_edit<'a>(&'a self, db: &'a Db, scope: &'a Scope, id: &'a str) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            if !holds_any(db, scope, &[SUSPEND, REACTIVATE]).await? {
                return Ok(false);
            }
            let client = db.get().await?;
            match prove_operator(&**client, scope).await {
                Ok(_) => {}
                Err(Error::Forbidden | Error::Unauthorized) => return Ok(false),
                Err(error) => return Err(error),
            }
            Ok(client
                .query_opt(
                    "SELECT 1 FROM tenants WHERE id::text=$1 AND deleted_at IS NULL",
                    &[&id],
                )
                .await?
                .is_some())
        })
    }
}

/// Tenant names and states. A tenant renames itself; a platform operator who
/// may list tenants manages them all.
struct Tenants;
impl HistoryOwner for Tenants {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        _address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let set = TrailSet::new("tenancy.tenant", "Tenant", &["name"]);
            if reader == Reader::Auditor {
                return Ok(Trail::sets(vec![set]));
            }
            if !holds_any(db, scope, &[RENAME, SUSPEND, REACTIVATE]).await? {
                return Ok(None);
            }
            let own = Ok(Trail::sets(vec![set.clone().of(scope.tenant())]));
            // Only an operator who may list tenants sees the others here.
            if !holds_any(db, scope, &[LIST]).await? {
                return own;
            }
            let client = db.get().await?;
            match prove_operator(&**client, scope).await {
                Ok(_) => Ok(Trail::sets(vec![set])),
                Err(Error::Forbidden) => own,
                Err(error) => Err(error),
            }
        })
    }
}
