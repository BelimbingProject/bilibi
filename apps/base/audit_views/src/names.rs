//! Account names for Audit pages, read once per render through the principal
//! directory. An account it cannot name keeps the durable label (`User 7`).
use bilibi_principal_directory::{
    DirectoryClient, PrincipalDirectory, PrincipalKind, PrincipalRef, Query,
};
use bilibi_tenancy::Scope;
use std::collections::HashMap;

pub(crate) struct Names {
    names: HashMap<i64, String>,
}

impl Names {
    pub(crate) async fn read(
        directory: &PrincipalDirectory,
        client: &dyn DirectoryClient,
        scope: &Scope,
        ids: impl IntoIterator<Item = i64>,
    ) -> Self {
        let mut candidates: Vec<PrincipalRef> = ids
            .into_iter()
            .filter_map(|id| PrincipalRef::new(PrincipalKind::User, id).ok())
            .collect();
        candidates.sort();
        candidates.dedup();
        if candidates.is_empty() {
            return Self {
                names: HashMap::new(),
            };
        }
        let Ok(ranked) = directory
            .rank(client, scope, &candidates, &Query::default())
            .await
        else {
            return Self {
                names: HashMap::new(),
            };
        };
        Self {
            names: ranked
                .named
                .into_iter()
                .map(|named| (named.principal.id(), named.name))
                .collect(),
        }
    }

    pub(crate) fn get(&self, id: i64) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }
}
