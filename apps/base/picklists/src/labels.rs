//! Many codes' labels at once, for readers that show codes in bulk.
use crate::{
    values::{home, COLUMNS},
    Label, PickLists, PickValue,
};
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use std::collections::HashMap;
use tokio_postgres::GenericClient;

impl PickLists {
    /// Every stored code's label in the reader's language, retired values
    /// included: how a report or export shows many codes with one read.
    pub async fn labels(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        list: &str,
    ) -> Result<HashMap<String, String>> {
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

    /// Labels and retirement state for the codes shown on a page.
    /// Unknown codes have no entry, as with a single `label` read.
    pub async fn labels_for_codes(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        list: &str,
        codes: &[&str],
    ) -> Result<HashMap<String, Label>> {
        if codes.is_empty() {
            return Ok(HashMap::new());
        }
        let list = self.resolve(client, scope, list).await?;
        let Some(tenant) = home(client, scope, &list).await? else {
            return Ok(HashMap::new());
        };
        let language = self.language(client, scope).await?;
        let rows = client.query(
            &format!("SELECT {COLUMNS} FROM base_picklist_values WHERE tenant_id=$1 AND list=$2 AND code=ANY($3)"),
            &[&tenant, &list.key, &codes],
        ).await?;
        let mut labels = HashMap::with_capacity(rows.len());
        for row in rows {
            let value = PickValue::from_row(&row, list.declaration)?;
            let label = Label {
                text: value.label_in(language).to_owned(),
                retired: value.retired(),
            };
            labels.insert(value.code, label);
        }
        Ok(labels)
    }
}
