//! Names for the people and accounts a Privacy page shows, read once per
//! render through the principal directory. A principal it cannot name keeps
//! its durable label (`User 7`, `Person 3`), never a bare number.
use bilibi_principal_directory::{
    DirectoryClient, PrincipalDirectory, PrincipalKind, PrincipalRef, Query,
};
use bilibi_tenancy::Scope;
use std::collections::HashMap;

/// The kinds of principal a Privacy row references.
#[derive(Clone, Copy)]
pub(crate) enum Who {
    User,
    Person,
}

impl Who {
    fn kind(self) -> PrincipalKind {
        match self {
            Self::User => PrincipalKind::User,
            Self::Person => PrincipalKind::Person,
        }
    }
}

pub(crate) struct Names {
    names: HashMap<(PrincipalKind, i64), String>,
}

impl Names {
    pub(crate) async fn read(
        directory: &PrincipalDirectory,
        client: &dyn DirectoryClient,
        scope: &Scope,
        ids: impl IntoIterator<Item = (Who, i64)>,
    ) -> Self {
        let mut candidates: Vec<PrincipalRef> = ids
            .into_iter()
            .filter_map(|(who, id)| PrincipalRef::new(who.kind(), id).ok())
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
                .map(|named| ((named.principal.kind(), named.principal.id()), named.name))
                .collect(),
        }
    }

    pub(crate) fn user(&self, id: i64) -> String {
        self.label(PrincipalKind::User, id)
    }

    pub(crate) fn person(&self, id: i64) -> String {
        self.label(PrincipalKind::Person, id)
    }

    /// The person's name, or nothing when the directory has none.
    pub(crate) fn known_person(&self, id: i64) -> Option<String> {
        self.names.get(&(PrincipalKind::Person, id)).cloned()
    }

    fn label(&self, kind: PrincipalKind, id: i64) -> String {
        self.names
            .get(&(kind, id))
            .cloned()
            .or_else(|| {
                PrincipalRef::new(kind, id)
                    .ok()
                    .map(|one| one.durable_label())
            })
            .unwrap_or_default()
    }
}
