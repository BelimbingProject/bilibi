//! Staff account references follow the account detail page's read rules.
use bilibi_authz::authorize_proof;
use bilibi_database::Error;
use bilibi_records::{Access, RecordKind, RecordOwner};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use std::collections::{BTreeMap, BTreeSet};

struct UserRecords;
static RECORDS: UserRecords = UserRecords;

impl RecordOwner for UserRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(Access::NotFound);
            };
            match authorize_proof(client, scope, crate::contributions::VIEW).await {
                Ok(()) => {}
                Err(Error::Forbidden) => return Ok(Access::Forbidden),
                Err(error) => return Err(error),
            }
            Ok(if client.query_opt(
                "SELECT id FROM users WHERE tenant_id=$1 AND id=$2 AND kind='staff' AND deleted_at IS NULL AND identity_id IS NOT NULL",
                &[&scope.tenant(), &id],
            ).await?.is_some() { Access::Readable } else { Access::NotFound })
        })
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
            for raw in ids {
                if let Ok(id) = raw.parse::<i64>() {
                    by_id.entry(id).or_default().push(raw.as_str());
                }
            }
            if by_id.is_empty() {
                return Ok(BTreeSet::new());
            }
            let wanted: Vec<i64> = by_id.keys().copied().collect();
            let mut readable = BTreeSet::new();
            for id in readable_ids(client, scope, &wanted).await? {
                if let Some(raws) = by_id.get(&id) {
                    readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
                }
            }
            Ok(readable)
        })
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.authorize_many(client, scope, ids)
    }
}

/// The staff accounts of `ids` the reader may open: the reader's user VIEW
/// capability, and the account is staff, live, joined and in the reader's
/// tenant. An invited member has no sign-in yet, so no account page to open.
pub(crate) async fn readable_ids(
    client: &dyn ReadClient,
    scope: &Scope,
    ids: &[i64],
) -> Result<Vec<i64>, Error> {
    match authorize_proof(client, scope, crate::contributions::VIEW).await {
        Ok(()) => {}
        Err(Error::Forbidden) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    Ok(client
        .query(
            "SELECT id FROM users WHERE tenant_id=$1 AND id=ANY($2) AND kind='staff' AND deleted_at IS NULL AND identity_id IS NOT NULL",
            &[&scope.tenant(), &ids],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

bilibi_records::declare!(
    "core/user",
    RecordKind::new("user", "users", &RECORDS).page("/users/{id}")
);
