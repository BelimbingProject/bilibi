//! The one place that works out who a request's person is: merged contacts are
//! one person, so a request reaches the surviving record and all the records
//! merged into it. The set is saved on the request when it is sent for approval
//! or approved, and every later step hands the stores, the grants and the holds
//! exactly that set.
use crate::{
    names::{Names, Who},
    RequestKind, RequestView,
};
use bilibi_database::{Error, Result};
use bilibi_party_ids::PersonId;
use bilibi_personal_data::{People, ERASED};
use bilibi_principal_directory::{DirectoryClient, PrincipalDirectory};
use bilibi_records::Records;
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

/// The contact records `request` reaches: the set saved on it, else every
/// record of the person its contact belongs to now, in `tenant`.
pub(crate) async fn people(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    request: &RequestView,
) -> Result<People> {
    if let Some((survivor, merged)) = request.people.split_first() {
        let id = |id: &i64| PersonId::new(*id).map_err(|_| Error::Internal);
        let merged = merged.iter().map(id).collect::<Result<Vec<_>>>()?;
        return Ok(People::new(id(survivor)?, merged));
    }
    contacts_of(sql, tenant, request.person).await
}

/// Every contact record of the person `person` belongs to now, in `tenant`,
/// whichever of them it is.
pub(crate) async fn contacts_of(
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

/// The names that fit in one line of an approval summary, then how many more.
fn listed(names: &[String]) -> String {
    let (mut line, mut left) = (String::new(), names.len());
    for name in names {
        if !line.is_empty() {
            if line.len() + name.len() > 1000 {
                break;
            }
            line.push_str(", ");
        }
        line.push_str(name);
        left -= 1;
    }
    if left > 0 {
        line.push_str(&format!(" and {left} more"));
    }
    line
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
            .filter_map(|id| names.known(Who::Person, id.get()))
            .filter(|name| name != ERASED)
            .collect();
        merged.sort();
        merged.dedup();
        Ok(Self {
            person: names.person(people.survivor().get()),
            merged: (people.merged().len(), merged),
            // An account often has the person's own name: its number tells
            // the two apart.
            accounts: accounts
                .iter()
                .map(|id| match names.known(Who::User, *id) {
                    Some(name) => format!("{name} (account #{id})"),
                    None => names.user(*id),
                })
                .collect(),
        })
    }
    /// What the request reaches beside the one contact, as element ID, label
    /// and value; nothing when there is only that contact.
    pub(crate) fn lines(&self, kind: RequestKind) -> Vec<(&'static str, &'static str, String)> {
        let erasure = kind == RequestKind::Erasure;
        let mut lines = Vec::new();
        if !self.accounts.is_empty() {
            let label = match (erasure, self.accounts.len()) {
                (true, 1) => "Linked account included in erasure",
                (true, _) => "Linked accounts included in erasure",
                (false, 1) => "Also exports the linked account",
                (false, _) => "Also exports the linked accounts",
            };
            lines.push(("privacy-request-accounts", label, listed(&self.accounts)));
        }
        let (count, names) = &self.merged;
        if *count > 0 {
            let label = if erasure {
                "Merged contacts included in erasure"
            } else {
                "Also exports merged contacts"
            };
            let value = if names.is_empty() {
                count.to_string()
            } else if names.len() == *count {
                listed(names)
            } else {
                format!("{} ({count} contacts)", listed(names))
            };
            lines.push(("privacy-request-merged", label, value));
        }
        lines
    }
}
