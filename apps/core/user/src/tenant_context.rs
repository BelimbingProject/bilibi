//! Tenant switching. The tenant a staff
//! browser session works in is separate from a desk:
//! a tenant membership changes the authorization boundary, while desks remain
//! workplaces inside one tenant (ADR 18).
use crate::{Login, UserService, SIGN_IN};
use bilibi_audit::{record_action, Attribution, RequestInfo};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction};
use bilibi_security::Scope;
use bilibi_tenancy::AccountKind;
use serde_json::json;
use std::{future::Future, pin::Pin, sync::Arc};
use tokio_postgres::GenericClient;

/// Portable browser session rotation facts handed to [`TenantSessionSwitch`]
/// inside the owning tenant-switch transaction.
#[derive(Clone, Copy, Debug)]
pub struct RotatedTenantSession<'a> {
    pub identity: i64,
    pub old_session_id: &'a str,
    pub new_session_id: &'a str,
    pub from_tenant: i64,
    pub from_user: i64,
    pub target_tenant: i64,
    pub target_user: i64,
}

pub type TenantSwitchFuture<'a> =
    Pin<Box<dyn Future<Output = bilibi_database::Result<()>> + Send + 'a>>;

/// Seam for `core/agent` to preserve portable AI Connect session bindings
/// across browser session-ID rotation without `core/user` touching agent tables.
pub trait TenantSessionSwitch: Send + Sync {
    fn rotate<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        rotated: RotatedTenantSession<'a>,
    ) -> TenantSwitchFuture<'a>;
}

#[derive(Clone, Debug)]
pub struct TenantChoice {
    pub id: i64,
    pub name: String,
    pub current: bool,
}

