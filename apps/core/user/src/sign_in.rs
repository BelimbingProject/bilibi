//! Neutral sign-in admission. Pending credentials live outside sessions;
//! only this facade can turn their freshly proved identity into a session.
use crate::password_sign_in::password_identity;
use crate::{
    credential_attempts::{self, Kind, Limits},
    identity::Audience,
    CredentialError, Login, UserService,
};
use bilibi_database::Db;
use bilibi_database::{Change, Context, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_session::AuthenticationAuthority;
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, ValueType, DEFINITIONS};
use bilibi_step_up::{Availability, Challenge, Method, Purpose, Spent};
use bilibi_tenancy::{AccountKind, Channel, Scope};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_postgres::GenericClient;

pub const SIGN_IN: &str = "core.user.sign_in";
/// A customer's sign-in at its tenant's portal (ADR 16); off by default.
pub const PORTAL_SIGN_IN: &str = "core.user.portal_sign_in";
const LIFETIME: &str = "user.sign_in_minutes";
pub(crate) const MIGRATION: (&str, &str) = (
    "core-user-015-sign-in",
    include_str!("../migrations/015-sign-in.sql"),
);
bilibi_step_up::declare!(
    "core/user",
    bilibi_step_up::Operation::new(SIGN_IN, "Sign in").off_by_default()
);
bilibi_step_up::declare!(
    "core/user",
    bilibi_step_up::Operation::new(PORTAL_SIGN_IN, "Customer portal sign-in").off_by_default()
);
inventory::submit! { Contribution::new(DEFINITIONS, LIFETIME, Provenance { module: "core/user", source: file!(), line: line!() }, &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global], default: || json!(5),
    nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(30.0), validator: None,
    editor: Some(Editor { group: "Session", label: "Sign-in challenge lifetime (minutes)",
        help: "Minutes to finish the second factor after entering a password.",
        capability: Some(crate::contributions::UPDATE), reveal_duration_ms: 5_000 }),
})) }

/// Presentation only. No Scope, session, API grant or live identity escapes.
pub struct PendingSignIn {
    pub csrf: String,
    pub methods: Vec<Method>,
    pub password_origin: bool,
}
struct Pending {
    id: i64,
    scope: Scope,
    hash: Vec<u8>,
    password_origin: bool,
    /// The step-up operation of the form the password came through.
    operation: &'static str,
}
struct HeldPending {
    scope: Scope,
    password_origin: bool,
    authority: AuthenticationAuthority,
}
fn fingerprint(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}
pub(crate) fn credential(pending: bool) -> Login {
    Login {
        token: uuid::Uuid::new_v4().simple().to_string(),
        csrf: uuid::Uuid::new_v4().simple().to_string(),
        pending,
    }
}
fn change(id: i64, old: &str, new: &str) -> Change {
    Change {
        kind: "user_sign_in".into(),
        id,
        old: json!({"state":old}),
        new: json!({"state":new}),
    }
}
async fn transition(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    state: &'static str,
) -> Result<()> {
    let tenant = scope.tenant();
    tx.mutate(move |sql| Box::pin(async move {
        sql.execute("UPDATE user_sign_ins SET state=$3 WHERE tenant_id=$1 AND id=$2 AND state='pending'", &[&tenant, &id, &state]).await?;
        Ok(((), vec![change(id, "pending", state)]))
    })).await
}

