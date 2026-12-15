//! The `company` record kind (`base/records`): another module may point at a
//! company by `("company", id)` and name, link and check it through Base
//! Records. A read (`authorize`) needs `admin.company.view` and a live company
//! of the actor's own tenant, so a soft-deleted company is `NotFound`. An
//! archived company stays readable. Picker search (`select_many`) leaves
//! archived companies out; `select` stays the read rule, so a reference
//! already stored can still be saved.
use crate::{contributions::VIEW, files};
use bilibi_authz::authorize_proof;
use bilibi_database::Error;
use bilibi_records::{Access, RecordKind, RecordOwner};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use std::collections::{BTreeMap, BTreeSet};

pub struct CompanyRecords;
pub static RECORDS: CompanyRecords = CompanyRecords;

impl RecordOwner for CompanyRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(async move {
            let Ok(id) = files::company_id(id) else {
                return Ok(Access::NotFound);
            };
            match files::authorize(client, scope, id, VIEW, false).await {
                Ok(()) => Ok(Access::Readable),
                Err(Error::NotFound) => Ok(Access::NotFound),
                Err(Error::Forbidden) => Ok(Access::Forbidden),
                Err(error) => Err(error),
            }
        })
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.listed(client, scope, ids, false)
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.listed(client, scope, ids, true)
    }
}

impl CompanyRecords {
    /// `selectable` is picker search: archived companies are left out, pending
    /// and suspended stay. A read keeps archived companies, so an activity
    /// already about one can still be saved.
    fn listed<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
        selectable: bool,
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
            for raw in ids {
                if let Ok(id) = files::company_id(raw) {
                    by_id.entry(id.get()).or_default().push(raw.as_str());
                }
            }
            if by_id.is_empty() {
                return Ok(BTreeSet::new());
            }
            match authorize_proof(client, scope, VIEW).await {
                Ok(()) => {}
                Err(Error::Forbidden) => return Ok(BTreeSet::new()),
                Err(error) => return Err(error),
            }
            let wanted: Vec<i64> = by_id.keys().copied().collect();
            let rows = if selectable {
                client
                    .query(
                        "SELECT id FROM companies WHERE tenant_id=$1 AND id=ANY($2) AND deleted_at IS NULL AND status <> $3",
                        &[&scope.tenant(), &wanted, &crate::organisation::ARCHIVED],
                    )
                    .await?
            } else {
                client
                    .query(
                        "SELECT id FROM companies WHERE tenant_id=$1 AND id=ANY($2) AND deleted_at IS NULL",
                        &[&scope.tenant(), &wanted],
                    )
                    .await?
            };
            let mut readable = BTreeSet::new();
            for row in rows {
                let id: i64 = row.get(0);
                if let Some(raws) = by_id.get(&id) {
                    readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
                }
            }
            Ok(readable)
        })
    }
}

bilibi_records::declare!(
    "core/company",
    RecordKind::new("company", "companies", &RECORDS).page("/companies/{id}")
);
