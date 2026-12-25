//! The mailbox a company's provider has verified: where that tenant account,
//! and no other, can be recovered. It is kept apart from the contact address
//! SCIM writes and from the sign-in identity.
use super::config::{self, IdentityConfiguration};
use super::ExternalIdentity;
use bilibi_database::{Change, MutationTransaction, Result};
use serde_json::{json, Value};

pub(super) async fn record(
    tx: &mut MutationTransaction<'_>,
    configuration: &IdentityConfiguration,
    user: i64,
    identity: &ExternalIdentity,
) -> Result<()> {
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
            "SELECT u.recovery_email FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.kind='staff' WHERE u.tenant_id=$1 AND u.id=$2 AND i.email LIKE '%.invalid' AND u.recovery_email IS DISTINCT FROM $3 FOR UPDATE OF u",
            &[&tenant, &user, &email],
        )
        .await?
    else {
        return Ok(());
    };
    let previous: Option<String> = row.get(0);
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute(
                "UPDATE users SET recovery_email=$3,recovery_verified_at=now(),updated_at=now() WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &user, &email],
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