/// How entering another tenant continues. `Challenge` carries a pending
/// sign-in for the existing second-factor page; `Sso` names the target
/// company's enforced sign-in connection.
pub enum TenantEntry {
    Entered(Login),
    Challenge(Login),
    Sso(String),
    /// The current proof belongs to another tenant. The browser must prove
    /// the portable identity for this target before the old session is replaced.
    Reauthenticate {
        tenant: i64,
        provider: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum TenantChoiceRefusal {
    #[error("That tenant is not available to you.")]
    Unavailable,
    #[error(
        "This tenant needs a second factor you have not set up. Ask its administrator for help."
    )]
    EntryPolicy,
    #[error(transparent)]
    Other(#[from] Error),
}

impl UserService {
    /// Registers the owner hook that keeps portable AI Connect switches
    /// attached across browser tenant session rotation.
    pub fn bind_tenant_switch(
        &self,
        hook: Arc<dyn TenantSessionSwitch>,
    ) -> bilibi_module_registry::Result<()> {
        self.tenant_switch.set(hook).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate user tenant session switch binding".into(),
            )
        })
    }

    /// Display-only live staff memberships belonging to the signed-in
    /// identity. The switch repeats every proof under a row lock.
    pub async fn tenant_choices(
        &self,
        sql: &impl GenericClient,
        scope: &Scope,
    ) -> bilibi_database::Result<Vec<TenantChoice>> {
        if scope.impersonator().is_some() {
            return Ok(Vec::new());
        }
        let rows = sql
            .query(
                "SELECT other.tenant_id,t.name,other.tenant_id=$1 FROM users current JOIN users other ON other.identity_id=current.identity_id JOIN tenants t ON t.id=other.tenant_id WHERE current.tenant_id=$1 AND current.id=$2 AND current.kind='staff' AND other.kind='staff' AND other.status='active' AND other.deleted_at IS NULL AND t.status='active' AND t.deleted_at IS NULL ORDER BY lower(t.name),other.tenant_id",
                &[&scope.tenant(), &scope.user()],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| TenantChoice {
                id: row.get(0),
                name: row.get(1),
                current: row.get(2),
            })
            .collect())
    }

    /// Replaces one ordinary staff session with a session in another live
    /// membership of the same identity. The bearer and CSRF secret rotate.
    /// A target enforcing company sign-in continues at that connection, and a
    /// target requiring a sign-in factor continues at the second-factor page;
    /// neither changes the current session. A target requiring a factor the
    /// holder has not enrolled, and impersonation, are refused.
    pub async fn choose_tenant(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        target: i64,
        request: &RequestInfo,
    ) -> std::result::Result<TenantEntry, TenantChoiceRefusal> {
        if target <= 0 {
            return Err(Error::Invalid.into());
        }
        let client = db.get_mut().await.map_err(Error::from)?;
        let (current, authority) = self
            .sessions
            .activity_with_authority(&**client, token)
            .await?;
        if current.csrf != csrf {
            return Err(Error::Forbidden.into());
        }
        if current.impersonator().is_some() {
            return Err(TenantChoiceRefusal::Unavailable);
        }
        if target == current.tenant() {
            return Ok(TenantEntry::Entered(Login {
                token: token.to_owned(),
                csrf: csrf.to_owned(),
                pending: false,
            }));
        }
        let target_user = client
            .query_opt(
                "SELECT other.id FROM users current JOIN users other ON other.identity_id=current.identity_id JOIN tenants t ON t.id=other.tenant_id WHERE current.tenant_id=$1 AND current.id=$2 AND other.tenant_id=$3 AND current.kind='staff' AND other.kind='staff' AND other.status='active' AND other.deleted_at IS NULL AND t.status='active' AND t.deleted_at IS NULL",
                &[&current.tenant(), &current.user(), &target],
            )
            .await
            .map_err(Error::from)?
            .map(|row| row.get::<_, i64>(0))
            .ok_or(TenantChoiceRefusal::Unavailable)?;
        let new_csrf = uuid::Uuid::new_v4().simple().to_string();
        let target_scope = self
            .authentication
            .authenticate_session(&**client, target, target_user, None, None, new_csrf.clone())
            .await
            .map_err(|_| TenantChoiceRefusal::Unavailable)?;
        let password_allowed = self.password_sso_allowed(&**client, &target_scope).await?;
        if !password_allowed || !authority.admits_tenant(target) {
            let company = target_scope.current_company().map(|id| id.get());
            let provider = client
                .query_opt(
                    "SELECT public_id FROM user_identity_providers WHERE tenant_id=$1 AND company_id=$2 AND enabled AND ($3 OR enforce_sso) ORDER BY id LIMIT 1",
                    &[&target, &company, &password_allowed],
                )
                .await
                .map_err(Error::from)?
                .map(|row| row.get(0));
            if !password_allowed {
                return provider
                    .map(TenantEntry::Sso)
                    .ok_or(TenantChoiceRefusal::EntryPolicy);
            }
            return Ok(TenantEntry::Reauthenticate {
                tenant: target,
                provider,
            });
        }
        if self.step_up.required(&target_scope, SIGN_IN).await? {
            if self
                .step_up
                .enrolled_methods(&target_scope)
                .await?
                .is_empty()
            {
                return Err(TenantChoiceRefusal::EntryPolicy);
            }
            let login = crate::sign_in::credential(true);
            let mut tx = self
                .mutations
                .begin(
                    &mut *client,
                    target_scope.mutation_context("user.tenant.entry_challenged"),
                )
                .await?;
            let row = tx
                .sql()
                .query_one(
                    "SELECT i.password_hash,i.id FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.deleted_at IS NULL AND i.status='active' WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL AND u.status='active' FOR SHARE OF i",
                    &[&target, &target_user],
                )
                .await
                .map_err(Error::from)?;
            let stored: String = row.get(0);
            self.insert_password_pending(
                &mut tx,
                &target_scope,
                row.get(1),
                &stored,
                &login,
                AccountKind::Staff.as_str(),
            )
            .await?;
            tx.commit().await?;
            return Ok(TenantEntry::Challenge(login));
        }
        let new_token = uuid::Uuid::new_v4().simple().to_string();
        let company = target_scope.current_company().map(|id| id.get());
        let from_tenant = current.tenant();
        let from_user = current.user();
        let old_csrf = current.csrf.clone();
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                target_scope.mutation_context("user.tenant.switch"),
            )
            .await?;
        // Seat an operator's own membership before the session moves: linking
        // its Person ends that membership's sessions.
        self.seat_first_entry_in(&mut tx, &target_scope).await?;
        let current_id = bilibi_session::session_id(token);
        let next_id = bilibi_session::session_id(&new_token);
        let old_session = current_id.clone();
        let new_session = next_id.clone();
        let next_csrf = new_csrf.clone();
        let identity = match tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql.query_opt(
                        "UPDATE sessions s SET id=$6,tenant_id=$3,user_id=$4,csrf=$7,company_id=$8,held_company_id=NULL,impersonator_id=NULL,last_activity=now(),stepped_up_at=NULL,step_up_used_at=NULL,step_up_spent_at=NULL FROM users current,users target_user,tenants target_tenant WHERE s.id=$5 AND s.tenant_id=$1 AND s.user_id=$2 AND s.csrf=$9 AND s.impersonator_id IS NULL AND s.authentication_authority='portable' AND current.tenant_id=$1 AND current.id=$2 AND target_user.tenant_id=$3 AND target_user.id=$4 AND target_user.identity_id=current.identity_id AND target_user.status='active' AND target_user.deleted_at IS NULL AND target_tenant.id=$3 AND target_tenant.status='active' AND target_tenant.deleted_at IS NULL RETURNING current.identity_id",
                        &[&from_tenant,&from_user,&target,&target_user,&current_id,&next_id,&next_csrf,&company,&old_csrf],
                    ).await?;
                    let Some(row) = row else { return Err(Error::Unauthorized); };
                    let identity: i64 = row.get(0);
                    sql.execute("UPDATE user_identities SET last_tenant_id=$2,updated_at=now() WHERE id=$1 AND status='active' AND deleted_at IS NULL", &[&identity,&target]).await?;
                    Ok((identity, vec![Change { kind: "user.tenant_choice".into(), id: identity, old: json!({"tenant_id":from_tenant}), new: json!({"tenant_id":target}) }]))
                })
            })
            .await
        {
            Ok(identity) => identity,
            Err(error) => return Err(error.into()),
        };
        if let Some(hook) = self.tenant_switch.get() {
            hook.rotate(
                &mut tx,
                RotatedTenantSession {
                    identity,
                    old_session_id: &old_session,
                    new_session_id: &new_session,
                    from_tenant,
                    from_user,
                    target_tenant: target,
                    target_user,
                },
            )
            .await?;
        }
        record_action(
            tx.sql(),
            &Attribution::from_scope(&target_scope),
            Some(request),
            "user.tenant.switched",
            json!({
                "semantic": true,
                "source": "TenantContext",
                "summary": "Entered another tenant membership",
                "surface": "shell.tenant",
                "context": {"from": from_tenant, "to": target},
                "result": "succeeded"
            }),
            false,
        )
        .await?;
        tx.commit().await?;
        self.sessions.announce_tenant_switch(from_tenant, token);
        Ok(TenantEntry::Entered(Login {
            token: new_token,
            csrf: new_csrf,
            pending: false,
        }))
    }

    /// Ends the session a browser held before a second-factor or company
    /// sign-in carried it into another membership of the same identity, and
    /// closes that session's live pages. Any other new session leaves it be.
    pub async fn retire_replaced_session(
        &self,
        db: &mut Db,
        old: &str,
        new: &str,
    ) -> Result<(), Error> {
        let client = db.get_mut().await?;
        let Ok(current) = self.sessions.activity(&**client, old).await else {
            return Ok(());
        };
        if current.impersonator().is_some() {
            return Ok(());
        }
        let (tenant, user) = (current.tenant(), current.user());
        let (old_id, new_id) = (
            bilibi_session::session_id(old),
            bilibi_session::session_id(new),
        );
        // A different person's sign-in, including accepting an invitation in
        // a browser that already holds a session, leaves that session alone.
        // `mutate` refuses a write that changes nothing, so look first.
        let replaces = client
            .query_opt(
                "SELECT 1 FROM sessions s \
                 JOIN sessions n ON n.id=$4 \
                 JOIN users nu ON nu.tenant_id=n.tenant_id AND nu.id=n.user_id \
                 JOIN users ou ON ou.tenant_id=s.tenant_id AND ou.id=s.user_id \
                 WHERE s.id=$1 AND s.tenant_id=$2 AND s.user_id=$3 \
                   AND s.impersonator_id IS NULL AND n.tenant_id<>s.tenant_id \
                   AND ou.identity_id IS NOT NULL AND ou.identity_id=nu.identity_id",
                &[&old_id, &tenant, &user, &new_id],
            )
            .await?
            .is_some();
        if !replaces {
            return Ok(());
        }
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                current.mutation_context("user.tenant.session_replaced"),
            )
            .await?;
        let old_session = old_id.clone();
        let new_session = new_id.clone();
        let replaced = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql.query("DELETE FROM sessions s USING sessions n,users nu,users ou WHERE s.id=$1 AND s.tenant_id=$2 AND s.user_id=$3 AND s.impersonator_id IS NULL AND n.id=$4 AND n.tenant_id<>s.tenant_id AND nu.tenant_id=n.tenant_id AND nu.id=n.user_id AND ou.tenant_id=s.tenant_id AND ou.id=s.user_id AND ou.identity_id=nu.identity_id RETURNING nu.tenant_id,nu.id,nu.identity_id,(s.authentication_authority='portable' AND n.authentication_authority='portable' AND n.impersonator_id IS NULL AND n.ended_reason IS NULL)", &[&old_id,&tenant,&user,&new_id]).await?;
                    let info = rows.first().map(|row| (row.get::<_, i64>(0), row.get::<_, i64>(1), row.get::<_, i64>(2), row.get::<_, bool>(3)));
                    let changes = rows.iter().map(|row| Change { kind: "user.tenant_session".into(), id: user, old: json!({"tenant_id":tenant}), new: json!({"tenant_id":row.get::<_, i64>(0)}) }).collect::<Vec<_>>();
                    Ok((info, changes))
                })
            })
            .await?;
        if let Some((target_tenant, target_user, identity, true)) = replaced {
            if let Some(hook) = self.tenant_switch.get() {
                hook.rotate(
                    &mut tx,
                    RotatedTenantSession {
                        identity,
                        old_session_id: &old_session,
                        new_session_id: &new_session,
                        from_tenant: tenant,
                        from_user: user,
                        target_tenant,
                        target_user,
                    },
                )
                .await?;
            }
        }
        tx.commit().await?;
        if replaced.is_some() {
            self.sessions.announce_tenant_switch(tenant, old);
        }
        Ok(())
    }
}

