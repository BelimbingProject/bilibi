//! The History of the address pages.
use crate::{contributions::UPDATE, store, web::SERVICE, AddressId};
use bilibi_authz::history::{holds_any, Editors, RecordEditors, Shows};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};

bilibi_authz::page_history!(
    "core/address",
    SERVICE,
    ["detail"],
    Shows::Record {
        kinds: &["address"],
        id: "id",
        editors: Editors::Owner(&Keepers),
    }
);
bilibi_authz::page_history!(
    "core/address",
    SERVICE,
    ["list"],
    Shows::None("Each row opens a page with its own History.")
);
bilibi_authz::page_history!(
    "core/address",
    SERVICE,
    ["create"],
    Shows::None("The record does not exist until the form is saved.")
);

/// Whoever may change addresses and reaches every company that uses this one,
/// none of them archived (ADR 19).
struct Keepers;
impl RecordEditors for Keepers {
    fn may_edit<'a>(&'a self, db: &'a Db, scope: &'a Scope, id: &'a str) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            let Some(id) = id.parse().ok().and_then(|id| AddressId::new(id).ok()) else {
                return Ok(false);
            };
            if !holds_any(db, scope, &[UPDATE]).await? {
                return Ok(false);
            }
            let client = db.get().await?;
            if client
                .query_opt(
                    "SELECT 1 FROM addresses WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                    &[&scope.tenant(), &id.get()],
                )
                .await?
                .is_none()
            {
                return Ok(false);
            }
            let companies = store::owner_companies(&**client, scope, id).await?;
            Ok(store::change_refusal(&**client, scope, &companies)
                .await?
                .is_none())
        })
    }
}
