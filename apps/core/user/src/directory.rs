//! Names accounts for Base screens. Deleted accounts and other tenants resolve
//! to no name, so the asking screen keeps its row and shows the durable ID.
//! A customer account (ADR 16) keeps its name, so audit can label its writes,
//! but staff pickers never find one.
use bilibi_principal_directory::{
    DirectoryClient, DirectoryFuture, PrincipalKind, PrincipalProvider,
};
use bilibi_security::Scope;
use bilibi_tenancy::ReadClient;
use std::collections::HashMap;

pub struct UserDirectory;
impl PrincipalProvider for UserDirectory {
    fn kind(&self) -> PrincipalKind {
        PrincipalKind::User
    }
    fn names<'a>(
        &'a self,
        client: &'a dyn DirectoryClient,
        scope: &'a Scope,
        ids: &'a [i64],
    ) -> DirectoryFuture<'a, HashMap<i64, String>> {
        Box::pin(async move {
            let tenant = scope.tenant();
            let rows = client
                .query(
                    "SELECT id,name FROM users WHERE tenant_id=$1 AND id=ANY($2) AND deleted_at IS NULL",
                    &[&tenant, &ids],
                )
                .await?;
            Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
        })
    }
    /// Email is an account attribute Base never sees; position() avoids LIKE escaping.
    fn search<'a>(
        &'a self,
        client: &'a dyn DirectoryClient,
        scope: &'a Scope,
        ids: &'a [i64],
        needle: &'a str,
    ) -> DirectoryFuture<'a, Vec<i64>> {
        Box::pin(async move {
            let tenant = scope.tenant();
            let rows = client
                .query(
                    "SELECT u.id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=ANY($2) AND u.deleted_at IS NULL AND u.kind='staff' AND position($3 in lower(COALESCE(u.work_email,i.email)))>0",
                    &[&tenant, &ids, &needle],
                )
                .await?;
            Ok(rows.iter().map(|row| row.get(0)).collect())
        })
    }
    /// As the personal-data store finds them; one already anonymised holds
    /// nothing more.
    fn of_people<'a>(
        &'a self,
        client: &'a dyn DirectoryClient,
        scope: &'a Scope,
        people: &'a [i64],
    ) -> DirectoryFuture<'a, Vec<i64>> {
        Box::pin(async move {
            let rows = client
                .query(
                    "SELECT id FROM users WHERE tenant_id=$1 AND person_id=ANY($2) AND anonymised_at IS NULL ORDER BY id",
                    &[&scope.tenant(), &people],
                )
                .await?;
            Ok(rows.iter().map(|row| row.get(0)).collect())
        })
    }
    /// A reader opens an account page under the account detail page's rule.
    fn pages<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [i64],
    ) -> DirectoryFuture<'a, HashMap<i64, String>> {
        Box::pin(async move {
            let readable = crate::records::readable_ids(client, scope, ids).await?;
            Ok(readable
                .into_iter()
                .map(|id| (id, format!("/users/{id}")))
                .collect())
        })
    }
}

/// Names the accounts another list's column refers to, as [`UserDirectory`]
/// does: the reader's tenant only, and a removed account has no name.
fn account_names<'a>(
    client: &'a dyn ReadClient,
    scope: &'a Scope,
    ids: &'a [String],
) -> bilibi_tenancy::ProofFuture<'a, HashMap<String, String>> {
    Box::pin(async move {
        Ok(client
            .query(
                "SELECT id::text,name FROM users WHERE tenant_id=$1 AND id=ANY($2::text[]::bigint[]) AND deleted_at IS NULL",
                &[&scope.tenant(), &ids],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    })
}
bilibi_table_columns::owned_table! { "core/user",
    bilibi_table_columns::OwnedTable::new("users")
        .named(bilibi_table_columns::NameSource::Read(account_names))
        .exclude(&[("identity_id", "The key of the sign-in behind the email, which lists show"), ("work_email", "Lists show it as the email"), ("recovery_email", "Used only to send recovery links"), ("recovery_verified_at", "Lists show it as Email verified")])
}
