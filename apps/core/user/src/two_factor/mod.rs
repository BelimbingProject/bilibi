//! Authenticator-app two-factor authentication (TOTP, RFC 6238), and the
//! second-factor provider behind Base Step-up (`provider.rs`).
//! The flow follows GitHub's: re-enter the password, scan
//! a QR code, confirm with a current code. There are no recovery codes. A
//! person who loses their phone asks the installation owner, who runs
//! `bilibi-web two-factor-reset`. This module knows nothing of what step-up
//! guards: it checks the account holder, opens the browser session's window
//! ([`CONFIRM_PATH`]) and spends a code an agent carries, for whatever
//! purpose the contract names.
//!
//! Every account-level write is one `MutationBoundary` transaction whose
//! action names what happened (`user.two_factor.enabled`, `.failed`,
//! `.locked`, ...); no code or secret is ever part of a `Change`, an action
//! payload or a log line. The secret is sealed with the installation key
//! (`Settings::seal_owned`) and never leaves the server except inside the
//! enrollment page, once, after the password was re-entered.
use bilibi_database::Db;
mod agent;
pub(crate) use agent::lock_reset_target;
mod provider;
mod qr;
pub(crate) mod recovery;
mod totp;

pub(crate) fn bind(users: std::sync::Arc<UserService>) -> bilibi_module_registry::Result<()> {
    agent::bind(users.clone())?;
    recovery::bind(users)
}
pub use agent::{TwoFactorEmailError, TwoFactorEmailReset};
pub use provider::{Authenticator, METHOD};
pub use recovery::{
    customer_reset_requests, recovery_customer_account, RequestOutcome, RESET as RESET_OPERATION,
};
pub(crate) use recovery::{register_emails, security_address, security_email};

