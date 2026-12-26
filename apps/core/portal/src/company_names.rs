//! Company names and invitation choices shared by the staff page and the contact panel.
use crate::web::Pages;
use bilibi_database::{Db, Error, Result};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_tenancy::Scope;
use bilibi_ui::Choice;
use std::collections::HashMap;

impl Pages {
    pub(crate) async fn company_names(
        &self,
        db: &Db,
        scope: &Scope,
        ids: impl Iterator<Item = i64>,
    ) -> Result<HashMap<i64, String>> {
        let ids: Vec<_> = ids.filter_map(|id| OrganisationId::new(id).ok()).collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let client = db.get().await?;
        Ok(self
            .proofs
            .organisations_named(&**client, scope, &ids)
            .await?
            .into_iter()
            .map(|company| (company.id.get(), company.name))
            .collect())
    }

    pub(crate) async fn invite_affiliations(
        &self,
        db: &Db,
        scope: &Scope,
        person: PersonId,
    ) -> Result<Option<Vec<bilibi_affiliation::Affiliation>>> {
        let query = bilibi_affiliation::Search {
            person_id: Some(person),
            page_size: 100,
            ..bilibi_affiliation::Search::default()
        };
        match self.affiliations.search(db, scope, &query).await {
            Ok(page) => Ok(Some(page.entries)),
            Err(Error::Forbidden) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn affiliation_choices(
        &self,
        db: &Db,
        scope: &Scope,
        person: PersonId,
    ) -> Result<Option<Vec<Choice>>> {
        let Some(entries) = self.invite_affiliations(db, scope, person).await? else {
            return Ok(None);
        };
        let ids = entries
            .iter()
            .map(|entry| entry.affiliation.organisation_id.get());
        let names = self.company_names(db, scope, ids).await?;
        // Keep a separate choice for each position, in the owner's order.
        let choices = entries
            .into_iter()
            .map(|entry| {
                let id = entry.affiliation.organisation_id.get();
                let name = names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("Company {id}"));
                Choice::new(name, entry.id.get().to_string())
            })
            .collect();
        Ok(Some(choices))
    }
}
