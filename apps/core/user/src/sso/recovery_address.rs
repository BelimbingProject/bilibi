//! The mailbox a company's provider has verified: where that tenant account,
//! and no other, can be recovered. It is kept apart from the contact address
//! SCIM writes and from the sign-in identity.
use super::config;
use super::{change, Connection, ExternalIdentity};
use bilibi_database::{Change, MutationTransaction, Result};
use serde_json::{json, Value};

pub(super) async fn record(
    tx: &mut MutationTransaction<'_>,
    connection: &Connection,
    user: i64,
    identity: &ExternalIdentity,
) -> Result<()> {
    let (configuration, provider) = (&connection.config, connection.id);
    let claims = &identity.claims;
    let Some(email) = config::claim(claims, &configuration.email_claim)
        .and_then(Value::as_str)
        .and_then(|email| crate::accounts::validate_email(email).ok())
        .map(|email| email.to_lowercase())
    else {
        return Ok(());
    };
    let domains = &configuration.allowed_email_domains;
    let allowed = domains.is_empty()
        || email
            .rsplit_once('@')
            .is_some_and(|(_, domain)| domains.iter().any(|d| d == domain));
    if config::claim(claims, &configuration.email_verified_claim) != Some(&json!(true)) || !allowed
    {
        return Ok(());
    }
    let tenant = tx.context().tenant;
    let Some(row) = tx
        .sql()
        .query_opt(
            "SELECT u.recovery_email FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.kind='staff' WHERE u.tenant_id=$1 AND u.id=$2 AND i.email LIKE '%.invalid' AND (u.recovery_email IS DISTINCT FROM $3 OR u.recovery_providers[cardinality(u.recovery_providers)] IS DISTINCT FROM $4) FOR UPDATE OF u",
            &[&tenant, &user, &email, &provider],
        )
        .await?
    else {
        return Ok(());
    };
    let previous: Option<String> = row.get(0);
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute(
                "UPDATE users SET recovery_email=$3,recovery_verified_at=now(),recovery_providers=array_append(array_remove(recovery_providers,$4),$4),updated_at=now() WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &user, &email, &provider],
            )
            .await?;
            Ok((
                (),
                vec![Change {
                    kind: "user".into(),
                    id: user,
                    old: json!({"recovery_email": previous}),
                    new: json!({"recovery_email": email}),
                }],
            ))
        })
    })
    .await
}

pub(super) async fn unlink(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    provider: i64,
    user: i64,
) -> Result<()> {
    let supplied = tx
        .sql()
        .query_opt(
            "SELECT i.id,i.email LIKE '%.invalid',u.recovery_email,u.recovery_providers[cardinality(u.recovery_providers)]=$3 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2 AND $3=ANY(u.recovery_providers) FOR UPDATE OF u,i",
            &[&tenant, &user, &provider],
        )
        .await?
        .map(|row| {
            (
                row.get::<_, i64>(0),
                row.get::<_, bool>(1),
                row.get::<_, Option<String>>(2),
                row.get::<_, bool>(3),
            )
        });
    tx.mutate(move |sql| {
        Box::pin(async move {
            let rows = sql.query("DELETE FROM user_external_identities WHERE tenant_id=$1 AND provider_id=$2 AND user_id=$3 RETURNING id", &[&tenant, &provider, &user]).await?;
            let mut changes: Vec<Change> = rows
                .iter()
                .map(|row| change("user.external_identity", row.get(0), json!({"provider":provider,"user":user,"linked":true}), json!(null)))
                .collect();
            let Some((identity, company, address, current)) = supplied else {
                return Ok(((), changes));
            };
            sql.execute("UPDATE users SET recovery_providers=array_remove(recovery_providers,$3),recovery_email=CASE WHEN NOT $4 THEN recovery_email END,recovery_verified_at=CASE WHEN NOT $4 THEN recovery_verified_at END,updated_at=now() WHERE tenant_id=$1 AND id=$2", &[&tenant, &user, &provider, &current]).await?;
            if current && address.is_some() {
                changes.push(change("user", user, json!({"recovery_email":address}), json!({"recovery_email":null})));
            }
            if company {
                sql.execute("DELETE FROM password_reset_tokens WHERE identity_id=$1", &[&identity]).await?;
                if sql.execute("UPDATE user_identities SET password_hash='!unlinked',password_version=password_version+1,updated_at=now() WHERE id=$1 AND password_hash<>'!unlinked'", &[&identity]).await? == 1 {
                    changes.push(change("user_identity", identity, json!({"password_hash":"previous"}), json!({"password_hash":"removed"})));
                }
            }
            Ok(((), changes))
        })
    })
    .await
}
