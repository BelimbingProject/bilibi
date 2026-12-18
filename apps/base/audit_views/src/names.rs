//! Account and AI connection names for Audit pages, read once per render
//! through the principal directory. Anything it cannot name keeps a durable
//! label (`User #7`, `AI connection #4`).
use bilibi_principal_directory::{
    DirectoryClient, PrincipalDirectory, PrincipalKind, PrincipalRef, Query,
};
use bilibi_tenancy::Scope;
use std::collections::HashMap;

pub(crate) struct Names {
    users: HashMap<i64, String>,
    connections: HashMap<i64, String>,
}

impl Names {
    pub(crate) async fn read<'a>(
        directory: &PrincipalDirectory,
        client: &dyn DirectoryClient,
        scope: &Scope,
        actors: impl IntoIterator<Item = (&'a str, i64, Option<i64>, Option<i64>)>,
    ) -> Self {
        Self::read_with_users(directory, client, scope, actors, std::iter::empty()).await
    }

    pub(crate) async fn read_with_users<'a>(
        directory: &PrincipalDirectory,
        client: &dyn DirectoryClient,
        scope: &Scope,
        actors: impl IntoIterator<Item = (&'a str, i64, Option<i64>, Option<i64>)>,
        extra_users: impl IntoIterator<Item = i64>,
    ) -> Self {
        let mut candidates = Vec::new();
        for (actor_type, actor_id, impersonator_id, connection_id) in actors {
            if actor_type == "user" || (actor_type == "agent" && connection_id.is_some()) {
                if let Ok(principal) = PrincipalRef::new(PrincipalKind::User, actor_id) {
                    candidates.push(principal);
                }
            }
            if let Some(id) = impersonator_id {
                if let Ok(principal) = PrincipalRef::new(PrincipalKind::User, id) {
                    candidates.push(principal);
                }
            }
            if let Some(id) = connection_id {
                if let Ok(principal) = PrincipalRef::new(PrincipalKind::AgentConnection, id) {
                    candidates.push(principal);
                }
            }
        }
        for id in extra_users {
            if let Ok(principal) = PrincipalRef::new(PrincipalKind::User, id) {
                candidates.push(principal);
            }
        }
        candidates.sort();
        candidates.dedup();
        if candidates.is_empty() {
            return Self::empty();
        }
        let Ok(ranked) = directory
            .rank(client, scope, &candidates, &Query::default())
            .await
        else {
            return Self::empty();
        };
        let mut users = HashMap::new();
        let mut connections = HashMap::new();
        for named in ranked.named {
            match named.principal.kind() {
                PrincipalKind::User => {
                    users.insert(named.principal.id(), named.name);
                }
                PrincipalKind::AgentConnection => {
                    connections.insert(named.principal.id(), named.name);
                }
                _ => {}
            }
        }
        Self { users, connections }
    }

    fn empty() -> Self {
        Self {
            users: HashMap::new(),
            connections: HashMap::new(),
        }
    }

    pub(crate) fn get(&self, id: i64) -> Option<&str> {
        self.users.get(&id).map(String::as_str)
    }

    pub(crate) fn user(
        &self,
        actor_type: &str,
        id: i64,
        connection_id: Option<i64>,
    ) -> Option<&str> {
        (actor_type == "user" || (actor_type == "agent" && connection_id.is_some()))
            .then(|| self.get(id))
            .flatten()
    }

    pub(crate) fn connection(&self, id: i64) -> Option<&str> {
        self.connections.get(&id).map(String::as_str)
    }
}