/// Why an AI connection could not move into another membership. The words
/// go to the agent, which tells its person.
#[derive(Debug, thiserror::Error)]
pub enum AgentEntryRefusal {
    #[error("That tenant is not one of your person's memberships.")]
    Unavailable,
    /// The holder's browser sign-in does not admit the target (it came from
    /// another tenant's company sign-in, or the target accepts only its own).
    #[error("Sign in to that tenant in the browser first: its sign-in policy does not accept the browser sign-in this AI connection belongs to.")]
    BrowserSignIn,
    #[error("That tenant needs a second factor your person has not set up. Ask its administrator for help.")]
    EntryPolicy,
    #[error(transparent)]
    Other(#[from] Error),
}

/// The live staff membership of `tenant` that shares `current`'s portable
/// identity, if any.
async fn member_of(
    sql: &(impl GenericClient + Sync),
    current: &Scope,
    tenant: i64,
) -> bilibi_database::Result<Option<i64>> {
    Ok(sql
        .query_opt(
            "SELECT other.id FROM users current JOIN users other ON other.identity_id=current.identity_id JOIN tenants t ON t.id=other.tenant_id JOIN user_identities i ON i.id=current.identity_id WHERE current.tenant_id=$1 AND current.id=$2 AND other.tenant_id=$3 AND current.kind='staff' AND other.kind='staff' AND current.status='active' AND current.deleted_at IS NULL AND other.status='active' AND other.deleted_at IS NULL AND t.status='active' AND t.deleted_at IS NULL AND i.status='active' AND i.deleted_at IS NULL",
            &[&current.tenant(), &current.user(), &tenant],
        )
        .await?
        .map(|row| row.get(0)))
}

impl UserService {
    /// The other membership an AI connection may work in, checked as the
    /// browser's tenant switcher checks it: a live staff membership of the
    /// same identity in an active tenant, whose company sign-in policy and
    /// the holder session's sign-in `authority` admit it. Returns that
    /// membership's fresh scope; the caller seals the agent facet on it and
    /// asks [`Self::require_agent_entry_factor`] next.
    pub async fn agent_tenant_entry(
        &self,
        sql: &(impl GenericClient + Sync),
        current: &Scope,
        authority: bilibi_session::AuthenticationAuthority,
        target: i64,
    ) -> std::result::Result<Scope, AgentEntryRefusal> {
        if current.impersonator().is_some() || current.agent().is_none() || target <= 0 {
            return Err(AgentEntryRefusal::Unavailable);
        }
        let user = member_of(sql, current, target)
            .await?
            .ok_or(AgentEntryRefusal::Unavailable)?;
        let scope = self
            .authentication
            .authenticate(sql, target, user, String::new())
            .await
            .map_err(|_| AgentEntryRefusal::Unavailable)?;
        if !self.password_sso_allowed(sql, &scope).await? || !authority.admits_tenant(target) {
            return Err(AgentEntryRefusal::BrowserSignIn);
        }
        // The policy above is decided on the person's own desk; the scope the
        // connection works in then carries no company sign-in of that tenant.
        self.authentication
            .authenticate_connection(sql, target, user, None, None)
            .await
            .map_err(|_| AgentEntryRefusal::Unavailable)
    }

