//! Where an AI connection works: another membership of its person's portable
//! identity (`core.agent.tenant.switch`) and a company there
//! (`core.agent.company.switch`), the agent's own top-bar switchers.
//!
//! The connection, its tokens and the browser session holding its switch
//! stay where they were approved: the holder check is unchanged, and turning
//! the connection off or revoking it in the browser still ends every request.
//! Only the scope a request works in moves. Core User proves the acting
//! membership again on every request; when it no longer holds, the
//! request is refused without changing the connection.
use crate::{change, AgentAccess, Connection, OAuthError, CONNECTION_COLUMNS};
use bilibi_agent_api::{
    Channels, Definitions, Error as ContractError, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_session::AuthenticationAuthority;
use bilibi_tenancy::{Channel, Scope};
use bilibi_user::AgentEntryRefusal;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use tokio_postgres::GenericClient;

pub const TENANTS: &str = "core.agent.tenant.list";
pub const SWITCH_TENANT: &str = "core.agent.tenant.switch";
pub const SWITCH_COMPANY: &str = "core.agent.company.switch";
/// The client of a company identity provider's connection, whose workplace
/// is the one it was approved for (`src/provider.rs`).
const PROVIDER_CLIENT: &str = "company-provider";
const AGENT_ONLY: Channels = Channels::Only {
    channels: &[Channel::Api, Channel::Mcp],
    reason: "It moves the AI connection that calls it; a browser switches from the top bar.",
};

static ACCESS: OnceLock<Arc<AgentAccess>> = OnceLock::new();
pub(crate) fn bind(access: Arc<AgentAccess>) -> bilibi_module_registry::Result<()> {
    ACCESS.set(access).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate agent working binding".into())
    })
}
fn access() -> bilibi_agent_api::Result<&'static AgentAccess> {
    ACCESS.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}

fn field(name: &str, message: impl Into<String>) -> ContractError {
    ContractError::InvalidInput(BTreeMap::from([(name.into(), vec![message.into()])]))
}
fn entry_refusal(refusal: AgentEntryRefusal) -> ContractError {
    match refusal {
        AgentEntryRefusal::Other(error) => error.into(),
        other => field("tenant_id", other.to_string()),
    }
}
async fn tenant_name(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
) -> bilibi_agent_api::Result<String> {
    Ok(sql
        .query_opt("SELECT name FROM tenants WHERE id=$1", &[&tenant])
        .await
        .map_err(Error::from)?
        .ok_or(Error::NotFound)?
        .get(0))
}

pub(crate) struct WorkingTarget<'a> {
    pub connection_id: i64,
    pub tenant: i64,
    pub user: i64,
    pub enabled_session: Option<&'a str>,
    pub acting: Option<(i64, i64)>,
    pub acting_company: Option<i64>,
    pub identity: Option<i64>,
}

impl AgentAccess {
    /// The connection's own authenticated scope (its account's default desk or
    /// its company identity provider's exact workplace), never inheriting a
    /// caller's selected company.
    pub(crate) async fn connection_own_scope(
        &self,
        client: &(impl GenericClient + Sync),
        connection_id: i64,
        tenant: i64,
        user: i64,
    ) -> std::result::Result<Scope, OAuthError> {
        let link: Option<i64> = GenericClient::query_opt(
            client,
            "SELECT COALESCE(provider_link,sign_in_link_id) FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3",
            &[&connection_id, &tenant, &user],
        )
        .await
        .map_err(Error::from)?
        .and_then(|row| row.get(0));
        let mut scope = self
            .authentication
            .authenticate_connection(client, tenant, user, None, link)
            .await
            .map_err(crate::refused)?;
        if let Some(company) = crate::prove_provider(&self.users, client, &scope, connection_id)
            .await
            .map_err(crate::refused)?
        {
            scope = self
                .authentication
                .reprove_work_company(client, &scope, company)
                .await
                .map_err(crate::refused)?;
        }
        Ok(scope)
    }