/// Take the account lock needed by either insert before the identity, as
/// account writes do. A full admission updates the identity in `admit`, so
/// take its write lock now. Check standing in a fresh statement after any wait.
async fn lock_admission(
    tx: &MutationTransaction<'_>,
    user: i64,
    pending: bool,
) -> Result<Option<(String, i64)>> {
    let tenant = tx.context().tenant;
    let hold = if pending { "SHARE" } else { "UPDATE" };
    let row = tx.sql().query_opt(&format!("SELECT i.password_hash,i.id FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.deleted_at IS NULL AND i.status='active' WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL AND u.status='active' FOR KEY SHARE OF u FOR {hold} OF i"), &[&tenant,&user]).await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

async fn admit(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    login: &Login,
    authority: AuthenticationAuthority,
) -> Result<()> {
    let (tenant, user) = (scope.tenant(), scope.user());
    let company = scope.current_company().map(|company| company.get());
    // The row keeps only the token's digest (`bilibi_session::session_id`).
    let (id, csrf) = (bilibi_session::session_id(&login.token), login.csrf.clone());
    let (authority_kind, authority_tenant, authority_provider, authority_company) =
        authority.stored();
    tx.mutate(move |sql| Box::pin(async move {
        sql.execute("INSERT INTO sessions(id,tenant_id,user_id,csrf,company_id,expires_at,authentication_authority,authentication_tenant_id,authentication_provider_id,authentication_company_id) VALUES($1,$2,$3,$4,$5,now()+interval '24 hours',$6,$7,$8,$9)", &[&id,&tenant,&user,&csrf,&company,&authority_kind,&authority_tenant,&authority_provider,&authority_company]).await?;
        let row=sql.query_one("SELECT i.id,i.last_tenant_id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2 FOR UPDATE OF i", &[&tenant,&user]).await?;
        let identity:i64=row.get(0);
        let previous:Option<i64>=row.get(1);
        sql.execute("UPDATE user_identities i SET last_tenant_id=$1,updated_at=now() FROM users u WHERE u.tenant_id=$1 AND u.id=$2 AND u.identity_id=i.id", &[&tenant,&user]).await?;
        // Never put the session bearer or its CSRF value in the audit trail.
        let mut changes=vec![Change {kind: "user_session_admission".into(), id: user, old: json!({}), new: json!({"admitted":true})}];
        if previous != Some(tenant) { changes.push(Change {kind:"user.tenant_choice".into(),id:identity,old:json!({"tenant_id":previous}),new:json!({"tenant_id":tenant})}); }
        Ok(((), changes))
    })).await
}
impl UserService {
    pub(crate) async fn insert_password_pending(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        identity: i64,
        stored: &str,
        login: &Login,
        kind: &'static str,
    ) -> Result<()> {
        let (tenant, user) = (scope.tenant(), scope.user());
        let minutes = self
            .settings
            .get_global(tx.sql(), LIFETIME)
            .await?
            .as_i64()
            .ok_or(Error::Internal)?;
        let (token_hash, csrf) = (fingerprint(&login.token), login.csrf.clone());
        let credential_hash = fingerprint(stored);
        tx.mutate(move |sql| Box::pin(async move {
            let id = sql.query_one("INSERT INTO user_sign_ins(tenant_id,user_id,identity_id,token_hash,csrf,credential_hash,state,expires_at,audience,authentication_authority) VALUES($1,$2,$3,$4,$5,$6,'pending',now()+make_interval(mins => $7::int),$8,'portable') RETURNING id", &[&tenant,&user,&identity,&token_hash,&csrf,&credential_hash,&(minutes as i32),&kind]).await?.get(0);
            Ok(((), vec![change(id, "password_verified", "pending")]))
        })).await
    }
}
impl UserService {
    pub(crate) async fn begin_sign_in(
        &self,
        db: &mut Db,
        audience: Audience,
        target_tenant: Option<i64>,
        email: &str,
        password: &str,
    ) -> std::result::Result<Login, CredentialError> {
        let (tenant, user, stored) =
            password_identity(db, self, audience, target_tenant, email, password).await?;
        let operation = match audience {
            Audience::Staff => SIGN_IN,
            Audience::Customer { .. } => PORTAL_SIGN_IN,
        };
        let pending = {
            let client = db.get().await.map_err(Error::from)?;
            let scope = self
                .authentication
                .authenticate(&**client, tenant, user, String::new())
                .await?;
            db.release();
            self.step_up.required(&scope, operation).await?
        };
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut context = Context::user(tenant, user, "user.sign_in.password_verified");
        if matches!(audience, Audience::Customer { .. }) {
            context.actor_role = Some("customer".into());
        }
        let mut tx = self.mutations.begin(&mut *client, context).await?;
        let Some((_, identity)) = lock_admission(&tx, user, pending)
            .await?
            .filter(|(hash, _)| *hash == stored)
        else {
            let _ = tx.rollback().await;
            crate::door_audit::sign_in_refused(
                &**client,
                tenant,
                user,
                audience,
                "credential_changed",
            )
            .await;
            return Err(CredentialError::Rejected);
        };
        let scope = self
            .authentication
            .authenticate(tx.sql(), tenant, user, String::new())
            .await?;
        // Company sign-in governs staff; customers have no single sign-on yet.
        if audience == Audience::Staff && !self.password_sso_allowed(tx.sql(), &scope).await? {
            let _ = tx.rollback().await;
            crate::door_audit::sign_in_refused(
                &**client,
                tenant,
                user,
                audience,
                "company_sign_in_required",
            )
            .await;
            return Err(CredentialError::CompanySignInRequired);
        }
        let login = credential(pending);
        if pending {
            self.insert_password_pending(
                &mut tx,
                &scope,
                identity,
                &stored,
                &login,
                audience.kind().as_str(),
            )
            .await?;
        } else {
            admit(&mut tx, &scope, &login, AuthenticationAuthority::portable()).await?;
        }
        tx.commit().await?;
        Ok(login)
    }

    /// Both credential methods enter the same pending/session storage and use
    /// the same second-factor completion, standing and password-version checks.
    pub(crate) async fn external_admission(
        &self,
        tx: &mut MutationTransaction<'_>,
        previous: &Scope,
        pending: bool,
        provider: i64,
    ) -> Result<Login> {
        let (tenant, user) = (previous.tenant(), previous.user());
        let company = previous.current_company().ok_or(Error::Unauthorized)?.get();
        let (stored, identity) = lock_admission(tx, user, pending)
            .await?
            .ok_or(Error::Unauthorized)?;
        let scope = self
            .authentication
            .authenticate_session(tx.sql(), tenant, user, None, Some(company), String::new())
            .await?;
        if scope.current_company().map(|id| id.get()) != Some(company) {
            return Err(Error::Forbidden);
        }
        let login = credential(pending);
        if pending {
            let credential_hash = fingerprint(&stored);
            let token_hash = fingerprint(&login.token);
            let csrf = login.csrf.clone();
            let minutes = self
                .settings
                .get_global(tx.sql(), LIFETIME)
                .await?
                .as_i64()
                .ok_or(Error::Internal)? as i32;
            tx.mutate(move|sql|Box::pin(async move{
                let id=sql.query_one("INSERT INTO user_sign_ins(tenant_id,user_id,identity_id,token_hash,csrf,credential_hash,state,expires_at,identity_provider_id,authentication_authority,authentication_tenant_id,authentication_provider_id,authentication_company_id) VALUES($1,$2,$3,$4,$5,$6,'pending',now()+make_interval(mins=>$7),$8,'tenant_sso',$1,$8,$9) RETURNING id",&[&tenant,&user,&identity,&token_hash,&csrf,&credential_hash,&minutes,&provider,&company]).await?.get(0);
                Ok(((),vec![change(id,"external_identity_verified","pending")]))
            })).await?;
        } else {
            admit(
                tx,
                &scope,
                &login,
                AuthenticationAuthority::tenant_sso(tenant, provider, company)?,
            )
            .await?;
        }
        Ok(login)
    }
    async fn external_pending_live(
        &self,
        sql: &impl tokio_postgres::GenericClient,
        scope: &Scope,
        id: i64,
    ) -> Result<()> {
        let company = scope.current_company().map(|company| company.get());
        let live:bool=sql.query_one("SELECT p.identity_provider_id IS NULL OR EXISTS(SELECT 1 FROM user_identity_providers c JOIN companies co ON co.tenant_id=c.tenant_id AND co.id=c.company_id AND co.deleted_at IS NULL JOIN user_external_identities i ON i.tenant_id=c.tenant_id AND i.provider_id=c.id JOIN user_external_sessions e ON e.tenant_id=c.tenant_id AND e.provider_id=c.id WHERE c.tenant_id=p.tenant_id AND c.id=p.identity_provider_id AND c.company_id=$3 AND c.enabled AND i.user_id=p.user_id AND e.user_id=p.user_id AND ((co.status<>'archived' AND EXISTS(SELECT 1 FROM users u WHERE u.tenant_id=c.tenant_id AND u.id=p.user_id AND u.kind='staff' AND u.deleted_at IS NULL AND u.all_desks)) OR EXISTS(SELECT 1 FROM user_desks d WHERE d.tenant_id=c.tenant_id AND d.company_id=c.company_id AND d.user_id=p.user_id)) AND e.id=p.external_session_id) FROM user_sign_ins p WHERE p.tenant_id=$1 AND p.id=$2",&[&scope.tenant(),&id,&company]).await?.get(0);
        if !live {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }

    // An opaque credential lookup is the same bootstrap exception as Session.
    // The resulting scope remains private and is re-proved for each action.
    // A pending sign-in completes only on the form of its own audience (ADR
    // 15): the staff second-factor step never admits a customer's password
    // into a staff session, nor the portal's a staff member's.
    async fn pending(&self, db: &mut Db, token: &str, kind: AccountKind) -> Result<Pending> {
        if token.len() != 32 {
            self.count_pending_rejected(kind);
            return Err(Error::Unauthorized);
        }
        let hash = fingerprint(token);
        let client = db.get_mut().await?;
        let Some(row) = client.query_opt("SELECT p.id,p.tenant_id,p.user_id,p.csrf,p.credential_hash,c.company_id,p.identity_provider_id IS NULL FROM user_sign_ins p LEFT JOIN user_identity_providers c ON c.tenant_id=p.tenant_id AND c.id=p.identity_provider_id WHERE p.token_hash=$1 AND p.state='pending' AND p.audience=$2", &[&hash,&kind.as_str()]).await? else {
            self.count_pending_rejected(kind);
            return Err(Error::Unauthorized);
        };
        let (id, tenant, user, csrf, stored, company): (
            i64,
            i64,
            i64,
            String,
            Vec<u8>,
            Option<i64>,
        ) = (
            row.get(0),
            row.get(1),
            row.get(2),
            row.get(3),
            row.get(4),
            row.get(5),
        );
        let mut context = Context::user(tenant, user, "user.sign_in.expired");
        if kind == AccountKind::Customer {
            context.actor_role = Some("customer".into());
        }
        let mut tx = self.mutations.begin(&mut *client, context).await?;
        let Some(expired_row) = tx
            .sql()
            .query_opt(
                "SELECT expires_at<=clock_timestamp() FROM user_sign_ins WHERE tenant_id=$1 AND id=$2 AND state='pending' FOR UPDATE",
                &[&tenant, &id],
            )
            .await?
        else {
            let _ = tx.rollback().await;
            self.count_pending_rejected(kind);
            return Err(Error::Unauthorized);
        };
        let expired: bool = expired_row.get(0);
        if expired {
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE user_sign_ins SET state='expired' WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &id],
                    )
                    .await?;
                    Ok(((), vec![change(id, "pending", "expired")]))
                })
            })
            .await?;
            tx.commit().await?;
            return Err(Error::Unauthorized);
        }
        tx.rollback().await?;
        let scope = match self
            .authentication
            .authenticate_session(&**client, tenant, user, None, company, csrf)
            .await
        {
            Ok(scope) => scope,
            Err(error @ (Error::Unauthorized | Error::Forbidden | Error::NotFound)) => {
                self.count_pending_rejected(kind);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if scope.actor().kind() != kind {
            self.count_pending_rejected(kind);
            return Err(Error::Unauthorized);
        }
        let current = client
            .query_opt(
                "SELECT i.password_hash FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2",
                &[&tenant, &user],
            )
            .await?;
        if !current.is_some_and(|row| fingerprint(&row.get::<_, String>(0)) == stored) {
            self.count_pending_rejected(kind);
            return Err(Error::Unauthorized);
        }
        if let Err(error) = self.external_pending_live(&**client, &scope, id).await {
            if matches!(error, Error::Unauthorized) {
                self.count_pending_rejected(kind);
            }
            return Err(error);
        }
        let operation = match kind {
            AccountKind::Staff => SIGN_IN,
            AccountKind::Customer => PORTAL_SIGN_IN,
        };
        Ok(Pending {
            id,
            scope,
            hash,
            password_origin: row.get(6),
            operation,
        })
    }

    /// The staff sign-in's second-factor step (`/login/challenge`); a
    /// customer's pending sign-in is not found here.
    pub async fn pending_sign_in(&self, db: &mut Db, token: &str) -> Result<PendingSignIn> {
        self.pending_sign_in_of(db, token, AccountKind::Staff).await
    }
    /// A customer's pending portal sign-in, for the portal's challenge page;
    /// a staff pending sign-in is not found here.
    pub async fn portal_pending_sign_in(&self, db: &mut Db, token: &str) -> Result<PendingSignIn> {
        self.pending_sign_in_of(db, token, AccountKind::Customer)
            .await
    }
    async fn pending_sign_in_of(
        &self,
        db: &mut Db,
        token: &str,
        kind: AccountKind,
    ) -> Result<PendingSignIn> {
        let pending = self.pending(db, token, kind).await?;
        Ok(PendingSignIn {
            csrf: pending.scope.csrf.clone(),
            password_origin: pending.password_origin,
            methods: self.step_up.enrolled_methods(&pending.scope).await?,
        })
    }

    /// File a reset request only while this staff pending sign-in still holds
    /// the password proof and its own CSRF value.
    pub async fn request_sign_in_two_factor_reset(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
    ) -> Result<crate::two_factor::recovery::RequestOutcome> {
        self.request_sign_in_two_factor_reset_of(db, token, csrf, AccountKind::Staff)
            .await
    }

    /// The same request from a customer portal pending sign-in.
    pub async fn portal_request_sign_in_two_factor_reset(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
    ) -> Result<crate::two_factor::recovery::RequestOutcome> {
        self.request_sign_in_two_factor_reset_of(db, token, csrf, AccountKind::Customer)
            .await
    }

    async fn request_sign_in_two_factor_reset_of(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        kind: AccountKind,
    ) -> Result<crate::two_factor::recovery::RequestOutcome> {
        let pending = self.pending(db, token, kind).await?;
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                pending
                    .scope
                    .mutation_context("user.two_factor.reset_requested"),
            )
            .await?;
        crate::two_factor::lock_reset_target(&tx, pending.scope.tenant(), pending.scope.user())
            .await?;
        let held = match self.hold_pending(&tx, &pending, csrf).await {
            Ok(held) => held,
            Err(error) => {
                tx.rollback().await?;
                db.release();
                self.pending(db, token, kind).await?;
                return Err(error);
            }
        };
        if !held.password_origin {
            return Err(Error::Forbidden);
        }
        let outcome = crate::two_factor::recovery::request_in(self, &mut tx, &held.scope).await?;
        tx.commit().await?;
        Ok(outcome)
    }

    async fn hold_pending(
        &self,
        tx: &MutationTransaction<'_>,
        pending: &Pending,
        csrf: &str,
    ) -> Result<HeldPending> {
        if csrf != pending.scope.csrf {
            return Err(Error::Forbidden);
        }
        let row = tx.sql().query_opt("SELECT i.password_hash,p.credential_hash,p.identity_provider_id,p.authentication_authority,p.authentication_tenant_id,p.authentication_provider_id,p.authentication_company_id FROM user_sign_ins p JOIN user_identities i ON i.id=p.identity_id WHERE p.tenant_id=$1 AND p.id=$2 AND p.token_hash=$3 AND p.state='pending' AND p.expires_at>clock_timestamp() FOR UPDATE OF p", &[&pending.scope.tenant(),&pending.id,&pending.hash]).await?.ok_or(Error::Unauthorized)?;
        if fingerprint(&row.get::<_, String>(0)) != row.get::<_, Vec<u8>>(1) {
            return Err(Error::Unauthorized);
        }
        let scope = self
            .authentication
            .reprove(tx.sql(), &pending.scope)
            .await?;
        self.external_pending_live(tx.sql(), &scope, pending.id)
            .await?;
        Ok(HeldPending {
            scope,
            password_origin: row.get::<_, Option<i64>>(2).is_none(),
            authority: match row.get::<_, &str>(3) {
                "portable" if row.get::<_, Option<i64>>(4).is_none() => {
                    AuthenticationAuthority::portable()
                }
                "tenant_sso" => AuthenticationAuthority::tenant_sso(
                    row.get::<_, Option<i64>>(4).ok_or(Error::Unauthorized)?,
                    row.get::<_, Option<i64>>(5).ok_or(Error::Unauthorized)?,
                    row.get::<_, Option<i64>>(6).ok_or(Error::Unauthorized)?,
                )?,
                _ => return Err(Error::Unauthorized),
            },
        })
    }

    /// Explicit start/resend. GET never delivers a challenge.
    pub async fn start_sign_in_challenge(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        method: &str,
    ) -> Result<Challenge> {
        self.start_challenge_of(db, token, csrf, method, AccountKind::Staff)
            .await
    }
    /// The portal's explicit start/resend of a customer's second step.
    pub async fn portal_start_sign_in_challenge(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        method: &str,
    ) -> Result<Challenge> {
        self.start_challenge_of(db, token, csrf, method, AccountKind::Customer)
            .await
    }
    async fn start_challenge_of(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        method: &str,
        kind: AccountKind,
    ) -> Result<Challenge> {
        let pending = self.pending(db, token, kind).await?;
        if csrf != pending.scope.csrf {
            return Err(Error::Forbidden);
        }
        let target = pending.id.to_string();
        let challenge = self
            .step_up
            .start(
                &pending.scope,
                method,
                Purpose {
                    operation: pending.operation,
                    target: &target,
                    channel: Channel::Web,
                    opens_window: false,
                },
            )
            .await?;
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                pending
                    .scope
                    .mutation_context("user.sign_in.challenge_requested"),
            )
            .await?;
        if let Err(error) = self.hold_pending(&tx, &pending, csrf).await {
            tx.rollback().await?;
            db.release();
            // Record an expiry observed while delivery/verification was in flight.
            self.pending(db, token, kind).await?;
            return Err(error);
        }
        let id = pending.id;
        let method = method.to_owned();
        let availability = match challenge.availability {
            Availability::Ready => "ready",
            Availability::RetryLater => "retry_later",
            Availability::Unavailable => "unavailable",
        };
        tx.mutate(move |_| {
            Box::pin(async move {
                Ok((
                    (),
                    vec![Change {
                        kind: "user_sign_in".into(),
                        id,
                        old: json!({"state":"pending"}),
                        new: json!({"state":"pending","method":method,"challenge":availability}),
                    }],
                ))
            })
        })
        .await?;
        tx.commit().await?;
        Ok(challenge)
    }

    /// Returns no admission for a wrong/locked/unavailable proof. A pending
    /// row lock serializes competing submits; proof alone never admits twice.
    pub async fn complete_sign_in(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        method: &str,
        code: &str,
    ) -> Result<Option<Login>> {
        self.complete_of(db, token, csrf, method, code, AccountKind::Staff)
            .await
    }
    /// A customer's second step: the same proof, row lock and admission as
    /// staff's, for a customer's pending portal sign-in only.
    pub async fn portal_complete_sign_in(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        method: &str,
        code: &str,
    ) -> Result<Option<Login>> {
        self.complete_of(db, token, csrf, method, code, AccountKind::Customer)
            .await
    }
    async fn complete_of(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        method: &str,
        code: &str,
        kind: AccountKind,
    ) -> Result<Option<Login>> {
        let pending = self.pending(db, token, kind).await?;
        if csrf != pending.scope.csrf {
            return Err(Error::Forbidden);
        }
        let target = pending.id.to_string();
        let spent = self
            .step_up
            .verify(
                &pending.scope,
                method,
                code,
                Purpose {
                    operation: pending.operation,
                    target: &target,
                    channel: Channel::Web,
                    opens_window: false,
                },
            )
            .await?;
        if spent != Spent::Accepted {
            return Ok(None);
        }
        // Verification commits through its provider before admission begins.
        // Never nest a provider's transaction in the admission boundary.
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                pending.scope.mutation_context("user.sign_in.admitted"),
            )
            .await?;
        crate::two_factor::lock_reset_target(&tx, pending.scope.tenant(), pending.scope.user())
            .await?;
        let held = match self.hold_pending(&tx, &pending, csrf).await {
            Ok(held) => held,
            Err(error) => {
                tx.rollback().await?;
                db.release();
                // Record an expiry observed while delivery/verification was in flight.
                self.pending(db, token, kind).await?;
                return Err(error);
            }
        };
        // Company sign-in governs staff; a customer has no single sign-on.
        if kind == AccountKind::Staff
            && held.password_origin
            && !self.password_sso_allowed(tx.sql(), &held.scope).await?
        {
            let _ = tx.rollback().await;
            crate::door_audit::sign_in_refused(
                &**client,
                held.scope.tenant(),
                held.scope.user(),
                Audience::Staff,
                "company_sign_in_required",
            )
            .await;
            return Err(Error::Unauthorized);
        }
        // Delivery/verification can take time. Expiry and standing still win.
        let login = credential(false);
        transition(&mut tx, &held.scope, pending.id, "admitted").await?;
        admit(&mut tx, &held.scope, &login, held.authority).await?;
        let tenant = held.scope.tenant();
        let id = pending.id;
        let session_hash = crate::sso::hash(&login.token);
        let external: Option<i64> = tx
            .sql()
            .query_one(
                "SELECT external_session_id FROM user_sign_ins WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &id],
            )
            .await?
            .get(0);
        if external.is_some() {
            tx.mutate(move|sql|Box::pin(async move{
            let rows=sql.query("UPDATE user_external_sessions SET session_hash=$3 WHERE tenant_id=$1 AND id=(SELECT external_session_id FROM user_sign_ins WHERE tenant_id=$1 AND id=$2) RETURNING id",&[&tenant,&id,&session_hash]).await?;
            Ok(((),rows.iter().map(|r|crate::sso::change("user.external_session",r.get(0),json!({"pending":true}),json!({"pending":false}))).collect()))
        })).await?;
        }
        tx.commit().await?;
        Ok(Some(login))
    }

    pub async fn cancel_sign_in(&self, db: &mut Db, token: &str, csrf: &str) -> Result<()> {
        self.cancel(db, token, csrf, AccountKind::Staff).await
    }
    /// A customer's pending portal sign-in ends (ADR 16), on the challenge
    /// page's Cancel.
    pub async fn portal_cancel_sign_in(&self, db: &mut Db, token: &str, csrf: &str) -> Result<()> {
        self.cancel(db, token, csrf, AccountKind::Customer).await
    }
    async fn cancel(&self, db: &mut Db, token: &str, csrf: &str, kind: AccountKind) -> Result<()> {
        let pending = self.pending(db, token, kind).await?;
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                pending.scope.mutation_context("user.sign_in.cancelled"),
            )
            .await?;
        if let Err(error) = self.hold_pending(&tx, &pending, csrf).await {
            tx.rollback().await?;
            db.release();
            // Record an expiry observed while delivery/verification was in flight.
            self.pending(db, token, kind).await?;
            return Err(error);
        }
        transition(&mut tx, &pending.scope, pending.id, "cancelled").await?;
        tx.commit().await
    }
}

