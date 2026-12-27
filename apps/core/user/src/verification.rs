//! Signed, expiring email-verification links bound to an address assignment.
//! Signing needs `BILIBI_USER_SIGNING_KEY` (64 hex characters), kept apart from
//! the Settings and Media keys; without it verification is unavailable.
use crate::{CredentialError, UserService};
use bilibi_database::{Change, Context, Db, Error, MutationTransaction};
use bilibi_mail::{Address, Message};
use bilibi_tenancy::Scope;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::Sha256;
use tokio_postgres::GenericClient;

const MAX_AGE_SECONDS: i64 = 3600;

/// No Debug: the key must never reach a log.
pub struct Signer {
    key: Option<Vec<u8>>,
}
#[derive(Debug, Eq, PartialEq)]
pub enum Verification {
    Verified,
    AlreadyVerified,
}
impl Signer {
    pub fn from_hex(key: Option<&str>) -> Self {
        let key = key
            .filter(|key| key.len() == 64 && key.is_ascii())
            .and_then(|key| {
                (0..32)
                    .map(|index| u8::from_str_radix(&key[index * 2..index * 2 + 2], 16).ok())
                    .collect()
            });
        Self { key }
    }
    fn mac(
        &self,
        tenant: i64,
        user: i64,
        recipient: &Recipient,
        issued: i64,
    ) -> Result<Hmac<Sha256>, CredentialError> {
        let key = self
            .key
            .as_deref()
            .ok_or(CredentialError::VerificationUnavailable)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(key)
            .map_err(|_| CredentialError::VerificationUnavailable)?;
        mac.update(
            format!(
                "bilibi-user-email-verification-v2|{tenant}|{user}|{}|{}|{}|{issued}",
                recipient.identity, recipient.email_assignment_version, recipient.email,
            )
            .as_bytes(),
        );
        Ok(mac)
    }
    fn sign(
        &self,
        tenant: i64,
        user: i64,
        recipient: &Recipient,
    ) -> Result<String, CredentialError> {
        let issued = recipient.now;
        let tag = self
            .mac(tenant, user, recipient, issued)?
            .finalize()
            .into_bytes();
        let tag: String = tag.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(format!("v2.{tenant}.{user}.{issued}.{tag}"))
    }
}
fn decode_hex(text: &str) -> Option<Vec<u8>> {
    (text.len().is_multiple_of(2) && text.is_ascii())
        .then(|| {
            (0..text.len() / 2)
                .map(|index| u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok())
                .collect()
        })
        .flatten()
}

const RECIPIENT: &str = "SELECT i.id,i.email,i.email_verified_at IS NOT NULL,
    extract(epoch FROM clock_timestamp())::bigint,
    i.verification_sent_at > clock_timestamp() - interval '1 minute',i.email_assignment_version
    FROM users u JOIN user_identities i ON i.id=u.identity_id
    JOIN tenants t ON t.id=u.tenant_id
    WHERE u.tenant_id=$1 AND u.id=$2 AND u.kind='staff' AND u.work_email IS NULL
    AND lower(i.email) NOT LIKE '%.invalid'
    AND u.status='active' AND u.deleted_at IS NULL
    AND i.status='active' AND i.deleted_at IS NULL
    AND t.status='active' AND t.deleted_at IS NULL";

struct Recipient {
    identity: i64,
    email: String,
    verified: bool,
    now: i64,
    recent: bool,
    email_assignment_version: i64,
}

async fn recipient(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    user: i64,
    lock: bool,
) -> Result<Option<Recipient>, Error> {
    let query = if lock {
        format!("{RECIPIENT} FOR UPDATE OF u,i FOR SHARE OF t")
    } else {
        RECIPIENT.to_owned()
    };
    let Some(row) = sql.query_opt(&query, &[&tenant, &user]).await? else {
        return Ok(None);
    };
    Ok(Some(Recipient {
        identity: row.get(0),
        email: row.get(1),
        verified: row.get(2),
        now: row.get(3),
        recent: row.get::<_, Option<bool>>(4).unwrap_or(false),
        email_assignment_version: row.get(5),
    }))
}

