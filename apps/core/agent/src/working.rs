//! Where an AI connection works: another membership of its person's portable
//! identity (`core.agent.tenant.switch`) and a company there
//! (`core.agent.company.switch`), the agent's own top-bar switchers.
//!
//! The connection, its tokens and the browser session holding its switch
//! stay where they were approved: the holder check is unchanged, and turning
//! the connection off or revoking it in the browser still ends every request.
//! Only the scope a request works in moves. Core User proves the acting
//! membership again on every request; when it no longer holds, the
//! connection returns to its own membership and the request is refused.
use crate::{
    change, AgentAccess, AgentClaims, Connection, GrantLock, OAuthError, CONNECTION_COLUMNS,
};
use bilibi_agent_api::{
    Channels, Definitions, Error as ContractError, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::Db;
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{Channel, Scope};
use bilibi_user::AgentEntryRefusal;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use tokio_postgres::{GenericClient, Transaction};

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

impl AgentAccess {
    /// The scope a request of `connection` works in: its own membership's
    /// `own` scope, or the acting membership Core User proves again, then
    /// the chosen company while the account still works there (else its
    /// remembered or first desk, as a browser session falls back).
    pub(crate) async fn working(
        &self,
        tx: &Transaction<'_>,
        connection: &Connection,
        own: Scope,
    ) -> std::result::Result<Scope, OAuthError> {
        let mut scope = match connection.acting {
            Some((tenant, user)) => {
                let admitted = match connection.enabled_session.as_deref() {
                    Some(session) => self
                        .sessions
                        .authority_of(tx, connection.tenant, connection.user, session)
                        .await?
                        .is_some_and(|authority| authority.admits_tenant(tenant)),
                    None => false,
                };
                if !admitted {
                    return Err(OAuthError::TenantUnavailable);
                }
                match self.users.acting_scope(tx, &own, tenant, user).await {
                    Ok(scope) => scope,
                    Err(
                        Error::Unauthorized | Error::Forbidden | Error::NotFound | Error::Invalid,
                    ) => return Err(OAuthError::TenantUnavailable),
                    Err(error) => return Err(error.into()),
                }
            }
            None => own,
        };
        if let Some(company) = connection.acting_company {
            let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
            match self
                .authentication
                .reprove_work_company(tx, &scope, company)
                .await
            {
                Ok(chosen) => scope = chosen,
                Err(Error::Unauthorized | Error::Forbidden | Error::NotFound | Error::Invalid) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(scope)
    }

    /// Returns a connection whose acting membership no longer holds to its
    /// own membership, audited as the agent of its own account.
    pub(crate) async fn return_home(
        &self,
        db: &mut Db,
        claims: &AgentClaims,
    ) -> std::result::Result<(), OAuthError> {
        let client = db.get_mut().await?;
        let connection = self
            .own_connection(&**client, claims, GrantLock::None)
            .await?;
        let mut tx = self
            .mutations
            .begin(
                client,
                connection.agent_context("agent.connection.tenant_returned"),
            )
            .await?;
        let (id, tenant, user) = (connection.id, connection.tenant, connection.user);
        let Some(row) = tx
            .sql()
            .query_opt(
                "SELECT acting_tenant_id,save_without_asking,save_without_asking_until::text FROM core_agent_connections WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND acting_tenant_id IS NOT NULL FOR UPDATE",
                &[&id, &tenant, &user],
            )
            .await?
        else {
            tx.rollback().await?;
            return Ok(());
        };
        let from: i64 = row.get(0);
        let had_auto_save: bool = row.get(1);
        let old_until: Option<String> = row.get(2);
        let cancelled = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "UPDATE core_agent_connections SET acting_tenant_id=NULL,acting_user_id=NULL,acting_company_id=NULL,previous_tenant_id=NULL,previous_user_id=NULL,previous_company_id=NULL,save_without_asking=false,save_without_asking_until=NULL,switched_at=NULL WHERE id=$1",
                        &[&id],
                    )
                    .await?;
                    let cancelled = crate::confirmations::cancel_pending_in(sql, &[id]).await?;
                    let mut old = json!({"acting_tenant_id": from});
                    let mut new = json!({"acting_tenant_id": null, "reason": "tenant_unavailable"});
                    if had_auto_save || old_until.is_some() {
                        old["save_without_asking"] = json!(had_auto_save);
                        old["save_without_asking_until"] = json!(old_until);
                        new["save_without_asking"] = json!(false);
                        new["save_without_asking_until"] = json!(null);
                    }
                    Ok((cancelled, vec![change("agent_connection", id, old, new)]))
                })
            })
            .await?;
        tx.commit().await?;
        self.notify_confirmations(cancelled);
        if let Some(session) = connection.enabled_session.as_deref() {
            let _ = self
                .reviews
                .cancel_connection_session(
                    db,
                    id,
                    session,
                    None,
                    "The AI connection returned to its own tenant.",
                )
                .await;
        }
        self.connections_changed_for(tenant, user);
        Ok(())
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
        let session = connection
            .enabled_session
            .as_deref()
            .ok_or(Error::Unauthorized)?;
        let authority = self
            .sessions
            .authority_of(sql, connection.tenant, connection.user, session)
            .await?
            .ok_or(Error::Unauthorized)?;
        Ok(Some(
            self.users
                .agent_tenant_entry(sql, scope, authority, target)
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
    fn disables_save_without_asking(&self) -> bool {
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
            let name = tenant_name(sql, target).await?;
            let from = tenant_name(sql, scope.tenant()).await?;
            let (who, effects) = match &entering {
                Some(entering) => (
                    format!("{} ({})", entering.user_name, entering.email),
                    vec![
                        "Every later request of this AI connection reads and writes in this tenant, with that membership's permissions.",
                        "The connection stays switched on by the same browser sign-in; switching it off or revoking it in the browser still stops it.",
                        "Save without asking me is turned off when switching tenants; turn it on again in the new tenant if needed.",
                    ],
                ),
                None => (
                    format!("{} ({})", scope.user_name, scope.email),
                    vec![
                        "Every later request of this AI connection works in its own tenant again.",
                        "Save without asking me is turned off when switching tenants; turn it on again in this tenant if needed.",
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
            let acting = match entering {
                Some(entering) => {
                    let agent = scope.agent().ok_or(Error::Forbidden)?;
                    let mut entering = entering.for_agent(
                        connection.id,
                        connection.enabled_session.as_deref(),
                        agent.trace().to_owned(),
                        agent.self_report().cloned(),
                    );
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
                    Some((entering.tenant(), entering.user()))
                }
                None => None,
            };
            let (id, from) = (connection.id, scope.tenant());
            let cancelled = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let prior = sql
                            .query_one(
                                "SELECT save_without_asking,save_without_asking_until::text FROM core_agent_connections WHERE id=$1",
                                &[&id],
                            )
                            .await?;
                        let had_auto_save: bool = prior.get(0);
                        let old_until: Option<String> = prior.get(1);
                        sql.execute(
                            "UPDATE core_agent_connections SET previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_tenant_id=$2,acting_user_id=$3,acting_company_id=NULL,save_without_asking=false,save_without_asking_until=NULL,switched_at=clock_timestamp() WHERE id=$1",
                            &[&id, &acting.map(|(tenant, _)| tenant), &acting.map(|(_, user)| user)],
                        )
                        .await?;
                        let cancelled = crate::confirmations::cancel_pending_in(sql, &[id]).await?;
                        let mut old = json!({"working_tenant_id": from});
                        let mut new = json!({"working_tenant_id": target, "acting_user_id": acting.map(|(_, user)| user)});
                        if had_auto_save || old_until.is_some() {
                            old["save_without_asking"] = json!(had_auto_save);
                            old["save_without_asking_until"] = json!(old_until);
                            new["save_without_asking"] = json!(false);
                            new["save_without_asking_until"] = json!(null);
                        }
                        Ok((cancelled, vec![change("agent_connection", id, old, new)]))
                    })
                })
                .await?;
            let (home_tenant, home_user) = (connection.tenant, connection.user);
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
                access.connections_changed_for(home_tenant, home_user);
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
                "save_without_asking": false,
                "summary": format!("This connection now works in “{name}”. Your next request runs there. Save without asking me is turned off when switching tenants; turn it on again in “{name}” if needed.")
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
            let (home_tenant, home_user) = (connection.tenant, connection.user);
            tx.after_commit(move || access.connections_changed_for(home_tenant, home_user));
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
    json!({"type":"object","required":["tenant_id"],"properties":{"tenant_id":{"type":"integer","minimum":1,"description":"A tenant from core.agent.tenant.list. The connection's own tenant (own true) switches back. If that tenant later stops being available, a request answers tenant_unavailable and the connection is back in its own tenant."}}})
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
        Operation { key:SWITCH_TENANT,title:"Switch the tenant this AI works in",summary:"Move this AI connection into another tenant your person belongs to (core.agent.tenant.list). Plan and commit only, never a review_entries card. If step_up_required returns confirm_url, ask the person to confirm there, wait with core.agent.confirm.status and retry. Switching tenants turns Save without asking me off; own tenant_id moves back. If refused for sign-in, sign in to that tenant in the browser first.",keywords:&["tenant","switch","workspace","membership","change","enter","move"],capability:SIGNED_IN,input:tenant_schema,output:switch_output,handler:Handler::SafeWrite(&SwitchTenant),channels:AGENT_ONLY,step_up:&[bilibi_user::SIGN_IN] },
        Operation { key:SWITCH_COMPANY,title:"Switch the company this AI works in",summary:"Choose the company of the current tenant this AI connection works in, as the top-bar company switcher does in the browser. Plan and commit only, never a review_entries card.",keywords:&["company","switch","desk","workplace","current","change"],capability:SIGNED_IN,input:company_schema,output:switch_output,handler:Handler::SafeWrite(&SwitchCompany),channels:AGENT_ONLY,step_up:&[] },
    ],
        guides: &[],
}) }
