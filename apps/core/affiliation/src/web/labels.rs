//! Names of the companies or contacts on an affiliation panel.
use super::{Host, Panel};
use crate::{Affiliation, OrganisationId};
use bilibi_database::{Db, Error, Result};
use bilibi_principal_directory::{PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::Scope;
use std::collections::HashMap;

impl Panel {
    pub(super) async fn party_labels(
        &self,
        db: &Db,
        scope: &Scope,
        found: &[Affiliation],
        company_ids: impl Iterator<Item = OrganisationId>,
    ) -> Result<HashMap<i64, String>> {
        let client = db.get().await?;
        match self.host {
            Host::Person(_) => {
                let ids: Vec<_> = company_ids.collect();
                let companies = self
                    .pages
                    .proofs
                    .organisations_named(&**client, scope, &ids)
                    .await?;
                Ok(companies
                    .into_iter()
                    .map(|company| (company.id.get(), company.name))
                    .collect())
            }
            Host::Organisation(_) => {
                let persons: Vec<_> = found
                    .iter()
                    .map(|a| {
                        PrincipalRef::new(PrincipalKind::Person, a.affiliation.person_id.get())
                    })
                    .collect::<std::result::Result<_, _>>()
                    .map_err(|_| Error::Internal)?;
                if persons.is_empty() {
                    return Ok(HashMap::new());
                }
                let ranked = self
                    .pages
                    .directory
                    .rank(&**client, scope, &persons, &Query::default())
                    .await
                    .map_err(|_| Error::Internal)?;
                Ok(persons
                    .into_iter()
                    .map(|principal| (principal.id(), ranked.label(principal)))
                    .collect())
            }
        }
    }
}