struct Delivery {
    identity: i64,
    message: Message,
    link: String,
}

impl UserService {
    pub(crate) fn verification_configured(&self) -> bool {
        self.signer.key.is_some()
    }

    /// Whether Profile may offer a link: the same recipient a send requires.
    pub(crate) async fn can_send_verification(
        &self,
        sql: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<bool, Error> {
        Ok(self.verification_configured()
            && recipient(sql, scope.tenant(), scope.user(), false)
                .await?
                .is_some_and(|to| !to.verified))
    }

    async fn prepare_verification(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
    ) -> Result<Option<Delivery>, CredentialError> {
        self.sessions.require_portable_authority(sql, scope).await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let to = recipient(sql, tenant, user, true)
            .await?
            .ok_or(Error::Forbidden)?;
        if to.verified {
            return Err(CredentialError::AlreadyVerified);
        }
        let token = self.signer.sign(tenant, user, &to)?;
        if to.recent {
            return Ok(None);
        }
        let link = format!("{}/verify-email/{token}", self.origin);
        let wording = self
            .templates
            .platform_wording(crate::wording::EMAIL_VERIFICATION, &[])?;
        let address = Address::new(None, &to.email).map_err(|_| Error::Invalid)?;
        let message = Message::text(
            address,
            wording["subject"].clone(),
            crate::wording::around_link(&wording, &link),
        );
        Ok(Some(Delivery {
            identity: to.identity,
            message,
            link,
        }))
    }

    // Reserve the minute on the locked identity, in the caller's transaction.
    // A rolled-back profile change never spends the mail budget.
    async fn reserve_verification(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<Option<Delivery>, CredentialError> {
        let Some(mail) = self.prepare_verification(tx.sql(), scope).await? else {
            return Ok(None);
        };
        let identity = mail.identity;
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE user_identities SET verification_sent_at=clock_timestamp() WHERE id=$1",
                    &[&identity],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: "user_identity".into(),
                        id: identity,
                        old: json!({}),
                        new: json!({"email_confirmation":"requested"}),
                    }],
                ))
            })
        })
        .await?;
        Ok(Some(mail))
    }

    /// Emails the signed-in account a verification link for its current address.
    pub async fn send_email_verification(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
    ) -> Result<(), CredentialError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.sessions.activity(&**client, token).await?;
        if scope.csrf != csrf {
            return Err(Error::Forbidden.into());
        }
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("user.send_verification"),
            )
            .await?;
        let mail = self
            .reserve_verification(&mut tx, &scope)
            .await?
            .ok_or_else(|| {
                Error::Refused("Wait a minute before requesting another link.".into())
            })?;
        tx.commit().await?;
        db.release();
        let (tenant, user) = (scope.tenant(), scope.user());
        self.mailer
            .deliver_linked_for(db, tenant, &mail.message, Some(&mail.link))
            .await
            .map(|_| ())
            .map_err(|error| {
                bilibi_module_registry::server_log!(
                    Warning,
                    "mail: verification for user {user} was not delivered: {error}"
                );
                CredentialError::Delivery
            })
    }

    /// A quick correction still saves the address even during the cooldown.
    pub(crate) async fn queue_email_verification(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<bool, CredentialError> {
        let Some(mail) = self.reserve_verification(tx, scope).await? else {
            return Ok(false);
        };
        let (tenant, user) = (scope.tenant(), scope.user());
        let (mailer, background) = (self.mailer.clone(), self.background.clone());
        tx.after_commit(move || {
            background.spawn("an email verification", move |mut db| async move {
                if let Err(error) = mailer
                    .deliver_linked_for(&mut db, tenant, &mail.message, Some(&mail.link))
                    .await
                {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "mail: verification for user {user} was not delivered: {error}"
                    );
                }
            });
        });
        Ok(true)
    }

    /// Returns whether the address named by a valid link is already confirmed.
    pub async fn email_verification_status(
        &self,
        db: &Db,
        link: &str,
    ) -> Result<bool, CredentialError> {
        let link = Link::parse(link)?;
        let client = db.get().await.map_err(Error::from)?;
        Ok(link.check(&self.signer, &**client, false).await?.verified)
    }

    /// The link proves control of the mailbox, so no sign-in is required.
    pub async fn verify_email(
        &self,
        db: &mut Db,
        link: &str,
    ) -> Result<Verification, CredentialError> {
        let link = Link::parse(link)?;
        let client = db.get_mut().await.map_err(Error::from)?;
        // Only a valid link for an unconfirmed address opens a write.
        if link.check(&self.signer, &**client, false).await?.verified {
            return Ok(Verification::AlreadyVerified);
        }
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::user(link.tenant, link.user, "user.verify_email"),
            )
            .await?;
        // Hold the address, membership and tenant through both the check and the write.
        let to = link.check(&self.signer, tx.sql(), true).await?;
        if to.verified {
            tx.rollback().await?;
            return Ok(Verification::AlreadyVerified);
        }
        let marked = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let changed = sql
                        .execute(
                            "UPDATE user_identities SET email_verified_at=now(),updated_at=now()
                 WHERE id=$1 AND email=$2 AND email_verified_at IS NULL",
                            &[&to.identity, &to.email],
                        )
                        .await?;
                    if changed != 1 {
                        return Err(Error::NotFound);
                    }
                    Ok((
                        (),
                        vec![Change {
                            kind: "user_identity".into(),
                            id: to.identity,
                            old: json!({"email_verified":false}),
                            new: json!({"email_verified":true}),
                        }],
                    ))
                })
            })
            .await;
        match marked {
            Ok(()) => {
                tx.commit().await?;
                Ok(Verification::Verified)
            }
            Err(Error::NotFound) => Err(CredentialError::InvalidOrExpiredToken),
            Err(error) => Err(error.into()),
        }
    }
}

