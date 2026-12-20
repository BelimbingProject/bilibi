//! The `person` record kind (`base/records`): another module may point at a
//! person by `("person", id)` and name, link and check it through Base
//! Records. The read rule is the one the contact page and its files follow:
//! `admin.person.view` and a person of the actor's own tenant. A retired
//! person stays readable, as the Contacts list still shows them.
use crate::{contributions::VIEW, files};
use bilibi_authz::authorize_proof;
use bilibi_database::Error;
use bilibi_records::{Access, RecordKind, RecordOwner};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use std::collections::{BTreeMap, BTreeSet};

pub struct PersonRecords;
pub static RECORDS: PersonRecords = PersonRecords;

impl RecordOwner for PersonRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(async move {
            let Ok(id) = files::person_id(id) else {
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
        Box::pin(async move {
            let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
            for raw in ids {
                if let Ok(id) = files::person_id(raw) {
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
            let mut readable = BTreeSet::new();
            for row in client
                .query(
                    "SELECT id FROM persons WHERE tenant_id=$1 AND id=ANY($2)",
                    &[&scope.tenant(), &wanted],
                )
                .await?
            {
                let id: i64 = row.get(0);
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

// A picker finds a contact by name, own email or the work email of an
// affiliation (DESIGN.md Forms), the email paths the Contacts list searches.
bilibi_records::declare!(
    "core/person",
    RecordKind::new("person", "persons", &RECORDS)
        .page("/contacts/{id}")
        .searches(&["email", "work.work_email:list"])
);
