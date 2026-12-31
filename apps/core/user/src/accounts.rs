//! Account administration: the tenant-owned writes behind `/users/{id}` and
//! the signed-in person's own profile. Every command takes
//! the sealed scope, re-proves the actor, authorizes its capability inside one
//! `MutationTransaction`, and honours the Credentials → Sessions → Company → Person → User
//! lock order for tenant membership changes. Shared identity credentials are never an
//! administrator input.
use crate::{
    contributions::{DELETE, UPDATE},
    identity::{read_account, Account, LinkError},
    password::check_policy,
    reset::normalize_email,
    UserService,
};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_security::Scope;
use bilibi_settings::Target;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use tokio_postgres::GenericClient;

/// The user-scope setting the profile page edits: `ui.landing_menu_id`, the menu page opened after sign-in.
pub const LANDING_KEY: &str = "ui.landing_menu_id";
pub const NAME_MAX: usize = 255;
const BLANK: &str = "can't be blank";
const EMAIL_FORMAT: &str = "must be an email address";
pub(crate) const EMAIL_TAKEN: &str = "has already been taken";
pub(crate) type FieldError = bilibi_agent_api::FieldError;
pub(crate) fn field_error(field: &'static str, message: impl Into<String>) -> FieldError {
    FieldError {
        field,
        message: message.into(),
    }
}

/// Why an account command did not happen. `Validation` is worded for the
/// field that refused; `Access` is a denial, a missing target or a fault.
#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error("Invalid account fields")]
    Validation(Vec<FieldError>),
    #[error("Not found")]
    NotFound,
    #[error("The selected company is archived")]
    Archived,
    #[error("This affiliation belongs to another person")]
    PersonMismatch,
    #[error("has changed since this edit began")]
    Conflict,
    #[error("You cannot remove your own membership")]
    OwnAccount,
    /// The account holds a permission the actor does not
    /// (`bilibi_authz::holds_everything_of`).
    #[error("This account has permissions you do not have")]
    Outranked,
    /// The request comes from an impersonated session: creating, changing
    /// and removing memberships is never done while viewing as someone else.
    #[error("Accounts cannot be changed while viewing as someone else")]
    Impersonating,
    #[error(transparent)]
    Access(#[from] Error),
}
impl From<LinkError> for AccountError {
    fn from(error: LinkError) -> Self {
        match error {
            LinkError::NotFound => Self::NotFound,
            LinkError::Access(error) => Self::Access(error),
        }
    }
}
impl From<bilibi_company::WriteError> for AccountError {
    fn from(error: bilibi_company::WriteError) -> Self {
        match error {
            bilibi_company::WriteError::NotFound => Self::NotFound,
            bilibi_company::WriteError::Archived => Self::Archived,
            bilibi_company::WriteError::Access(error) => Self::Access(error),
            _ => Self::Access(Error::Forbidden),
        }
    }
}
impl From<tokio_postgres::Error> for AccountError {
    fn from(error: tokio_postgres::Error) -> Self {
        Error::from(error).into()
    }
}

/// The tenant-owned fact an administrator edits in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountField {
    Name,
}
impl AccountField {
    pub fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
        }
    }
}

/// A bounded name and a shaped, normalized email.
pub(crate) fn validate_name(name: &str) -> Option<FieldError> {
    let name = name.trim();
    if name.is_empty() {
        Some(field_error("name", BLANK))
    } else if name.chars().count() > NAME_MAX || name.contains('\0') {
        Some(field_error(
            "name",
            format!("should be at most {NAME_MAX} character(s)"),
        ))
    } else {
        None
    }
}
pub(crate) fn validate_email(email: &str) -> std::result::Result<String, FieldError> {
    if email.trim().is_empty() {
        return Err(field_error("email", BLANK));
    }
    let email = normalize_email(email).map_err(|_| field_error("email", EMAIL_FORMAT))?;
    let shaped = email
        .split_once('@')
        .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty());
    if shaped {
        Ok(email)
    } else {
        Err(field_error("email", EMAIL_FORMAT))
    }
}
pub(crate) fn profile_fields(
    name: &str,
    email: &str,
) -> std::result::Result<(String, String), Vec<FieldError>> {
    let name_error = validate_name(name);
    match (name_error, validate_email(email)) {
        (None, Ok(email)) => Ok((name.trim().to_owned(), email)),
        (name_error, email) => Err(name_error.into_iter().chain(email.err()).collect()),
    }
}

