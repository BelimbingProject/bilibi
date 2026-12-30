//! The History of the currencies page.
use crate::{BASE_KEY, MANAGE, PAGES, RATES_MANAGE};
use bilibi_authz::history::{holds_any, HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "core/currency",
    PAGES,
    ["currencies"],
    Shows::Owner {
        owner: &Currencies,
        query: &[]
    }
);

/// The rates, the workspace's base currency, and the companies' own base
/// currencies for whoever may list companies, as the page shows them.
struct Currencies;
impl HistoryOwner for Currencies {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        _address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let auditor = reader == Reader::Auditor;
            let base = |title: &str, level: &str| {
                TrailSet::new("base/settings", title, &[])
                    .holding("scope", level)
                    .holding("key", BASE_KEY)
            };
            let mut sets = Vec::new();
            if auditor || holds_any(db, scope, &[MANAGE]).await? {
                sets.push(base("Base currency", "tenant"));
                if auditor || holds_any(db, scope, &[bilibi_company::LIST]).await? {
                    sets.push(base("Company's base currency", "company"));
                }
            }
            if auditor || holds_any(db, scope, &[RATES_MANAGE]).await? {
                sets.push(TrailSet::new(
                    "currency_rate",
                    "Rate",
                    &["from", "to", "effective_on"],
                ));
            }
            Ok(Trail::sets(sets))
        })
    }
}