    async fn apply_acting_company(
        &self,
        client: &(impl GenericClient + Sync),
        scope: Scope,
        acting_company: Option<i64>,
    ) -> std::result::Result<Scope, OAuthError> {
        let Some(company) = acting_company else {
            return Ok(scope);
        };
        let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
        match self
            .authentication
            .reprove_work_company(client, &scope, company)
            .await
        {
            Ok(chosen) => Ok(chosen),
            Err(Error::Unauthorized | Error::Forbidden | Error::NotFound | Error::Invalid) => {
                Ok(scope)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn working_from(
        &self,
        client: &(impl GenericClient + Sync),
        target: &WorkingTarget<'_>,
        own: Scope,
    ) -> std::result::Result<Scope, OAuthError> {
        let scope = match target.acting {
            Some((tenant, user)) => {
                let admitted = match target.enabled_session {
                    Some(session) => crate::portable::holder_authority(
                        &self.sessions,
                        &self.users,
                        client,
                        target.tenant,
                        target.user,
                        target.identity,
                        session,
                    )
                    .await?
                    .is_some_and(|authority| authority.admits_tenant(tenant)),
                    None => false,
                };
                if !admitted {
                    return Err(OAuthError::TenantUnavailable);
                }
                match self.users.acting_scope(client, &own, tenant, user).await {
                    Ok(scope) => scope,
                    Err(
                        Error::Unauthorized | Error::Forbidden | Error::NotFound | Error::Invalid,
                    ) => return Err(OAuthError::TenantUnavailable),
                    Err(error) => return Err(error.into()),
                }
            }
            None => own,
        };
        self.apply_acting_company(client, scope, target.acting_company)
            .await
    }

    /// The scope a request of `connection` works in: its own membership's
    /// `own` scope, or the acting membership Core User proves again, then
    /// the chosen company while the account still works there (else its
    /// remembered or first desk, as a browser session falls back).
    pub(crate) async fn working(
        &self,
        client: &(impl GenericClient + Sync),
        connection: &Connection,
        own: Scope,
    ) -> std::result::Result<Scope, OAuthError> {
        let target = WorkingTarget {
            connection_id: connection.id,
            tenant: connection.tenant,
            user: connection.user,
            enabled_session: connection.enabled_session.as_deref(),
            acting: connection.acting,
            acting_company: connection.acting_company,
            identity: connection.identity,
        };
        self.working_from(client, &target, own).await
    }

    /// Resolves a connection's working scope from its own authenticated
    /// membership, provider pinning, acting membership, and acting company.
    pub(crate) async fn working_scope_for(
        &self,
        client: &(impl GenericClient + Sync),
        target: &WorkingTarget<'_>,
    ) -> std::result::Result<Scope, OAuthError> {
        let own = self
            .connection_own_scope(client, target.connection_id, target.tenant, target.user)
            .await?;
        self.working_from(client, target, own).await
    }

    pub(crate) async fn working_for_connection(
        &self,
        client: &(impl GenericClient + Sync),
        connection: &Connection,
    ) -> std::result::Result<Scope, OAuthError> {
        let own = self
            .connection_own_scope(client, connection.id, connection.tenant, connection.user)
            .await?;
        self.working(client, connection, own).await
    }

    /// The live connection of an agent scope, and whether the scope is the
    /// membership that connection works in now.
    async fn calling(
        &self,
        sql: &(impl GenericClient + Sync),
        scope: &Scope,
        lock: bool,
    ) -> bilibi_agent_api::Result<Connection> {
        let agent = scope.agent().ok_or(Error::Forbidden)?;
        if scope.impersonator().is_some() {
            return Err(Error::Forbidden.into());
        }
        let connection = sql
            .query_opt(
                &format!(
                    "SELECT {CONNECTION_COLUMNS} FROM core_agent_connections WHERE id=$1 AND revoked_at IS NULL{}",
                    if lock { " FOR UPDATE" } else { "" }
                ),
                &[&agent.connection()],
            )
            .await
            .map_err(Error::from)?
            .map(|row| Connection::from_row(&row))
            .ok_or(Error::Unauthorized)?;
        let working = connection
            .acting
            .unwrap_or((connection.tenant, connection.user));
        if working != (scope.tenant(), scope.user()) {
            return Err(Error::Unauthorized.into());
        }
        Ok(connection)
    }

    /// The membership `target` names for this connection: its own (`None`),
    /// or the other membership the browser switcher would admit.
    pub(crate) async fn entry(
        &self,
        sql: &(impl GenericClient + Sync),
        scope: &Scope,
        connection: &Connection,
        target: i64,
    ) -> bilibi_agent_api::Result<Option<Scope>> {
        if target == connection.tenant {
            return Ok(None);
        }
        if connection.client_id == PROVIDER_CLIENT {
            return Err(field(
                "tenant_id",
                "A company sign-in connection works only in the company it was approved for.",
            ));
        }
        if connection.identity.is_none() {
            return Err(field(
                "tenant_id",
                "A tenant-bound sign-in connection works only in the tenant it was approved for.",
            ));
        }
        let session = connection
            .enabled_session
            .as_deref()
            .ok_or(Error::Unauthorized)?;
        let authority = crate::portable::holder_authority(
            &self.sessions,
            &self.users,
            sql,
            connection.tenant,
            connection.user,
            connection.identity,
            session,
        )
        .await?
        .ok_or(Error::Unauthorized)?;
        if !authority.is_portable() {
            return Err(field(
                "tenant_id",
                "A tenant-bound sign-in connection works only in the tenant it was approved for.",
            ));
        }
        Ok(Some(
            self.users
                .agent_tenant_entry(sql, scope, AuthenticationAuthority::Portable, target)
                .await
                .map_err(entry_refusal)?,
        ))
    }
}

fn target(input: &Value) -> bilibi_agent_api::Result<i64> {
    Ok(input["tenant_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid)?)
}

struct Tenants;
impl ReadHandler for Tenants {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let sql = client.sql_client().await?;
            let connection = access.calling(sql, scope, false).await?;
            let choices = access.users.tenant_choices(sql, scope).await?;
            Ok(json!(choices
                .iter()
                .filter(|choice| connection.identity.is_some() || choice.id == scope.tenant())
                .map(|choice| json!({"id":choice.id,"name":choice.name,"current":choice.current,"own":choice.id==connection.tenant}))
                .collect::<Vec<_>>())
            .into())
        })
    }
}

struct SwitchTenant;
impl WriteHandler for SwitchTenant {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn reduces_agent_permission(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let target = target(input)?;
            let sql = client.sql_client().await?;
            let connection = access.calling(sql, scope, false).await?;
            if target == scope.tenant() {
                return Err(field(
                    "tenant_id",
                    "is the tenant this connection works in already",
                ));
            }
            let entering = access.entry(sql, scope, &connection, target).await?;
            if !crate::tenant_switch::is_enabled(sql, &access.settings, target).await? {
                return Err(ContractError::TenantOff);
            }
            let name = tenant_name(sql, target).await?;
            let from = tenant_name(sql, scope.tenant()).await?;
            let (who, effects) = match &entering {
                Some(entering) => (
                    format!("{} ({})", entering.user_name, entering.email),
                    vec![
                        "Every later request of this AI connection reads and writes in this tenant, with that membership's permissions.",
                        "The connection stays switched on by the same browser sign-in; switching it off or revoking it in the browser still stops it.",
                        "The connection keeps its permission level, subject to the destination tenant’s role limits.",
                    ],
                ),
                None => (
                    format!("{} ({})", scope.user_name, scope.email),
                    vec![
                        "Every later request of this AI connection works in its own tenant again.",
                        "The connection keeps its permission level, subject to the destination tenant’s role limits.",
                    ],
                ),
            };
            Ok(json!({"summary":format!("Work in tenant “{name}” as {who}"),"tenant":{"id":target,"name":name},"from":{"id":scope.tenant(),"name":from},"effects":effects}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let target = target(input)?;
            let connection = access.calling(tx.sql(), scope, true).await?;
            if target == scope.tenant() {
                return Err(field(
                    "tenant_id",
                    "is the tenant this connection works in already",
                ));
            }
            let entering = access.entry(tx.sql(), scope, &connection, target).await?;
            if !crate::tenant_switch::is_enabled(tx.sql(), &access.settings, target).await? {
                return Err(ContractError::TenantOff);
            }
            let returning_home = entering.is_none();
            let entering = match entering {
                Some(entering) => entering,
                None => {
                    access
                        .users
                        .acting_scope(tx.sql(), scope, connection.tenant, connection.user)
                        .await?
                }
            };
            let (acting, permission) = {
                let agent = scope.agent().ok_or(Error::Forbidden)?;
                let mut entering = entering
                    .for_agent(
                        connection.id,
                        connection.enabled_session.as_deref(),
                        agent.trace().to_owned(),
                        agent.self_report().cloned(),
                    )
                    .with_agent_handle(connection.handle.clone())
                    .with_agent_permission(agent.permission());
                if let Some(code) = scope.step_up_code() {
                    entering = entering.presenting_step_up(code.expose());
                }
                access
                    .users
                    .require_agent_entry_factor(&entering)
                    .await
                    .map_err(entry_refusal)?;
                access
                    .users
                    .record_agent_tenant_switch(tx.sql(), &entering, scope.tenant())
                    .await?;
                let cap =
                    crate::role_caps::effective_cap(tx.sql(), &access.settings, &entering).await?;
                let acting = if returning_home {
                    None
                } else {
                    Some((entering.tenant(), entering.user()))
                };
                (acting, connection.permission.min(cap))
            };
            let (id, from) = (connection.id, scope.tenant());
            let cancelled = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        sql.execute(
                            "UPDATE core_agent_connections SET previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_tenant_id=$2,acting_user_id=$3,acting_company_id=NULL,switched_at=clock_timestamp() WHERE id=$1",
                            &[&id, &acting.map(|(tenant, _)| tenant), &acting.map(|(_, user)| user)],
                        )
                        .await?;
                        let cancelled = crate::confirmations::cancel_pending_in(sql, &[id]).await?;
                        let (_, chat_changes) = crate::chat_shutoff::fail_queued_for_connections_in(
                            sql,
                            &[id],
                            Some(from),
                            crate::chat::REASON_TENANT_MOVED,
                        )
                        .await?;
                        let old = json!({"working_tenant_id": from});
                        let new = json!({"working_tenant_id": target, "acting_user_id": acting.map(|(_, user)| user)});
                        let mut changes = vec![change("agent_connection", id, old, new)];
                        changes.extend(chat_changes);
                        Ok((cancelled, changes))
                    })
                })
                .await?;
            let (home_tenant, home_user) = (connection.tenant, connection.user);
            let recipients = access
                .connection_owner_recipients(tx.sql(), home_tenant, home_user, connection.identity)
                .await?;
            let switched: std::time::SystemTime = tx
                .sql()
                .query_one("SELECT clock_timestamp()", &[])
                .await
                .map_err(Error::from)?
                .get(0);
            let holder = connection.enabled_session.clone();
            let reviews = access.reviews.clone();
            let background = access.background.clone();
            tx.after_commit(move || {
                access.notify_confirmations(cancelled);
                access.notify_recipients(recipients);
                if let Some(session) = holder {
                    background.spawn(
                        "ending the moved connection's reviews",
                        move |db| async move {
                            let _ = reviews
                                .cancel_connection_session(
                                    &db,
                                    id,
                                    &session,
                                    Some(switched),
                                    "The AI connection moved to another tenant.",
                                )
                                .await;
                        },
                    );
                }
            });
            let name = tenant_name(tx.sql(), target).await?;
            Ok(json!({
                "tenant": {"id": target, "name": name},
                "permission": permission.code(),
                "permission_label": permission.label(),
                "summary": format!("This connection now works in “{name}” with {}.", permission.label())
            })
            .into())
        })
    }
}

