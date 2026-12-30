//! The History of the product pages.
use crate::{MANAGE, PAGES, PRICES_MANAGE};
use bilibi_authz::history::{holds_any, HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "core/product",
    PAGES,
    ["record"],
    Shows::Owner {
        owner: &Product,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/product",
    PAGES,
    ["list"],
    Shows::None("Each row opens a page with its own History.")
);

bilibi_authz::history_names!(
    "core/product",
    ["product_price"],
    [("product", "products"), ("selling_company", "companies")]
);

/// The product's own changes, and its prices at the company the reader works
/// in: each to whoever may change that part.
struct Product;
impl HistoryOwner for Product {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(id) = address.get("id").and_then(|id| id.parse::<i64>().ok()) else {
                return Ok(None);
            };
            let auditor = reader == Reader::Auditor;
            let mut sets = Vec::new();
            if auditor || holds_any(db, scope, &[MANAGE]).await? {
                sets.push(TrailSet::new("product", "Product", &[]).of(id));
            }
            if let Some(company) = scope.current_company() {
                if auditor || holds_any(db, scope, &[PRICES_MANAGE]).await? {
                    sets.push(
                        TrailSet::new("product_price", "Price", &["effective_on"])
                            .holding("product", id)
                            .holding("selling_company", company.get())
                            .overriding(),
                    );
                }
            }
            Ok(Trail::sets(sets))
        })
    }
}
