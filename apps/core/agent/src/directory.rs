//! Names AI connections for Base screens (Record History, Data Mutations, Audit
//! Actions) without Base importing Core. Covers tenant-bound and portable
//! connections that acted in `scope.tenant()`, including revoked historical
//! connections, while never leaking connections from another tenant.
use bilibi_database::{Error, Result};
use bilibi_principal_directory::{
    DirectoryClient, DirectoryFuture, PrincipalDirectory, PrincipalKind, PrincipalProvider,
};
use bilibi_tenancy::Scope;
use std::{collections::HashMap, sync::Arc};

pub(crate) struct ConnectionDirectory;

impl PrincipalProvider for ConnectionDirectory {
    fn kind(&self) -> PrincipalKind {
        PrincipalKind::AgentConnection
    }

    fn names<'a>(
        &'a self,
        client: &'a dyn DirectoryClient,
        scope: &'a Scope,
        ids: &'a [i64],
    ) -> DirectoryFuture<'a, HashMap<i64, String>> {
        Box::pin(async move {
            bounded(ids)?;
            let tenant = scope.tenant();
            let rows = client
                .query(
                    "SELECT c.id, \
                            COALESCE(NULLIF(btrim(c.display_label), ''), c.agent_id) AS label, \
                            COALESCE(c.handle, '') AS handle \
                     FROM core_agent_connections c \
                     WHERE c.id = ANY($2) \
                       AND ( \
                         c.tenant_id = $1 \
                         OR c.acting_tenant_id = $1 \
                         OR (c.identity_id IS NOT NULL AND EXISTS ( \
                           SELECT 1 FROM users u WHERE u.tenant_id = $1 AND u.identity_id = c.identity_id \
                         )) \
                       )",
                    &[&tenant, &ids],
                )
                .await?;
            Ok(rows
                .iter()
                .filter_map(|row| {
                    let id: i64 = row.get(0);
                    let label: String = row.get(1);
                    let handle: String = row.get(2);
                    let formatted = format_label(&label, &handle);
                    (!formatted.is_empty()).then_some((id, formatted))
                })
                .collect())
        })
    }
}

pub(crate) fn bind(
    services: &bilibi_module_registry::Services,
) -> bilibi_module_registry::Result<()> {
    services
        .get::<PrincipalDirectory>("base/principal_directory.directory")?
        .bind("core/agent", Arc::new(ConnectionDirectory))
}

fn bounded(ids: &[i64]) -> Result<()> {
    if ids.len() > bilibi_principal_directory::MAX_CEILING {
        Err(Error::Invalid)
    } else {
        Ok(())
    }
}

fn format_label(label: &str, handle: &str) -> String {
    let name = label.trim();
    let handle = handle.trim().trim_start_matches('@');
    match (name.is_empty(), handle.is_empty()) {
        (false, false) => {
            if name.trim_start_matches('@').eq_ignore_ascii_case(handle) {
                format!("@{handle}")
            } else {
                format!("{name} (@{handle})")
            }
        }
        (true, false) => format!("@{handle}"),
        (false, true) => name.to_owned(),
        (true, true) => String::new(),
    }
}
bilibi_table_columns::owned_table! { "core/agent",
    bilibi_table_columns::OwnedTable::new("core_agent_connections")
        .named(bilibi_table_columns::NameSource::Column("handle"))
        .labels(&[
            ("chat_app_url", "Chat app address"),
            ("chat_push_last_at", "Last chat push"),
            ("oauth_scope", "OAuth scope"),
            ("chat_push_last_error", "Last chat push error"),
            ("chat_push_last_status", "Last chat push status"),
        ])
        .exclude(&[
            ("chat_push_url", "The address may carry a secret"),
            ("identity_id", "An internal key of the program"),
            ("provider_link", "An internal key of the program"),
            ("provider_public", "An internal key of the program"),
            ("provider_version", "An internal key of the program"),
            ("sign_in_link_id", "An internal key of the program"),
            ("acting_company_id", "Where the connection works in another tenant"),
            ("acting_tenant_id", "Where the connection works in another tenant"),
            ("acting_user_id", "Where the connection works in another tenant"),
            ("previous_company_id", "Where the connection works in another tenant"),
            ("previous_tenant_id", "Where the connection works in another tenant"),
            ("previous_user_id", "Where the connection works in another tenant"),
        ])
}