fn company(input: &Value) -> bilibi_agent_api::Result<OrganisationId> {
    input["company_id"]
        .as_i64()
        .and_then(|id| OrganisationId::new(id).ok())
        .ok_or(Error::Invalid.into())
}

/// The company's name when this account works there now.
async fn work_company(
    sql: &(impl GenericClient + bilibi_tenancy::ProofClient),
    scope: &Scope,
    company: OrganisationId,
) -> bilibi_agent_api::Result<String> {
    if !bilibi_tenancy::satisfies_sign_in(sql, scope, company).await? {
        return Err(field(
            "company_id",
            "requires its own sign-in. Ask the person to sign in to Bilibi through that company, then connect this app again.",
        ));
    }
    if !bilibi_tenancy::reaches_work_company(sql, scope, company).await? {
        return Err(field(
            "company_id",
            "is not a company you work in. Read core.agent.tenant.list or your desks first.",
        ));
    }
    Ok(GenericClient::query_opt(
        sql,
        "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
        &[&scope.tenant(), &company.get()],
    )
    .await
    .map_err(Error::from)?
    .ok_or(Error::NotFound)?
    .get(0))
}

struct SwitchCompany;
impl WriteHandler for SwitchCompany {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn reduces_agent_permission(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let company = company(input)?;
            let sql = client.sql_client().await?;
            let connection = access.calling(sql, scope, false).await?;
            if connection.client_id == PROVIDER_CLIENT {
                return Err(field(
                    "company_id",
                    "A company sign-in connection works only in the company it was approved for.",
                ));
            }
            let name = work_company(sql, scope, company).await?;
            Ok(json!({"summary":format!("Work in company “{name}”"),"company":{"id":company.get(),"name":name},"from":scope.current_company().map(OrganisationId::get),"effects":["Every later request of this AI connection works in this company until it switches again or changes tenant."]}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let company = company(input)?;
            let connection = access.calling(tx.sql(), scope, true).await?;
            if connection.client_id == PROVIDER_CLIENT {
                return Err(field(
                    "company_id",
                    "A company sign-in connection works only in the company it was approved for.",
                ));
            }
            let name = work_company(tx.sql(), scope, company).await?;
            let before = scope.current_company().map(OrganisationId::get);
            let (id, to) = (connection.id, company.get());
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE core_agent_connections SET previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_company_id=$2,switched_at=clock_timestamp() WHERE id=$1",
                        &[&id, &to],
                    )
                    .await?;
                    Ok((
                        (),
                        vec![change(
                            "agent_connection",
                            id,
                            json!({"company_id": before}),
                            json!({"company_id": to}),
                        )],
                    ))
                })
            })
            .await?;
            let pending_confirmations: Vec<String> = tx
                .sql()
                .query(
                    "SELECT id FROM core_agent_confirmations WHERE connection_id=$1 AND kind='permission' AND status='pending'",
                    &[&id],
                )
                .await
                .map_err(Error::from)?
                .into_iter()
                .map(|row| row.get(0))
                .collect();
            let (home_tenant, home_user) = (connection.tenant, connection.user);
            let recipients = access
                .connection_owner_recipients(tx.sql(), home_tenant, home_user, connection.identity)
                .await?;
            tx.after_commit(move || {
                access.notify_confirmations(pending_confirmations);
                access.notify_recipients(recipients);
            });
            record_action(
                tx.sql(),
                &Attribution::from_scope(scope),
                None,
                "user.company.switched",
                json!({
                    "semantic": true,
                    "source": "CompanyContext",
                    "summary": "Switched the AI connection's current company",
                    "surface": "agent.company",
                    "subject": {"name": "company", "id": to, "label": format!("Company#{to}")},
                    "context": {"from": before, "to": to},
                    "result": "succeeded",
                }),
                false,
            )
            .await?;
            Ok(json!({"company":{"id":to,"name":name},"summary":format!("This connection now works in company “{name}”.")}).into())
        })
    }
}

fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn tenant_schema() -> Value {
    json!({"type":"object","required":["tenant_id"],"properties":{"tenant_id":{"type":"integer","minimum":1,"description":"A tenant from core.agent.tenant.list. The connection's own tenant (own true) switches back. If that tenant later stops being available, requests answer tenant_unavailable until access returns."}}})
}
fn company_schema() -> Value {
    json!({"type":"object","required":["company_id"],"properties":{"company_id":{"type":"integer","minimum":1,"description":"A company of the current tenant that your person has a desk in."}}})
}
fn tenants_output() -> Value {
    json!({"type":"array","items":{"type":"object","description":"One tenant your person belongs to: id, name, current (this connection works there now) and own (the tenant the connection was approved in)."}})
}
fn switch_output() -> Value {
    json!({"type":"object","x-plan-only":true,"description":"Review: summary, the tenant or company, where the connection works now and what changes. Commit: the tenant or company the connection works in from the next request. Never opened in a review card: use plan and commit."})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/agent.working",Provenance { module:"core/agent",source:file!(),line:line!() },&Definitions {
    operations:&[
        Operation { key:TENANTS,title:"List the tenants you can work in",summary:"The tenants your person belongs to, which one this AI connection works in now, and which one it was approved in.",keywords:&["tenant","switch","workspace","membership","customer","current"],capability:SIGNED_IN,input:empty_schema,output:tenants_output,handler:Handler::Read(&Tenants),channels:AGENT_ONLY,step_up:&[] },
        Operation { key:SWITCH_TENANT,title:"Switch the tenant this AI works in",summary:"Move this AI connection into another tenant your person belongs to (core.agent.tenant.list). Plan and commit only, never a review_entries card. If step_up_required returns confirm_url, ask the person to confirm there, wait with core.agent.confirm.status and retry. Keeps the connection level, capped by the destination role. Use own tenant_id to return. The target tenant's sign-in 2FA policy applies at every permission level. If refused for sign-in, sign in to that tenant in the browser first.",keywords:&["tenant","switch","workspace","membership","change","enter","move"],capability:SIGNED_IN,input:tenant_schema,output:switch_output,handler:Handler::SafeWrite(&SwitchTenant),channels:AGENT_ONLY,step_up:&[bilibi_user::SIGN_IN] },
        Operation { key:SWITCH_COMPANY,title:"Switch the company this AI works in",summary:"Choose the company of the current tenant this AI connection works in, as the top-bar company switcher does in the browser. Plan and commit only, never a review_entries card.",keywords:&["company","switch","desk","workplace","current","change"],capability:SIGNED_IN,input:company_schema,output:switch_output,handler:Handler::SafeWrite(&SwitchCompany),channels:AGENT_ONLY,step_up:&[] },
    ],
        guides: &[],
}) }