pub(crate) fn validate_new_address(email: &str) -> std::result::Result<(), AccountError> {
    if email.ends_with(".invalid") || bilibi_mail::Address::new(None, email).is_err() {
        return Err(AccountError::Validation(vec![field_error(
            "email",
            EMAIL_FORMAT,
        )]));
    }
    Ok(())
}

pub(crate) fn profile_version(scope: &Scope, account: &Account) -> String {
    Sha256::digest(
        json!([scope.tenant(), account.id, account.version, account.email])
            .to_string()
            .as_bytes(),
    )
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect()
}

pub(crate) fn validate_password(password: &str) -> Option<FieldError> {
    if password.is_empty() {
        Some(field_error("password", BLANK))
    } else {
        check_policy(password)
            .err()
            .map(|violation| field_error("password", violation.to_string()))
    }
}

/// A staff login email is unique platform-wide (`user_identities_staff_email_idx`);
/// the check runs inside the transaction so the index refusal is the backstop.
pub(crate) async fn email_taken(
    client: &(impl GenericClient + Sync),
    email: &str,
    except: Option<i64>,
) -> Result<bool> {
    Ok(client
        .query_opt(
            "SELECT 1 FROM user_identities i WHERE lower(i.email)=$1 AND i.kind='staff' AND i.deleted_at IS NULL AND ($2::bigint IS NULL OR i.id<>(SELECT identity_id FROM users WHERE id=$2))",
            &[&email, &except],
        )
        .await?
        .is_some())
}

/// What an emailed page needs after a profile save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileOutcome {
    pub email_changed: bool,
    pub confirmation_queued: bool,
}

/// One menu page the signed-in account may open: a landing-page choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandingPage {
    pub id: &'static str,
    pub label: &'static str,
    pub route: &'static str,
}

pub(crate) fn reject_impersonation(scope: &Scope) -> std::result::Result<(), AccountError> {
    if scope.impersonator().is_some() {
        return Err(AccountError::Impersonating);
    }
    Ok(())
}

impl UserService {
    /// Opens the administrative write on one tenant-owned account: checks the
    /// capability, locks the row and verifies its optional version.
    pub(crate) async fn open_account_write(
        &self,
        tx: &MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
        version: Option<i64>,
        capability: &str,
    ) -> std::result::Result<Account, AccountError> {
        bilibi_authz::authorize_key(tx.sql(), scope, capability).await?;
        let account = read_account(tx.sql(), scope, user, true)
            .await?
            .ok_or(AccountError::NotFound)?;
        if version.is_some_and(|version| version != account.version) {
            return Err(AccountError::Conflict);
        }
        Self::require_covered(tx, scope, user, capability == DELETE).await?;
        Ok(account)
    }

    /// Refuses a write that would hand the actor more than they hold: the
    /// account's credentials, or its removal, stay with someone who holds
    /// everything it holds.
    async fn require_covered(
        tx: &MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
        removal: bool,
    ) -> std::result::Result<(), AccountError> {
        let covered = if removal {
            bilibi_authz::holds_everything_of(tx.sql(), scope, user).await?
        } else {
            !bilibi_authz::holds_owner_authority(tx.sql(), scope, user).await?
        };
        if covered {
            Ok(())
        } else {
            Err(AccountError::Outranked)
        }
    }