/// Called by Core User's always-installed factor lifecycle adapter, in the
/// owner's transaction, so reset, membership removal and sign-out revoke pending entry.
pub(crate) async fn revoke(
    sql: &tokio_postgres::Transaction<'_>,
    tenant: i64,
    user: i64,
) -> Result<Vec<Change>> {
    Ok(sql.query("UPDATE user_sign_ins SET state='revoked' WHERE tenant_id=$1 AND user_id=$2 AND state='pending' RETURNING id", &[&tenant,&user]).await?.into_iter().map(|row| change(row.get(0),"pending","revoked")).collect())
}

// ---- wrong-password limit (password step) ----------------------------------
// The sign-in attempt limit: wrong passwords are counted per account in the
// shared credential counter (`credential_attempts`, kind `sign_in`), and the
// one that reaches the limit locks that account's sign-in. The lock starts at
// one minute and doubles with each lock in a row up to the operator's limit;
// a wrong password while locked is not counted and never extends it. The
// public answer stays that of a wrong password, so the form never says
// whether an account exists or is locked. The owner and administrators do
// see it: every failure and lock is audited, the owner is mailed a reset
// link when a lock starts, and an administrator sees and lifts it on the
// account page. The numbers are operator settings (below). Before
// a session exists the actor is the system principal `sign-in`, as the
// server command `two-factor-reset` is for its own writes.