    /// The target tenant's sign-in second-factor policy for an AI entering
    /// it: when the policy asks, the agent request must carry the person's
    /// current code as `step_up_code` on `entering` (the target scope with
    /// the agent facet). A holder with no factor enrolled is refused.
    pub async fn require_agent_entry_factor(
        &self,
        entering: &Scope,
    ) -> std::result::Result<(), AgentEntryRefusal> {
        if !self.step_up.required(entering, SIGN_IN).await? {
            return Ok(());
        }
        if self.step_up.enrolled_methods(entering).await?.is_empty() {
            return Err(AgentEntryRefusal::EntryPolicy);
        }
        self.step_up
            .require(entering, SIGN_IN, "AI tenant entry")
            .await
            .map_err(AgentEntryRefusal::Other)
    }

    /// The per-request proof of an AI connection's acting membership: the
    /// account `user` of `tenant` still shares `own`'s identity and is a live
    /// staff member of an active tenant. Returns its fresh scope.
    pub async fn acting_scope(
        &self,
        sql: &(impl GenericClient + Sync),
        own: &Scope,
        tenant: i64,
        user: i64,
    ) -> bilibi_database::Result<Scope> {
        if own.impersonator().is_some() || member_of(sql, own, tenant).await? != Some(user) {
            return Err(Error::Unauthorized);
        }
        self.authentication
            .authenticate_connection(sql, tenant, user, None, None)
            .await
    }

