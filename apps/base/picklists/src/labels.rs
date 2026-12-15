//! Many codes' labels at once, for readers that show codes in bulk.
use crate::PickLists;
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

impl PickLists {
    /// Every stored code's label in the reader's language, retired values
    /// included: how a report or export shows many codes with one read.
    pub async fn labels(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        list: &str,
    ) -> Result<std::collections::HashMap<String, String>> {
        let list = &self.resolve(client, scope, list).await?;
        let language = self.locales.resolve(client, scope, None).await?.language;
        Ok(self
            .rows(client, scope, list, "")
            .await?
            .into_iter()
            .map(|value| {
                let label = value.label_in(language).to_owned();
                (value.code, label)
            })
            .collect())
    }
}