/// Sign-in limits (`credential_attempts`, kind `sign_in`), installation-wide
/// operator settings beside the sign-in challenge lifetime.
pub(crate) const SIGN_IN_MAX_FAILURES: &str = "user.sign_in.max_failures";
pub(crate) const SIGN_IN_WINDOW_MINUTES: &str = "user.sign_in.window_minutes";
pub(crate) const SIGN_IN_LOCK_MINUTES: &str = "user.sign_in.lock_minutes";
pub(crate) const SIGN_IN_PER_SENDER: &str = "user.sign_in.per_sender_per_minute";
/// Forgotten-password and reset requests one address may send per minute,
/// staff and portal together: each costs a password hash, even for an
/// unknown address, so a sender is bounded before any of that work.
pub(crate) const RECOVERY_PER_SENDER: &str = "user.recovery.per_sender_per_minute";
const JOINS_PER_SENDER: &str = "user.invitation.per_sender_per_minute";
const GLOBAL: &[ScopeKind] = &[ScopeKind::Global];
macro_rules! sign_in_setting {
    ($key:expr, $default:expr, $min:expr, $max:expr, $label:expr, $help:expr) => {
        inventory::submit! { Contribution::new(DEFINITIONS, $key, Provenance { module: "core/user", source: file!(), line: line!() }, &Setting::Definition(Definition {
            value_type: ValueType::Integer, scopes: GLOBAL, default: || json!($default), nullable: false, encrypted: false,
            minimum: Some($min), maximum: Some($max), validator: None,
            editor: Some(Editor { group: "Session", label: $label, help: $help, capability: Some(crate::contributions::UPDATE), reveal_duration_ms: 5_000 }),
        })) }
    };
}
sign_in_setting!(
    SIGN_IN_MAX_FAILURES,
    5,
    1.0,
    100.0,
    "Wrong passwords before a lock",
    "How many wrong passwords within the window lock an account's sign-in."
);
sign_in_setting!(
    SIGN_IN_WINDOW_MINUTES,
    15,
    1.0,
    1_440.0,
    "Wrong-password window",
    "Minutes in which wrong passwords are counted toward a lock."
);
sign_in_setting!(
    SIGN_IN_LOCK_MINUTES,
    15,
    1.0,
    1_440.0,
    "Longest sign-in lock",
    "The first lock lasts one minute and doubles with each lock in a row, up to this many minutes."
);
sign_in_setting!(
    SIGN_IN_PER_SENDER,
    10,
    1.0,
    10_000.0,
    "Sign-in attempts per minute",
    "Most sign-in attempts one address can make per minute, on each server."
);
sign_in_setting!(
    RECOVERY_PER_SENDER,
    5,
    1.0,
    10_000.0,
    "Password recovery requests per minute",
    "Most forgotten-password and reset requests one address can send per minute, on each server, staff and customer portal together."
);
sign_in_setting!(
    JOINS_PER_SENDER,
    30,
    1.0,
    10_000.0,
    "New members per minute",
    "How many people can set a password by invitation from the same address each minute on each server."
);