    /// Audits an AI connection entering another membership, attributed to
    /// that membership with the agent facet, as the browser switch is.
    pub async fn record_agent_tenant_switch(
        &self,
        sql: &(impl GenericClient + Sync),
        entered: &Scope,
        from: i64,
    ) -> bilibi_database::Result<()> {
        record_action(
            sql,
            &Attribution::from_scope(entered),
            None,
            "user.tenant.switched",
            json!({
                "semantic": true,
                "source": "TenantContext",
                "summary": "Moved an AI connection into another tenant membership",
                "surface": "agent.tenant",
                "context": {"from": from, "to": entered.tenant()},
                "result": "succeeded"
            }),
            false,
        )
        .await?;
        Ok(())
    }

    /// Resolves the active portable staff identity ID for `(tenant, user)`, if
    /// both the membership, tenant, and installation-wide identity are active.
    pub async fn portable_identity_of(
        &self,
        sql: &(impl GenericClient + Sync),
        tenant: i64,
        user: i64,
    ) -> bilibi_database::Result<Option<i64>> {
        if tenant <= 0 || user <= 0 {
            return Ok(None);
        }
        Ok(sql
            .query_opt(
                "SELECT i.id FROM users u JOIN user_identities i ON i.id=u.identity_id JOIN tenants t ON t.id=u.tenant_id WHERE u.tenant_id=$1 AND u.id=$2 AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL AND i.kind='staff' AND i.status='active' AND i.deleted_at IS NULL AND t.status='active' AND t.deleted_at IS NULL",
                &[&tenant, &user],
            )
            .await?
            .map(|row| row.get(0)))
    }

    /// Whether `(tenant, user)` is currently an active staff membership of the
    /// active portable `identity`.
    pub async fn holds_portable_identity(
        &self,
        sql: &(impl GenericClient + Sync),
        tenant: i64,
        user: i64,
        identity: i64,
    ) -> bilibi_database::Result<bool> {
        if identity <= 0 {
            return Ok(false);
        }
        Ok(self.portable_identity_of(sql, tenant, user).await? == Some(identity))
    }

    /// Whether a portable sign-in can read personal settings from this same
    /// staff identity's source membership without using company sign-in.
    pub async fn portable_settings_membership(
        &self,
        sql: &(impl GenericClient + Sync),
        identity: i64,
        tenant: i64,
        user: i64,
    ) -> bilibi_database::Result<bool> {
        if !self
            .holds_portable_identity(sql, tenant, user, identity)
            .await?
        {
            return Ok(false);
        }
        let Ok(source) = self
            .authentication
            .authenticate(sql, tenant, user, String::new())
            .await
        else {
            return Ok(false);
        };
        self.password_sso_allowed(sql, &source).await
    }

    /// All active `(tenant_id, user_id)` staff memberships of `identity` in
    /// active tenants, ordered with the most recently chosen tenant first.
    pub async fn identity_memberships(
        &self,
        sql: &(impl GenericClient + Sync),
        identity: i64,
    ) -> bilibi_database::Result<Vec<(i64, i64)>> {
        if identity <= 0 {
            return Ok(Vec::new());
        }
        Ok(sql
            .query(
                "SELECT u.tenant_id,u.id FROM users u JOIN user_identities i ON i.id=u.identity_id JOIN tenants t ON t.id=u.tenant_id WHERE u.identity_id=$1 AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL AND i.kind='staff' AND i.status='active' AND i.deleted_at IS NULL AND t.status='active' AND t.deleted_at IS NULL ORDER BY (u.tenant_id=i.last_tenant_id) DESC NULLS LAST,u.tenant_id,u.id",
                &[&identity],
            )
            .await?
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    }
}
