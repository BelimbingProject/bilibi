//! The History of the two pick-list pages.
use crate::{tenant::ListInfo, values::required, MANAGE, PAGES};
use bilibi_authz::history::{holds_any, HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "base/picklists",
    PAGES,
    ["index"],
    Shows::Owner {
        owner: &ListsHistory,
        query: &[],
    }
);
bilibi_authz::page_history!(
    "base/picklists",
    PAGES,
    ["values"],
    Shows::Owner {
        owner: &ValuesHistory,
        query: &[],
    }
);

/// The workspace's own lists, for whoever may add and rename them.
struct ListsHistory;
impl HistoryOwner for ListsHistory {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        _address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            if reader == Reader::Editor && !holds_any(db, scope, &[MANAGE]).await? {
                return Ok(None);
            }
            Ok(Trail::sets(vec![TrailSet::new(
                "picklist",
                "Pick list",
                &["label"],
            )]))
        })
    }
}

/// One list's own label and its values, for whoever may change that list:
/// the capability depends on the list (`values::required`).
struct ValuesHistory;
impl HistoryOwner for ValuesHistory {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let lists = crate::operations::lists()?;
            let Some(key) = address.get("key") else {
                return Ok(None);
            };
            let client = db.get().await?;
            let list = match lists.resolve(&**client, scope, key).await {
                Ok(list) => list,
                Err(Error::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            };
            if reader == Reader::Editor && !edits(db, scope, &list).await? {
                return Ok(None);
            }
            Ok(Trail::sets(vec![
                TrailSet::new("picklist", "List", &[]).holding("key", list.key.clone()),
                TrailSet::new("picklist_value", "Value", &["label"]).holding("list", list.key),
            ]))
        })
    }
}

async fn edits(db: &Db, scope: &Scope, list: &ListInfo) -> Result<bool> {
    let required = required(list);
    for key in std::iter::once(required.capability).chain(required.list_capability) {
        if !holds_any(db, scope, &[key]).await? {
            return Ok(false);
        }
    }
    if !required.operator {
        return Ok(true);
    }
    let client = db.get().await?;
    match bilibi_tenancy::prove_operator(&**client, scope).await {
        Ok(_) => Ok(true),
        Err(Error::Forbidden) => Ok(false),
        Err(error) => Err(error),
    }
}