const KIND: Kind = Kind::SignIn;
/// The system principal behind writes made before anyone is signed in
/// (failures, locks, reset tokens).
pub(crate) const PRINCIPAL: &str = "sign-in";

impl UserService {
    /// The operator's sign-in limits, read on every attempt.
    pub(crate) async fn sign_in_limits(
        &self,
        client: &(impl GenericClient + Sync),
    ) -> Result<Limits> {
        let number =
            |value: serde_json::Value| value.as_i64().filter(|n| *n > 0).ok_or(Error::Internal);
        Ok(Limits {
            max_failures: number(
                self.settings
                    .get_global(client, SIGN_IN_MAX_FAILURES)
                    .await?,
            )?,
            window_seconds: number(
                self.settings
                    .get_global(client, SIGN_IN_WINDOW_MINUTES)
                    .await?,
            )? as f64
                * 60.0,
            lock_seconds: number(
                self.settings
                    .get_global(client, SIGN_IN_LOCK_MINUTES)
                    .await?,
            )? as f64
                * 60.0,
            growing: true,
        })
    }

    /// Most sign-in attempts one address may make per minute.
    pub async fn sign_in_per_sender(&self, db: &Db) -> Result<u32> {
        self.per_sender(db, SIGN_IN_PER_SENDER).await
    }
    /// The operator's limit on password recovery requests per sender per
    /// minute, which the host checks before a forgotten-password or reset
    /// request reaches any password work.
    pub async fn recovery_per_sender(&self, db: &Db) -> Result<u32> {
        self.per_sender(db, RECOVERY_PER_SENDER).await
    }
    /// First passwords for verified staff invitations only.
    pub async fn joins_per_sender(&self, db: &Db) -> Result<u32> {
        self.per_sender(db, JOINS_PER_SENDER).await
    }
    async fn per_sender(&self, db: &Db, key: &str) -> Result<u32> {
        let client = db.get().await?;
        self.settings
            .get_global(&**client, key)
            .await?
            .as_u64()
            .and_then(|limit| u32::try_from(limit).ok())
            .ok_or(Error::Internal)
    }