use crate::{credential_attempts, password, UserService};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::{Change, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::Html;
use serde_json::json;
use tokio_postgres::GenericClient;

/// The account's two-factor settings page (enrollment and management).
pub const SETTINGS_PATH: &str = "/settings/two-factor";
/// The compact enrollment card floated inside `StepUpGate`.
pub const SETUP_PATH: &str = "/settings/two-factor/setup";
/// The step-up prompt a browser is sent to (Base Step-up's web proof).
pub const CONFIRM_PATH: &str = "/settings/two-factor/confirm";
/// A customer's authenticator page on the portal. Core Portal mounts it; the
/// path is named here because the provider sends a customer who owes a
/// step-up and has no authenticator to it.
pub const PORTAL_SETTINGS_PATH: &str = "/portal/account/two-factor";
/// A customer's compact enrollment card on the portal, mounted by Core Portal.
pub const PORTAL_SETUP_PATH: &str = "/portal/account/two-factor/setup";
/// A customer's step-up prompt on the portal, mounted by Core Portal.
pub const PORTAL_CONFIRM_PATH: &str = "/portal/account/two-factor/confirm";
/// Why checking a code takes its connection detached.
const STEP_UP_CONNECTION: &str =
    "step-up proof and failure evidence must survive the caller's rollback";
/// The owner the sealed secret is bound to (`Settings::seal_owned`), with
/// installation scope `0` and the identity id ([`SignIn`]).
const OWNER: &str = "core/user.two_factor";
const KIND: &str = "user_two_factor";
/// The two-factor counter: five failed checks within fifteen minutes lock
/// every check of the account for fifteen minutes.
const STEP_UP: credential_attempts::Kind = credential_attempts::Kind::StepUp;
const LIMITS: credential_attempts::Limits = credential_attempts::Limits {
    max_failures: 5,
    window_seconds: 900.0,
    lock_seconds: 900.0,
    growing: false,
};
const MAX_RETURN: usize = 2048;

/// Why a two-factor operation was refused; pages map each to a field error.
#[derive(Debug, thiserror::Error)]
pub enum TwoFactorError {
    #[error("is incorrect")]
    IncorrectPassword,
    /// Wrong, malformed, expired or already used: one answer for all.
    #[error("is not a valid authentication code")]
    InvalidCode,
    #[error("Too many failed attempts. Try again in {minutes} minute(s).")]
    Locked { minutes: i64 },
    #[error("2FA is not set up for this account.")]
    NotEnabled,
    #[error("2FA is already on for this account.")]
    AlreadyEnabled,
    #[error("This setup has expired. Start again.")]
    NoPendingEnrollment,
    #[error("Return to your own account to manage 2FA.")]
    Impersonating,
    #[error("2FA is unavailable. Contact your administrator.")]
    Unavailable,
    #[error(transparent)]
    Other(#[from] Error),
}
type Outcome<T> = std::result::Result<T, TwoFactorError>;

/// What the settings page shows about the account.
#[derive(Clone, Copy, Debug, Default)]
pub struct TwoFactorStatus {
    pub enabled: bool,
}

/// A pending enrollment's display: the QR code and the same key for typing.
/// Built only right after the password was re-entered, never stored, never
/// logged (no `Debug`).
pub struct Enrollment {
    pub qr: Html,
    pub key: String,
    pub issuer: String,
    pub account: String,
    /// The base32 secret, for [`UserService::confirm_move`] only.
    secret: String,
}
impl Enrollment {
    fn new(issuer: String, account: String, secret: String) -> Result<Self> {
        let uri = qr::key_uri(&issuer, &account, &secret);
        Ok(Self {
            qr: qr::svg(&uri, &format!("QR code for {issuer} ({account})"))?,
            key: qr::grouped(&secret),
            issuer,
            account,
            secret,
        })
    }

    /// The same key under the portal's entry name. Only the label changes;
    /// [`authenticator_issuer`] makes that name safe for the key URI.
    pub(crate) fn named(self, issuer: &str) -> Result<Self> {
        Self::new(authenticator_issuer(issuer), self.account, self.secret)
    }
}

/// A portal title safe for `otpauth://` (apps split on `:`, and a long title
/// written twice can overflow the QR code): drop `:` and control characters,
/// collapse whitespace, keep 64 bytes on a character boundary, else `Bilibi`.
fn authenticator_issuer(raw: &str) -> String {
    const MAX_BYTES: usize = 64;
    let mut name = String::new();
    let mut gap = false;
    for ch in raw.chars() {
        if ch == ':' || ch.is_control() {
            continue;
        }
        if ch.is_whitespace() {
            gap = !name.is_empty();
            continue;
        }
        if gap {
            name.push(' ');
            gap = false;
        }
        name.push(ch);
    }
    if name.len() > MAX_BYTES {
        let mut end = MAX_BYTES;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(name[..end].trim_end().len());
    }
    if name.is_empty() {
        "Bilibi".to_owned()
    } else {
        name
    }
}

/// What a proven code is spent on.
enum Spend {
    /// Opens the browser session's step-up window.
    StepUp,
    /// Covers one step-up action the contract names (an agent's code).
    /// `opens_window` is set for an inline browser form.
    Purpose {
        operation: String,
        channel: &'static str,
        opens_window: bool,
    },
}

async fn spent_for(
    sql: &impl GenericClient,
    sessions: &bilibi_security::Sessions,
    scope: &Scope,
    spend: Spend,
) -> Result<()> {
    match &spend {
        Spend::StepUp => sessions.step_up(sql, scope).await?,
        // The inline form's code opens the window the confirm page used to
        // open. Its action used the code, so the check is recorded as spent.
        // No matching session (a sign-in that has not landed) leaves the spend.
        Spend::Purpose {
            opens_window: true, ..
        } => match sessions.step_up_spent(sql, scope).await {
            Ok(()) | Err(Error::Unauthorized) => {}
            Err(error) => return Err(error),
        },
        Spend::Purpose { .. } => {}
    }
    Ok(())
}

/// A local path the browser may be sent back to after enrollment or step-up:
/// absolute, not protocol-relative, bounded, no backslash or control
/// character, and not a two-factor page itself (which would loop).
pub fn safe_return(path: &str) -> Option<String> {
    let path = path.trim();
    (local_return(path)
        && !path.starts_with(SETTINGS_PATH)
        && !path.starts_with(PORTAL_SETTINGS_PATH))
    .then(|| path.to_owned())
}

fn local_return(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && path.len() <= MAX_RETURN
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
}

pub fn portal_return_path(address: &str) -> Option<&str> {
    if !local_return(address) {
        return None;
    }
    let path = address.split(['?', '#']).next().unwrap_or_default();
    let lower = path.to_ascii_lowercase();
    (bilibi_module_registry::contributions::in_portal(&lower)
        && !lower.contains("%2f")
        && !lower.contains("%5c")
        && !lower.split('/').any(|segment| {
            let segment = segment.replace("%2e", ".");
            segment == "." || segment == ".."
        }))
    .then_some(path)
}

pub(crate) fn with_return(base: &str, return_to: Option<&str>) -> String {
    match return_to.and_then(safe_return) {
        Some(path) => format!(
            "{base}?return={}",
            percent_encoding::utf8_percent_encode(&path, percent_encoding::NON_ALPHANUMERIC)
        ),
        None => base.to_owned(),
    }
}

fn refuse_impersonation(scope: &Scope) -> Outcome<()> {
    if scope.impersonator().is_some() {
        return Err(TwoFactorError::Impersonating);
    }
    Ok(())
}

async fn now_unix(client: &impl GenericClient) -> Result<i64> {
    Ok(client
        .query_one("SELECT floor(extract(epoch FROM now()))::bigint", &[])
        .await?
        .get(0))
}

impl UserService {
    /// Whether the account has a confirmed authenticator.
    pub async fn two_factor_status(&self, db: &Db, scope: &Scope) -> Result<TwoFactorStatus> {
        Ok(TwoFactorStatus {
            enabled: {
                let client = db.get().await?;
                client.query_opt("SELECT 1 FROM user_two_factor WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2) AND confirmed_at IS NOT NULL", &[&scope.tenant(), &scope.user()]).await?.is_some()
            },
        })
    }

    /// Where a step-up guard sends a browser that has not confirmed access:
    /// the prompt, or enrollment for an account with no authenticator yet.
    /// Either brings it back to `return_to` afterwards.
    pub async fn step_up_destination(&self, scope: &Scope, return_to: &str) -> Result<String> {
        self.step_up.prompt(scope, return_to).await
    }

    /// Step one of enrollment: the password again, then a fresh secret,
    /// sealed and stored as pending (replacing an earlier unfinished one).
    /// Returns what the page shows the app; nothing about it is kept.
    pub async fn begin_two_factor(
        &self,
        db: &mut Db,
        scope: &Scope,
        current: &str,
    ) -> Outcome<Enrollment> {
        refuse_impersonation(scope)?;
        if !self.settings.encryption_available() {
            return Err(TwoFactorError::Unavailable);
        }
        let (tenant, user) = (scope.tenant(), scope.user());
        let client = db.get_mut().await.map_err(Error::from)?;
        self.sessions
            .require_portable_authority(&**client, scope)
            .await?;
        self.unlocked(&**client, scope).await?;
        let row = client
            .query_opt(
                "SELECT i.password_hash,COALESCE(u.work_email,i.email),i.id FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.status='active' AND i.deleted_at IS NULL WHERE u.tenant_id=$1 AND u.id=$2 AND u.status='active' AND u.deleted_at IS NULL",
                &[&tenant, &user],
            )
            .await
            .map_err(Error::from)?
            .ok_or(Error::Unauthorized)?;
        let (stored, email): (String, String) = (row.get(0), row.get(1));
        let sign_in = SignIn {
            identity: row.get(2),
        };
        let matched = current.len() <= password::MAX_LENGTH
            && password::verify(current, Some(&stored)).await?;
        if !matched {
            self.failed(&mut *client, scope, "password").await?;
            return Err(TwoFactorError::IncorrectPassword);
        }
        let issuer = self.issuer()?;
        let secret = totp::generate_secret()?;
        let encoded = totp::encode_secret(&secret);
        let sealed = self
            .settings
            .seal_owned(OWNER, 0, sign_in.identity, &json!(encoded))?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("user.two_factor.enrollment_started"),
            )
            .await?;
        self.sessions
            .require_portable_authority(tx.sql(), scope)
            .await?;
        let started = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    // A confirmed row is never replaced here: turning it off
                    // needs a code.
                    let written = sql
                        .execute(
                            "INSERT INTO user_two_factor(identity_id,secret) SELECT identity_id,$3 FROM users WHERE tenant_id=$1 AND id=$2 ON CONFLICT ON CONSTRAINT user_two_factor_pkey DO UPDATE SET secret=EXCLUDED.secret,last_step=NULL,created_at=now(),updated_at=now() WHERE user_two_factor.confirmed_at IS NULL",
                            &[&tenant, &user, &sealed],
                        )
                        .await?;
                    if written != 1 {
                        return Err(Error::Conflict);
                    }
                    clear_failures(sql, tenant, user).await?;
                    Ok(((), vec![change(user, json!({}), json!({"status": "pending"}))]))
                })
            })
            .await;
        match started {
            Ok(()) => tx.commit().await?,
            Err(Error::Conflict) => {
                tx.rollback().await?;
                return Err(TwoFactorError::AlreadyEnabled);
            }
            Err(error) => return Err(error.into()),
        }
        Ok(Enrollment::new(issuer, email, encoded)?)
    }

    /// Step two: a current code from the app turns the pending secret on
    /// and counts as this session's step-up.
    pub async fn confirm_two_factor(&self, db: &mut Db, scope: &Scope, code: &str) -> Outcome<()> {
        refuse_impersonation(scope)?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let client = db.get_mut().await.map_err(Error::from)?;
        self.sessions
            .require_portable_authority(&**client, scope)
            .await?;
        self.unlocked(&**client, scope).await?;
        let row = client
            .query_opt(
                "SELECT f.secret,f.confirmed_at IS NOT NULL,f.last_step,i.id FROM user_two_factor f JOIN user_identities i ON i.id=f.identity_id WHERE f.identity_id=(SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2)",
                &[&tenant, &user],
            )
            .await
            .map_err(Error::from)?
            .ok_or(TwoFactorError::NoPendingEnrollment)?;
        if row.get::<_, bool>(1) {
            return Err(TwoFactorError::AlreadyEnabled);
        }
        let secret = self.open_secret(SignIn::of(&row, 3), &row.get(0))?;
        let step = totp::verify(&secret, code, now_unix(&**client).await?, row.get(2))?;
        let Some(step) = step else {
            self.failed(&mut *client, scope, "authenticator").await?;
            return Err(TwoFactorError::InvalidCode);
        };
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("user.two_factor.enabled"),
            )
            .await?;
        let sessions = self.sessions.clone();
        let scope_for_tx = scope.clone();
        self.sessions
            .require_portable_authority(tx.sql(), scope)
            .await?;
        let enabled = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let confirmed = sql
                        .execute(
                            "UPDATE user_two_factor SET confirmed_at=now(),last_step=$3,updated_at=now() WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2) AND confirmed_at IS NULL AND (last_step IS NULL OR last_step<$3)",
                            &[&tenant, &user, &step],
                        )
                        .await?;
                    if confirmed != 1 {
                        return Err(Error::Conflict);
                    }
                    clear_failures(sql, tenant, user).await?;
                    sessions.step_up(sql, &scope_for_tx).await?;
                    Ok((
                        (),
                        vec![change(
                            user,
                            json!({"status": "pending"}),
                            json!({"status": "enabled"}),
                        )],
                    ))
                })
            })
            .await;
        match enabled {
            Ok(()) => tx.commit().await?,
            // Confirmed or reused concurrently: this request proved nothing new.
            Err(Error::Conflict) => {
                tx.rollback().await?;
                return Err(TwoFactorError::InvalidCode);
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// Step-up: a current authenticator code marks this session as having
    /// confirmed access just now.
    pub async fn step_up(&self, db: &mut Db, scope: &Scope, code: &str) -> Outcome<()> {
        refuse_impersonation(scope)?;
        let client = db.get_mut().await.map_err(Error::from)?;
        let step = self.prove(&mut *client, scope, code).await?;
        self.consume(client, scope, step, Spend::StepUp).await
    }

    /// Step one of moving to a new phone: a current code from the old
    /// phone (spent here), then a fresh secret for the new one. Nothing is
    /// stored: the old secret keeps working until [`Self::confirm_move`]
    /// proves the new phone's first code.
    pub async fn begin_move(&self, db: &mut Db, scope: &Scope, code: &str) -> Outcome<Enrollment> {
        if !self.settings.encryption_available() {
            return Err(TwoFactorError::Unavailable);
        }
        let client = db.get_mut().await.map_err(Error::from)?;
        self.sessions
            .require_portable_authority(&**client, scope)
            .await?;
        let email: String = client
            .query_opt(
                "SELECT COALESCE(u.work_email,i.email) FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.status='active' AND i.deleted_at IS NULL WHERE u.tenant_id=$1 AND u.id=$2 AND u.status='active' AND u.deleted_at IS NULL",
                &[&scope.tenant(), &scope.user()],
            )
            .await
            .map_err(Error::from)?
            .ok_or(Error::Unauthorized)?
            .get(0);
        let issuer = self.issuer()?;
        let step = self.prove(&mut *client, scope, code).await?;
        self.consume(
            &mut *client,
            scope,
            step,
            Spend::Purpose {
                operation: "core.user.two_factor.move".into(),
                channel: "web",
                opens_window: false,
            },
        )
        .await?;
        let encoded = totp::encode_secret(&totp::generate_secret()?);
        Ok(Enrollment::new(issuer, email, encoded)?)
    }

    /// Step two of moving: the new phone's first code replaces the secret.
    /// The old phone stops working. Audited as `user.two_factor.moved`.
    pub async fn confirm_move(
        &self,
        db: &mut Db,
        scope: &Scope,
        to: &Enrollment,
        code: &str,
    ) -> Outcome<()> {
        refuse_impersonation(scope)?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let secret = data_encoding::BASE32_NOPAD
            .decode(to.secret.as_bytes())
            .map_err(|_| Error::Internal)?;
        let client = db.get_mut().await.map_err(Error::from)?;
        self.sessions
            .require_portable_authority(&**client, scope)
            .await?;
        self.unlocked(&**client, scope).await?;
        let step = totp::verify(&secret, code, now_unix(&**client).await?, None)?;
        let sign_in = client
            .query_opt(
                "SELECT i.id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2",
                &[&tenant, &user],
            )
            .await
            .map_err(Error::from)?
            .map(|row| SignIn::of(&row, 0))
            .ok_or(Error::Unauthorized)?;
        let Some(step) = step else {
            self.failed(&mut *client, scope, "authenticator").await?;
            return Err(TwoFactorError::InvalidCode);
        };
        let sealed = self
            .settings
            .seal_owned(OWNER, 0, sign_in.identity, &json!(to.secret))?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("user.two_factor.moved"),
            )
            .await?;
        self.sessions
            .require_portable_authority(tx.sql(), scope)
            .await?;
        let moved = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let replaced = sql
                        .execute(
                            "UPDATE user_two_factor SET secret=$3,last_step=$4,updated_at=now() WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2) AND confirmed_at IS NOT NULL",
                            &[&tenant, &user, &sealed, &step],
                        )
                        .await?;
                    if replaced != 1 {
                        return Err(Error::Conflict);
                    }
                    clear_failures(sql, tenant, user).await?;
                    Ok((
                        (),
                        vec![change(
                            user,
                            json!({"status": "enabled"}),
                            json!({"status": "enabled", "moved_to_new_phone": true}),
                        )],
                    ))
                })
            })
            .await;
        match moved {
            Ok(()) => Ok(tx.commit().await?),
            Err(Error::Conflict) => {
                tx.rollback().await?;
                Err(TwoFactorError::NotEnabled)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The public installation host distinguishes entries in authenticator
    /// apps. A customer's portal pages rename it ([`Enrollment::named`]).
    fn issuer(&self) -> Result<String> {
        let origin = url::Url::parse(&self.origin).map_err(|_| Error::Invalid)?;
        let issuer = match origin.host().ok_or(Error::Invalid)? {
            url::Host::Domain(host) if !host.contains(':') => host,
            _ => "Bilibi",
        };
        Ok(issuer.to_owned())
    }

    /// Checks a code against the confirmed authenticator without consuming
    /// it. A miss counts as a failure.
    async fn prove(
        &self,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        code: &str,
    ) -> Outcome<i64> {
        refuse_impersonation(scope)?;
        self.unlocked(&*client, scope).await?;
        let (tenant, user) = (scope.tenant(), scope.user());
        let row = client
            .query_opt(
                "SELECT f.secret,f.last_step,i.id FROM user_two_factor f JOIN user_identities i ON i.id=f.identity_id WHERE f.identity_id=(SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2) AND f.confirmed_at IS NOT NULL",
                &[&tenant, &user],
            )
            .await
            .map_err(Error::from)?
            .ok_or(TwoFactorError::NotEnabled)?;
        let secret = self.open_secret(SignIn::of(&row, 2), &row.get(0))?;
        let step = totp::verify(&secret, code, now_unix(&*client).await?, row.get(1))?;
        match step {
            Some(step) => Ok(step),
            None => {
                self.failed(client, scope, "code").await?;
                Err(TwoFactorError::InvalidCode)
            }
        }
    }

    /// Spends a proved step inside one audited transaction with what it was
    /// for. The step moves forward by compare-and-set, so a racing reuse of
    /// the same code loses, and failures reset.
    async fn consume(
        &self,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        step: i64,
        spend: Spend,
    ) -> Outcome<()> {
        let (tenant, user) = (scope.tenant(), scope.user());
        let event = "user.two_factor.verified";
        let purpose = match &spend {
            Spend::Purpose {
                operation, channel, ..
            } => {
                json!({"for": operation, "channel": channel})
            }
            _ => json!({}),
        };
        let sessions = self.sessions.clone();
        let session = scope.clone();
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context(event))
            .await?;
        let spent = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let spent = sql
                        .execute(
                            "UPDATE user_two_factor SET last_step=$3,updated_at=now() WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2) AND confirmed_at IS NOT NULL AND (last_step IS NULL OR last_step<$3)",
                            &[&tenant, &user, &step],
                        )
                        .await?;
                    if spent != 1 {
                        return Err(Error::Conflict);
                    }
                    clear_failures(sql, tenant, user).await?;
                    spent_for(sql, &sessions, &session, spend).await?;
                    let mut new = json!({"status": "enabled", "checked_with": "authenticator"});
                    if let (Some(new), Some(purpose)) = (new.as_object_mut(), purpose.as_object()) {
                        new.extend(purpose.clone());
                    }
                    Ok(((), vec![change(user, json!({"status": "enabled"}), new)]))
                })
            })
            .await;
        match spent {
            Ok(()) => Ok(tx.commit().await?),
            Err(Error::Conflict) => {
                tx.rollback().await?;
                self.failed(client, scope, "code").await?;
                Err(TwoFactorError::InvalidCode)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Refuses while the account's checks are locked, recording the refusal.
    async fn unlocked(&self, client: &impl GenericClient, scope: &Scope) -> Outcome<()> {
        let remaining = credential_attempts::locked(
            client,
            scope.tenant(),
            scope.user(),
            credential_attempts::Kind::StepUp,
        )
        .await?;
        let Some(seconds) = remaining else {
            return Ok(());
        };
        record_action(
            client,
            &Attribution::from_scope(scope),
            None,
            "user.two_factor.refused",
            json!({"semantic": true, "source": "TwoFactor", "summary": "Two-factor check refused while locked", "result": "refused", "reason": "locked"}),
            false,
        )
        .await?;
        Err(TwoFactorError::Locked {
            minutes: (seconds + 59) / 60,
        })
    }

    /// Counts one failed check (`check` names which: password or authenticator
    /// code), audited as `user.two_factor.failed`; the failure that
    /// reaches the limit then locks the account's checks, audited as
    /// `user.two_factor.locked`. The shared rule is `credential_attempts`.
    async fn failed(
        &self,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        check: &'static str,
    ) -> Result<()> {
        let (tenant, user) = (scope.tenant(), scope.user());
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context("user.two_factor.failed"))
            .await?;
        let counted = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    // Already locked: nothing is counted.
                    let failures = credential_attempts::count(sql, tenant, user, STEP_UP, LIMITS)
                        .await?
                        .ok_or(Error::Conflict)?;
                    Ok((
                        failures,
                        vec![credential_attempts::change(
                            user,
                            STEP_UP,
                            json!({}),
                            json!({"failures": failures, "check": check}),
                        )],
                    ))
                })
            })
            .await;
        let failures = match counted {
            Ok(failures) => failures,
            Err(Error::Conflict) => return tx.rollback().await,
            Err(error) => return Err(error),
        };
        tx.commit().await?;
        if failures < LIMITS.max_failures {
            return Ok(());
        }
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context("user.two_factor.locked"))
            .await?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                let until = credential_attempts::lock(sql, tenant, user, STEP_UP, LIMITS)
                    .await?
                    .until;
                Ok((
                    (),
                    vec![credential_attempts::change(
                        user,
                        STEP_UP,
                        json!({}),
                        json!({"locked_until": until}),
                    )],
                ))
            })
        })
        .await?;
        tx.commit().await
    }

    fn open_secret(&self, sign_in: SignIn, sealed: &serde_json::Value) -> Outcome<Vec<u8>> {
        if !self.settings.encryption_available() {
            return Err(TwoFactorError::Unavailable);
        }
        let opened = self
            .settings
            .open_owned(OWNER, 0, sign_in.identity, sealed)?;
        let encoded = opened.as_str().ok_or(Error::Internal)?;
        Ok(data_encoding::BASE32_NOPAD
            .decode(encoded.as_bytes())
            .map_err(|_| Error::Internal)?)
    }
}

/// What the sealed secret is bound to: the installation-owned sign-in, not a
/// customer tenant account, so one authenticator opens in each membership.
#[derive(Clone, Copy)]
struct SignIn {
    identity: i64,
}
impl SignIn {
    /// Reads the identity id from `row` at `at`.
    fn of(row: &tokio_postgres::Row, at: usize) -> Self {
        Self {
            identity: row.get(at),
        }
    }
}

fn change(user: i64, old: serde_json::Value, new: serde_json::Value) -> Change {
    Change {
        kind: KIND.into(),
        id: user,
        old,
        new,
    }
}
async fn clear_failures(sql: &impl GenericClient, tenant: i64, user: i64) -> Result<()> {
    credential_attempts::reset_count(sql, tenant, user, STEP_UP).await
}