    /// Replaces a tenant-owned account name. The installation-owned sign-in
    /// address is never an account-administration field.
    pub async fn update_account(
        &self,
        db: &mut Db,
        scope: &Scope,
        user: i64,
        version: i64,
        field: AccountField,
        value: &str,
    ) -> std::result::Result<Account, AccountError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("user.update"))
            .await?;
        let account = self
            .update_account_in(&mut tx, scope, user, version, field, value)
            .await?;
        tx.commit().await?;
        Ok(account)
    }

    /// Replaces an account fact in a caller-owned reviewed transaction.
    pub(crate) async fn update_account_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
        version: i64,
        field: AccountField,
        value: &str,
    ) -> std::result::Result<Account, AccountError> {
        reject_impersonation(scope)?;
        let value = match field {
            AccountField::Name => {
                if let Some(error) = validate_name(value) {
                    return Err(AccountError::Validation(vec![error]));
                }
                value.trim().to_owned()
            }
        };
        let scope = self.fresh(tx.sql(), scope).await?;
        let account = self
            .open_account_write(tx, &scope, user, Some(version), UPDATE)
            .await?;
        let current = account.name.clone();
        if current == value {
            return Ok(account);
        }
        let tenant = scope.tenant();
        let (new_value, old_value) = (value.clone(), current);
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE users SET name=$3,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &user, &new_value],
                )
                .await?;
                let changes = vec![Change {
                        kind: "user".into(),
                        id: user,
                        old: json!({"name": old_value}),
                        new: json!({"name": new_value}),
                    }];
                Ok(((), changes))
            })
        })
        .await?;
        let account = read_account(tx.sql(), &scope, user, false)
            .await?
            .ok_or(AccountError::NotFound)?;
        Ok(account)
    }

    pub(crate) async fn send_password_recovery_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
    ) -> std::result::Result<(), AccountError> {
        reject_impersonation(scope)?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let account = self
            .open_account_write(tx, &scope, user, None, UPDATE)
            .await?;
        bilibi_authz::authorize_key(tx.sql(), &scope, UPDATE).await?;
        if !account.recoverable() {
            return Err(AccountError::Access(Error::Invalid));
        }
        self.reset_mail()
            .prepare_admin_recovery_in(tx, &scope, account)
            .await?;
        Ok(())
    }

    /// Removes a membership: `admin.user.delete`, never the actor's own nor one
    /// holding a permission the actor lacks. It always retires only this
    /// tenant membership; customer administrators never delete a shared identity.
    pub async fn remove_membership(
        &self,
        db: &mut Db,
        scope: &Scope,
        user: i64,
    ) -> std::result::Result<(), AccountError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("user.delete"))
            .await?;
        self.remove_membership_in(&mut tx, scope, user).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Removes a tenant membership in a caller-owned reviewed transaction.
    pub(crate) async fn remove_membership_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
    ) -> std::result::Result<(), AccountError> {
        reject_impersonation(scope)?;
        if scope.user() == user {
            return Err(AccountError::OwnAccount);
        }
        let scope = self.fresh(tx.sql(), scope).await?;
        bilibi_authz::authorize_key(tx.sql(), &scope, DELETE).await?;
        let workplaces =
            crate::desks::lock_staffing_transition(tx, &scope, &self.sessions, &[user], None)
                .await?;
        let account = self
            .open_account_write(tx, &scope, user, None, DELETE)
            .await?;
        let tenant = scope.tenant();
        let actor = scope.user();
        tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let identity: i64 = sql
                        .query_one(
                            "SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                            &[&tenant, &user],
                        )
                        .await?
                        .get(0);
                    sql.execute(
                        "UPDATE users SET deleted_at=now(),status='deleted',version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &user],
                    )
                    .await?;
                    let mut changes = vec![Change {
                        kind: "user".into(),
                        id: user,
                        old: json!({"email": account.email, "deleted_at": null}),
                        new: json!({"email": account.email, "deleted_at": "now"}),
                    }];
                    changes.extend(
                        crate::two_factor::recovery::close_membership_requests(
                            sql,
                            tenant,
                            user,
                            Some(actor),
                        )
                        .await?,
                    );
                    if let Some(change) =
                        crate::identity_lifecycle::mark_orphaned(sql, identity).await?
                    {
                        changes.push(change);
                    }
                    Ok(((), changes))
                })
            })
            .await?;
        crate::desks::end_unstaffed_workplaces(
            tx,
            &scope,
            &self.sso_grants,
            &self.sessions,
            workplaces,
        )
        .await?;
        let ended = self.sessions.revoke(tx, user, None).await?;
        let sessions = self.sessions.clone();
        tx.after_commit(move || sessions.announce(ended));
        Ok(())
    }

    /// Updates the account identified by the session token. Pass an empty
    /// `current_password` when keeping the current email address.
    pub async fn update_profile(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        name: &str,
        email: &str,
        current_password: &str,
    ) -> std::result::Result<ProfileOutcome, AccountError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.sessions.activity(&**client, token).await?;
        if scope.csrf != csrf {
            return Err(Error::Forbidden.into());
        }
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("user.profile"))
            .await?;
        let outcome = self
            .update_profile_in(&mut tx, &scope, None, name, email, current_password)
            .await?;
        tx.commit().await?;
        Ok(outcome)
    }

    pub(crate) async fn update_profile_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        version: Option<&str>,
        name: &str,
        email: &str,
        current_password: &str,
    ) -> std::result::Result<ProfileOutcome, AccountError> {
        let (name, email) = profile_fields(name, email).map_err(AccountError::Validation)?;
        let scope = self.fresh(tx.sql(), scope).await?;
        let tenant = scope.tenant();
        let user = scope.user();
        let account = read_account(tx.sql(), &scope, user, true)
            .await?
            .ok_or(Error::Unauthorized)?;
        if version.is_some_and(|wanted| wanted != profile_version(&scope, &account)) {
            return Err(AccountError::Conflict);
        }
        let email_changed = account.email != email;
        if account.name == name && !email_changed {
            return Ok(ProfileOutcome {
                email_changed,
                confirmation_queued: false,
            });
        }
        let old_email = if email_changed {
            validate_new_address(&email)?;
            self.sessions
                .require_portable_authority(tx.sql(), &scope)
                .await?;
            if account.company_sign_in.is_some() {
                return Err(Error::Forbidden.into());
            }
            // read_account holds the identity lock through commit. The sign-in
            // address can differ from the work email shown on a membership.
            let row = tx.sql().query_one(
                "SELECT i.email,i.password_hash FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2",
                &[&scope.tenant(), &user],
            ).await.map_err(Error::from)?;
            if current_password.is_empty() {
                return Err(AccountError::Validation(vec![field_error(
                    "current_password",
                    BLANK,
                )]));
            }
            if let Some(seconds) = crate::credential_attempts::locked(
                tx.sql(),
                tenant,
                user,
                crate::credential_attempts::Kind::SignIn,
            )
            .await?
            {
                let minutes = (seconds + 59) / 60;
                let duration = if minutes == 1 {
                    "1 minute".to_owned()
                } else {
                    format!("{minutes} minutes")
                };
                return Err(AccountError::Validation(vec![field_error(
                    "current_password",
                    format!("Sign-in is locked. Try again in {duration}."),
                )]));
            }
            if current_password.len() > crate::password::MAX_LENGTH
                || !crate::password::verify(current_password, Some(row.get(1))).await?
            {
                let limits = self.sign_in_limits(tx.sql()).await?;
                let mut attempts = self
                    .independent
                    .open("count a wrong password even when the profile save is refused");
                self.reset_mail()
                    .sign_in_failed(&mut attempts, tenant, user, limits, true)
                    .await?;
                return Err(AccountError::Validation(vec![field_error(
                    "current_password",
                    "is incorrect",
                )]));
            }
            row.get::<_, String>(0)
        } else {
            account.email
        };
        if email_changed && email_taken(tx.sql(), &email, Some(user)).await? {
            return Err(AccountError::Validation(vec![field_error(
                "email",
                EMAIL_TAKEN,
            )]));
        }
        let identity = crate::sign_in_identity::id(tx.sql(), tenant, user).await?;
        let old_name = account.name;
        let previous = email_changed.then(|| bilibi_mail::Address::new(None, &old_email));
        let (new_name, new_email) = (name, email);
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE users SET name=$3,work_email=CASE WHEN NOT $4 THEN work_email END,recovery_email=CASE WHEN NOT $4 THEN recovery_email END,recovery_verified_at=CASE WHEN NOT $4 THEN recovery_verified_at END,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &user, &new_name, &email_changed],
                )
                .await?;
                if email_changed {
                    sql.execute(
                        "DELETE FROM password_reset_tokens WHERE identity_id=$1",
                        &[&identity],
                    ).await?;
                    sql.execute(
                        "UPDATE user_identities SET email=$3,email_verified_at=NULL,updated_at=now() WHERE id=(SELECT identity_id FROM users WHERE tenant_id=$1 AND id=$2)",
                        &[&tenant, &user, &new_email],
                    )
                    .await?;
                }
                let mut changes = vec![Change {
                        kind: "user".into(),
                        id: user,
                        old: json!({"name": old_name.clone()}),
                        new: json!({"name": new_name.clone()}),
                    }];
                if email_changed {
                    changes.push(Change {
                        kind: "user_identity".into(),
                        id: identity,
                        old: json!({"email": old_email}),
                        new: json!({"email": new_email}),
                    });
                }
                Ok(((), changes))
            })
        })
        .await?;
        let mut confirmation_queued = false;
        if let Some(previous) = previous {
            let mailer = self.mailer.clone();
            let background = self.background.clone();
            tx.after_commit(move || {
                background.spawn("the sign-in email change notice", move |mut db| async move {
                    let Ok(to) = previous else {
                        bilibi_module_registry::server_log!(Warning, "mail: invalid previous sign-in address for user {user}");
                        return;
                    };
                    let message = bilibi_mail::Message::text(
                        to,
                        "Your Bilibi sign-in email was changed",
                        "If you didn’t change your sign-in email, contact your administrator immediately.",
                    );
                    if let Err(error) = mailer.deliver_unbranded(&mut db, &message).await {
                        bilibi_module_registry::server_log!(Warning, "mail: sign-in email change notice for user {user} was not delivered: {error}");
                    }
                });
            });
            match self.queue_email_verification(tx, &scope).await {
                Ok(queued) => confirmation_queued = queued,
                Err(crate::CredentialError::VerificationUnavailable) => {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "mail: confirmation for user {user} was not queued: verification is not configured"
                    );
                }
                Err(crate::CredentialError::Other(error)) => return Err(error.into()),
                Err(_) => return Err(Error::Internal.into()),
            }
        }
        Ok(ProfileOutcome {
            email_changed,
            confirmation_queued,
        })
    }

    /// The menu pages the actor can open right now, in menu order: the only
    /// values the landing-page choice accepts, so a sign-in never lands on a
    /// page that would turn the person straight back out.
    pub async fn landing_pages(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<LandingPage>> {
        let capabilities = bilibi_authz::effective_capabilities(client, scope).await?;
        Ok(reachable_pages(&|key| capabilities.contains(key)))
    }

    /// The stored landing choice of the signed-in account (`""` = default).
    pub async fn landing_choice(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<String> {
        let resolved = self
            .settings
            .get(client, scope, Target::User { company: None }, LANDING_KEY)
            .await?;
        Ok(resolved.value.as_str().unwrap_or("").to_owned())
    }

    /// Prepare the account's landing choice using its reachable menu.
    pub(crate) async fn check_landing(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        value: &str,
    ) -> Result<()> {
        if scope.impersonator().is_some() {
            return Err(Error::Forbidden);
        }
        if !value.is_empty()
            && !self
                .landing_pages(client, scope)
                .await?
                .iter()
                .any(|page| page.id == value)
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    pub(crate) async fn lock_landing(
        tx: &bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<()> {
        let lock = format!("core/user:landing:{}:{}", scope.tenant(), scope.user());
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&lock],
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn apply_landing(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        value: &str,
    ) -> Result<()> {
        self.check_landing(tx.sql(), scope, value).await?;
        let own = Target::User { company: None };
        if value.is_empty() {
            self.settings.delete(tx, scope, own, LANDING_KEY).await?;
        } else if self.landing_choice(tx.sql(), scope).await? != value {
            self.settings
                .put(tx, scope, own, LANDING_KEY, json!(value))
                .await?;
        }
        Ok(())
    }

    /// The signed-in account's picture as a short-lived signed Media link.
    /// A missing or unreadable asset quietly uses the initials fallback.
    pub async fn profile_image_url(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Option<String> {
        let asset = self
            .settings
            .get(
                client,
                scope,
                Target::User { company: None },
                crate::PROFILE_IMAGE_KEY,
            )
            .await
            .ok()?
            .value
            .as_i64()?;
        self.media.stream_url(client, scope, asset).await.ok()
    }

    /// Stores a replacement for the signed-in account's own picture. Media
    /// inspects the bytes; the browser's filename and content type are hints.
    pub async fn save_profile_image(
        &self,
        db: &mut Db,
        scope: &Scope,
        upload: bilibi_media::Upload,
    ) -> std::result::Result<(), bilibi_media::Error> {
        let scope = {
            let client = db.get().await.map_err(Error::from)?;
            self.fresh(&**client, scope).await?
        };
        let asset = self
            .media
            .put_public_raster_image(
                db,
                &scope,
                crate::PROFILE_IMAGE_DIRECTORY,
                upload,
                crate::PROFILE_IMAGE_MAX_BYTES,
            )
            .await?;
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("user.profile-image.save"),
            )
            .await?;
        let previous = self.current_profile_image_id(tx.sql(), &scope).await?;
        self.settings
            .put(
                &mut tx,
                &scope,
                Target::User { company: None },
                crate::PROFILE_IMAGE_KEY,
                json!(asset.id),
            )
            .await?;
        let target_key = Self::profile_image_target_key(&scope);
        self.media
            .claim_image(
                &mut tx,
                &scope,
                asset.id,
                Self::profile_image_claim(&target_key),
                previous,
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn current_profile_image_id(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Option<i64>> {
        Ok(self
            .settings
            .get(
                client,
                scope,
                Target::User { company: None },
                crate::PROFILE_IMAGE_KEY,
            )
            .await?
            .value
            .as_i64()
            .filter(|id| *id > 0))
    }

    fn profile_image_target_key(scope: &Scope) -> String {
        format!("user:{}", scope.user())
    }

    fn profile_image_claim(target_key: &str) -> bilibi_media::ImageClaim<'_> {
        bilibi_media::ImageClaim {
            kind: "profile_image",
            target_key,
            rules: bilibi_media::ImageRules {
                directory: crate::PROFILE_IMAGE_DIRECTORY,
                max_bytes: crate::PROFILE_IMAGE_MAX_BYTES,
                types: bilibi_media::ImageTypes::Raster,
            },
        }
    }

    /// Refuses an asset that is not a readable PNG, JPEG or WebP image of
    /// this tenant within the profile picture's size limit: the checks the
    /// page's upload makes, for an asset id an agent names.
    pub(crate) async fn check_profile_image(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        asset_id: i64,
    ) -> Result<bool> {
        let target_key = Self::profile_image_target_key(scope);
        match self
            .media
            .check_image(
                client,
                scope,
                asset_id,
                Self::profile_image_claim(&target_key),
            )
            .await
        {
            Ok(()) => Ok(true),
            Err(bilibi_media::Error::Database(error)) => Err(error),
            Err(_) => Ok(false),
        }
    }

    /// Saves `asset_id` as the signed-in account's picture, claiming a staged
    /// upload inside the transaction after writing the setting so live owner
    /// reference checks observe the updated setting.
    pub(crate) async fn set_profile_image_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        asset_id: i64,
    ) -> Result<bool> {
        let scope = self.fresh(tx.sql(), scope).await?;
        let target_key = Self::profile_image_target_key(&scope);
        let claim = Self::profile_image_claim(&target_key);
        match self
            .media
            .check_image(tx.sql(), &scope, asset_id, claim)
            .await
        {
            Ok(()) => {}
            Err(bilibi_media::Error::Database(error)) => return Err(error),
            Err(_) => return Ok(false),
        }
        let previous = self.current_profile_image_id(tx.sql(), &scope).await?;
        self.settings
            .put(
                tx,
                &scope,
                Target::User { company: None },
                crate::PROFILE_IMAGE_KEY,
                json!(asset_id),
            )
            .await?;
        match self
            .media
            .claim_image(tx, &scope, asset_id, claim, previous)
            .await
        {
            Ok(()) => Ok(true),
            Err(bilibi_media::Error::Database(error)) => Err(error),
            Err(_) => Ok(false),
        }
    }

    /// Removes the signed-in account's picture choice and releases its owned
    /// Media image slot for deferred cleanup after the signed-stream lifetime.
    pub(crate) async fn remove_profile_image_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<()> {
        let scope = self.fresh(tx.sql(), scope).await?;
        let target_key = Self::profile_image_target_key(&scope);
        let previous = self.current_profile_image_id(tx.sql(), &scope).await?;
        self.settings
            .delete(
                tx,
                &scope,
                Target::User { company: None },
                crate::PROFILE_IMAGE_KEY,
            )
            .await?;
        self.media
            .release_image(tx, &scope, "profile_image", &target_key, previous)
            .await
            .map_err(|error| match error {
                bilibi_media::Error::Database(error) => error,
                _ => Error::Internal,
            })
    }

    /// Where a fresh sign-in goes (Web's seam): a staff member with no desk
    /// always returns `None` so they land on the home page (even with a saved
    /// landing choice); everyone else lands on their chosen landing page when
    /// they still may open it, else `None`.
    pub async fn landing_route(&self, db: &Db, token: &str) -> Result<Option<String>> {
        let client = db.get().await?;
        let scope = self.sessions.activity(&**client, token).await?;
        if scope.actor().kind() == bilibi_tenancy::AccountKind::Staff
            && scope.current_company().is_none()
        {
            return Ok(None);
        }
        let choice = self.landing_choice(&**client, &scope).await?;
        if choice.is_empty() {
            return Ok(None);
        }
        Ok(self
            .landing_pages(&**client, &scope)
            .await?
            .into_iter()
            .find(|page| page.id == choice)
            .map(|page| page.route.to_owned()))
    }
}

/// Every contributed menu page whose requirement `decide` allows and that
/// sits under no refused container, in product order (siblings by `order`,
/// then label, then `id`, children under their parent). A tenant's saved
/// order is applied later by the shell and is not part of this list. A
/// refused page is not listed, but its children still are. The same reading
/// as `bilibi_menu::Menu::visible_tree`, over the inventory the catalog is
/// built from, since a module cannot hold the host's installed catalog.
fn reachable_pages(decide: &dyn Fn(&str) -> bool) -> Vec<LandingPage> {
    use bilibi_menu::MenuItem;
    let mut items: Vec<&'static MenuItem> = inventory::iter::<bilibi_module_registry::Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == bilibi_menu::ITEMS)
        .filter_map(|entry| entry.get::<MenuItem>().ok())
        .collect();
    items.sort_by_key(|item| (item.order, item.label.to_lowercase(), item.id));
    let ids: BTreeSet<&str> = items.iter().map(|item| item.id).collect();
    fn walk(
        items: &[&'static bilibi_menu::MenuItem],
        ids: &BTreeSet<&str>,
        parent: Option<&str>,
        depth: usize,
        decide: &dyn Fn(&str) -> bool,
        out: &mut Vec<LandingPage>,
    ) {
        if depth > 16 {
            return;
        }
        for item in items
            .iter()
            .filter(|item| item.parent == parent && item.parent.is_none_or(|id| ids.contains(id)))
        {
            // A landing page is a staff page; the portal menu is never one.
            let allowed = item.requirement.allowed(decide);
            if item.id == bilibi_menu::PORTAL_ROOT || (!allowed && item.is_container()) {
                continue;
            }
            if let Some(route) = item.route.filter(|route| allowed && route.starts_with('/')) {
                out.push(LandingPage {
                    id: item.id,
                    label: item.label,
                    route,
                });
            }
            walk(items, ids, Some(item.id), depth + 1, decide, out);
        }
    }
    let mut pages = Vec::new();
    walk(&items, &ids, None, 0, decide, &mut pages);
    pages
}