    /// After the right password: a count or a finished lock is forgotten
    /// (`user.sign_in.passed`), so the next lock starts at one minute again.
    pub(crate) async fn sign_in_passed(
        &self,
        db: &mut Db,
        tenant: i64,
        user: i64,
        audience: Audience,
    ) -> Result<()> {
        let client = db.get_mut().await?;
        let mut context = Context::user(tenant, user, "user.sign_in.passed");
        if matches!(audience, Audience::Customer { .. }) {
            context.actor_role = Some("customer".into());
        }
        let mut tx = self.mutations.begin(&mut *client, context).await?;
        let forgotten = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    if !credential_attempts::forget(sql, tenant, user, KIND).await? {
                        return Err(Error::Conflict);
                    }
                    let change = credential_attempts::change(
                        user,
                        KIND,
                        json!({}),
                        json!({"cleared_by": "sign_in"}),
                    );
                    Ok(((), vec![change]))
                })
            })
            .await;
        match forgotten {
            Ok(()) => tx.commit().await,
            Err(Error::Conflict) => tx.rollback().await,
            Err(error) => Err(error),
        }
    }
}

impl crate::reset::ResetMail {
    /// Counts one wrong password (`user.sign_in.failed`); the one that
    /// reaches the limit locks sign-in (`user.sign_in.locked`). The first
    /// lock of a run mails the owner a reset link; later locks of the same
    /// run (it ends at a sign-in or reset) mail nothing, so a
    /// stranger repeating wrong passwords cannot flood the owner's inbox.
    /// Nothing is counted while locked. The sign-in form runs this after it
    /// answers (`password_sign_in::password_identity`), so a wrong password on a
    /// real address takes no longer than one on an unknown address.
    /// Pass `identity_already_locked` only while the caller holds the identity
    /// lock through this call. Profile uses a separate transaction here so a
    /// refused save cannot roll back the failed attempt.
    pub(crate) async fn sign_in_failed(
        &self,
        db: &mut Db,
        tenant: i64,
        user: i64,
        limits: Limits,
        identity_already_locked: bool,
    ) -> Result<()> {
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, PRINCIPAL, "user.sign_in.failed"),
            )
            .await?;
        if !identity_already_locked
            && tx.sql().query_opt(
                "SELECT i.id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2 FOR NO KEY UPDATE OF i",
                &[&tenant, &user],
            ).await?.is_none()
        {
            return tx.rollback().await;
        }
        let counted = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let failures = credential_attempts::count(sql, tenant, user, KIND, limits)
                        .await?
                        .ok_or(Error::Conflict)?;
                    Ok((
                        failures,
                        vec![credential_attempts::change(
                            user,
                            KIND,
                            json!({}),
                            json!({"failures": failures}),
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
        if failures < limits.max_failures {
            return tx.commit().await;
        }
        let lock = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let lock = credential_attempts::lock(sql, tenant, user, KIND, limits).await?;
                    let change = credential_attempts::change(
                        user,
                        KIND,
                        json!({}),
                        json!({"locked_until": lock.until}),
                    );
                    Ok((lock, vec![change]))
                })
            })
            .await?;
        tx.commit_operations(&["user.sign_in.failed", "user.sign_in.locked"])
            .await?;
        if lock.locks == 1 {
            self.notify_sign_in_lock(tenant, user, lock.minutes);
        }
        Ok(())
    }
}