struct Link {
    tenant: i64,
    user: i64,
    issued: i64,
    tag: Vec<u8>,
}
impl Link {
    fn parse(link: &str) -> Result<Self, CredentialError> {
        let invalid = || CredentialError::InvalidOrExpiredToken;
        let mut parts = link.split('.');
        let [Some("v2"), Some(tenant), Some(user), Some(issued), Some(tag), None] =
            std::array::from_fn(|_| parts.next())
        else {
            return Err(invalid());
        };
        let tenant = tenant.parse().map_err(|_| invalid())?;
        let user = user.parse().map_err(|_| invalid())?;
        if tenant <= 0 || user <= 0 || tag.len() != 64 {
            return Err(invalid());
        }
        Ok(Self {
            tenant,
            user,
            issued: issued.parse().map_err(|_| invalid())?,
            tag: decode_hex(tag).ok_or_else(invalid)?,
        })
    }

    async fn check(
        &self,
        signer: &Signer,
        sql: &(impl GenericClient + Sync),
        lock: bool,
    ) -> Result<Recipient, CredentialError> {
        let invalid = || CredentialError::InvalidOrExpiredToken;
        if signer.key.is_none() {
            return Err(CredentialError::VerificationUnavailable);
        }
        let to = recipient(sql, self.tenant, self.user, lock)
            .await?
            .ok_or_else(invalid)?;
        signer
            .mac(self.tenant, self.user, &to, self.issued)?
            .verify_slice(&self.tag)
            .map_err(|_| invalid())?;
        if !(to.now - MAX_AGE_SECONDS..=to.now + 60).contains(&self.issued)
            || !matches!(
                crate::identity::standing(sql, self.tenant, self.user).await?,
                crate::identity::Standing::Live(_)
            )
        {
            return Err(invalid());
        }
        Ok(to)
    }
}
