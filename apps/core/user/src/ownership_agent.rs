//! Reviewed installation ownership transfer shared by Settings and AI Connect.
use crate::{ownership, OwnershipError, UserService, OFFER_MINUTES};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();
pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate ownership operation binding".into(),
        )
    })
}
fn users() -> bilibi_agent_api::Result<&'static Arc<UserService>> {
    USERS.get().ok_or_else(|| Error::Internal.into())
}
fn positive(input: &Value, field: &str) -> bilibi_agent_api::Result<i64> {
    input[field]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid(field, "must be a positive id"))
}
fn ownership_error(error: OwnershipError) -> bilibi_agent_api::Error {
    match error {
        OwnershipError::Target => bilibi_agent_api::invalid("user_id", error.to_string()),
        OwnershipError::Unavailable | OwnershipError::Expired => {
            bilibi_agent_api::invalid("offer_id", error.to_string())
        }
        OwnershipError::Access(error) => error.into(),
        other => Error::Refused(other.to_string()).into(),
    }
}

async fn state_on(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> bilibi_agent_api::Result<Value> {
    let is_owner = match bilibi_tenancy::prove_owner(client, scope).await {
        Ok(_) => true,
        Err(Error::Forbidden) => false,
        Err(error) => return Err(error.into()),
    };
    let offer = client.query_opt(
        "SELECT x.id,x.from_user_id,f.name,x.to_user_id,t.name,x.expires_at FROM user_ownership_transfers x JOIN users f ON f.tenant_id=x.tenant_id AND f.id=x.from_user_id JOIN users t ON t.tenant_id=x.tenant_id AND t.id=x.to_user_id WHERE x.tenant_id=$1 AND x.status='pending' AND x.expires_at>clock_timestamp() AND (x.from_user_id=$2 OR x.to_user_id=$2) ORDER BY x.id DESC LIMIT 1",
        &[&scope.tenant(),&scope.user()],
    ).await.map_err(Error::from)?.map(|row| json!({"id":row.get::<_,i64>(0),"from_user_id":row.get::<_,i64>(1),"from_name":row.get::<_,String>(2),"to_user_id":row.get::<_,i64>(3),"to_name":row.get::<_,String>(4),"expires_at":row.get::<_,std::time::SystemTime>(5)}));
    Ok(json!({"is_owner":is_owner,"offer":offer}))
}

struct Read;
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move { Ok(state_on(client.sql_client().await?, scope).await?.into()) })
    }
}

enum Write {
    Start,
    Accept,
}
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let sql = client.sql_client().await?;
            match self {
                Self::Start => {
                    bilibi_tenancy::prove_owner(sql, scope).await?;
                    let target = positive(input, "user_id")?;
                    let tx = client.transaction().ok_or(Error::Internal)?;
                    if target == scope.user()
                        || ownership::active_staff(tx, scope.tenant(), target)
                            .await?
                            .is_none()
                    {
                        return Err(bilibi_agent_api::invalid(
                            "user_id",
                            "choose another active staff account in the operator tenant",
                        ));
                    }
                    let pending: bool = sql.query_one("SELECT EXISTS(SELECT 1 FROM user_ownership_transfers WHERE tenant_id=$1 AND status='pending' AND expires_at>clock_timestamp())", &[&scope.tenant()]).await.map_err(Error::from)?.get(0);
                    if pending {
                        return Err(Error::Refused(
                            "Another ownership offer is still waiting".into(),
                        )
                        .into());
                    }
                    Ok(json!({"summary":format!("Offer installation ownership to user {target}"),"user_id":target,"expires_in_minutes":OFFER_MINUTES,"step_up":[ownership::START]}).into())
                }
                Self::Accept => {
                    let offer = positive(input, "offer_id")?;
                    let exists = sql.query_opt("SELECT f.name FROM user_ownership_transfers x JOIN user_bootstrap b ON b.id=1 AND b.tenant_id=x.tenant_id AND b.user_id=x.from_user_id JOIN users f ON f.tenant_id=x.tenant_id AND f.id=x.from_user_id WHERE x.id=$1 AND x.tenant_id=$2 AND x.to_user_id=$3 AND x.status='pending' AND x.expires_at>clock_timestamp()", &[&offer,&scope.tenant(),&scope.user()]).await.map_err(Error::from)?;
                    let from: String = exists
                        .ok_or_else(|| {
                            bilibi_agent_api::invalid(
                                "offer_id",
                                "is not a current ownership offer to this account",
                            )
                        })?
                        .get(0);
                    Ok(json!({"summary":format!("Accept installation ownership from {from}"),"offer_id":offer,"step_up":[ownership::ACCEPT]}).into())
                }
            }
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match self {
                Self::Start => {
                    let target = positive(input, "user_id")?;
                    let id = users()?
                        .offer_ownership_in(tx, scope, target)
                        .await
                        .map_err(ownership_error)?;
                    Ok(json!({"offer_id":id,"user_id":target,"expires_in_minutes":OFFER_MINUTES,"path":"/settings/ownership"}).into())
                }
                Self::Accept => {
                    let offer = positive(input, "offer_id")?;
                    users()?
                        .accept_ownership_in(tx, scope, offer)
                        .await
                        .map_err(ownership_error)?;
                    Ok(
                        json!({"offer_id":offer,"accepted":true,"path":"/settings/ownership"})
                            .into(),
                    )
                }
            }
        })
    }
}
fn empty() -> Value {
    json!({"type":"object","properties":{}})
}
fn start() -> Value {
    json!({"type":"object","required":["user_id"],"properties":{"user_id":{"type":"integer","minimum":1}}})
}
fn accept() -> Value {
    json!({"type":"object","required":["offer_id"],"properties":{"offer_id":{"type":"integer","minimum":1}}})
}
fn output() -> Value {
    json!({"type":"object"})
}
inventory::submit! { Contribution::new(DEFINITIONS,"core/user.ownership-transfer",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{
    operations:&[
        Operation{key:"core.user.ownership_transfer.read",title:"Read installation ownership",summary:"Read whether you are the installation owner and any current offer involving your account.",keywords:&["owner","ownership","transfer"],capability:SIGNED_IN,input:empty,output,handler:Handler::Read(&Read),channels:Channels::Every,step_up:&[]},
        Operation{key:ownership::START,title:"Offer installation ownership",summary:"Offer the installation's highest authority to another active staff account for 15 minutes.",keywords:&["owner","ownership","transfer","offer"],capability:SIGNED_IN,input:start,output,handler:Handler::SafeWrite(&Write::Start),channels:Channels::Every,step_up:&[ownership::START]},
        Operation{key:ownership::ACCEPT,title:"Accept installation ownership",summary:"Accept a current ownership offer addressed to your account.",keywords:&["owner","ownership","transfer","accept"],capability:SIGNED_IN,input:accept,output,handler:Handler::SafeWrite(&Write::Accept),channels:Channels::Every,step_up:&[ownership::ACCEPT]},
    ],guides:&[],
})}
