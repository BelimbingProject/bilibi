//! The one place that works out who a request's person is: merged contacts are
//! one person, so every step takes the surviving record and all the records
//! merged into it from here, and hands that set to the stores, the grants and
//! the holds.
use crate::{
    names::{Names, Who},
    RequestKind,
};
use bilibi_database::{Error, Result};
use bilibi_party_ids::PersonId;
use bilibi_personal_data::{People, ERASED};
use bilibi_principal_directory::{DirectoryClient, PrincipalDirectory};
use bilibi_records::Records;
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

/// Every contact record of the person `person` belongs to now, in `tenant`:
/// `person` may be the survivor, or have been merged since it was recorded.
pub(crate) async fn people(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    person: PersonId,
) -> Result<People> {
    let survivors = Records::survivors_sql();
    let rows = sql
        .query(
            &format!(
                "WITH survivor AS (SELECT coalesce((SELECT r.to_id FROM ({survivors}) r \
                   WHERE r.tenant_id=$1 AND r.kind='person' AND r.from_id=$2),$2) AS id) \
                 SELECT id::bigint,true FROM survivor \
                 UNION ALL SELECT r.from_id::bigint,false FROM ({survivors}) r JOIN survivor s ON r.to_id=s.id \
                 WHERE r.tenant_id=$1 AND r.kind='person'"
            ),
            &[&tenant, &person.get().to_string()],
        )
        .await?;
    let (mut survivor, mut merged) = (person, Vec::new());
    for row in rows {
        let id = PersonId::new(row.get(0)).map_err(|_| Error::Internal)?;
        if row.get(1) {
            survivor = id;
        } else {
            merged.push(id);
        }
    }
    Ok(People::new(survivor, merged))
}

/// Who a request reaches, for the person deciding it.
pub(crate) struct Reach {
    /// The person's name, as their surviving contact has it.
    pub(crate) person: String,
    /// How many contacts were merged into the person, and the names they have.
    merged: (usize, Vec<String>),
    /// The names of the accounts linked to any of the person's contacts.
    accounts: Vec<String>,
}
impl Reach {
    pub(crate) async fn read(
        directory: &PrincipalDirectory,
        client: &dyn DirectoryClient,
        scope: &Scope,
        people: &People,
    ) -> Result<Self> {
        let accounts = directory
            .accounts_of(client, scope, &people.ids())
            .await
            .map_err(|_| Error::Internal)?;
        let ids = (accounts.iter().map(|id| (Who::User, *id)))
            .chain(people.ids().into_iter().map(|id| (Who::Person, id)));
        let names = Names::read(directory, client, scope, ids).await;
        // Duplicates of one person often share a name: each is said once. A
        // merged contact nobody can name any more is only counted.
        let mut merged: Vec<String> = people
            .merged()
            .iter()
            .filter_map(|id| names.known_person(id.get()))
            .filter(|name| name != ERASED)
            .collect();
        merged.sort();
        merged.dedup();
        Ok(Self {
            person: names.person(people.survivor().get()),
            merged: (people.merged().len(), merged),
            accounts: accounts.iter().map(|id| names.user(*id)).collect(),
        })
    }
    /// What the request reaches beside the one contact, as element ID, label
    /// and value; nothing when there is only that contact.
    pub(crate) fn lines(&self, kind: RequestKind) -> Vec<(&'static str, &'static str, String)> {
        let erasure = kind == RequestKind::Erasure;
        let mut lines = Vec::new();
        if !self.accounts.is_empty() {
            let label = match (erasure, self.accounts.len()) {
                (true, 1) => "Also erases the linked account",
                (true, _) => "Also erases the linked accounts",
                (false, 1) => "Also exports the linked account",
                (false, _) => "Also exports the linked accounts",
            };
            lines.push(("privacy-request-accounts", label, self.accounts.join(", ")));
        }
        let (count, names) = &self.merged;
        if *count > 0 {
            let label = if erasure {
                "Also erases merged contacts"
            } else {
                "Also exports merged contacts"
            };
            let value = if names.is_empty() {
                count.to_string()
            } else if names.len() == *count {
                names.join(", ")
            } else {
                format!("{} ({count} contacts)", names.join(", "))
            };
            lines.push(("privacy-request-merged", label, value));
        }
        lines
    }
}
