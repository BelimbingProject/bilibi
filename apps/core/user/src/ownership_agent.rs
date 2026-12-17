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
        OwnershipError::Access(error) => error.into(),
        other => Error::Refused(other.to_string()).into(),
    }
}

pub(crate) fn page_error(error: bilibi_agent_api::Error) -> OwnershipError {
    match error {
        bilibi_agent_api::Error::Backend(Error::Refused(message)) => [
            OwnershipError::Pending,
            OwnershipError::Expired,
            OwnershipError::Unavailable,
            OwnershipError::Target,
            OwnershipError::BrowserOnly,
        ]
        .into_iter()
        .find(|refusal| refusal.to_string() == message)
        .unwrap_or(OwnershipError::Access(Error::Refused(message))),
        bilibi_agent_api::Error::Backend(error) => OwnershipError::Access(error),
        bilibi_agent_api::Error::Forbidden => OwnershipError::Access(Error::Forbidden),
        _ => OwnershipError::Access(Error::Invalid),
    }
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
        Box::pin(async move {
            let state = users()?
                .ownership_state_on(client.sql_client().await?, scope)
                .await?;
            Ok(
                json!({"is_owner":state.is_owner,"offer_id":state.offer.map(|offer| offer.id)})
                    .into(),
            )
        })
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
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/settings/ownership"))
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_single_step_plan(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            ownership::not_impersonated(scope).map_err(ownership_error)?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            match self {
                Self::Start => {
                    let owner = bilibi_tenancy::prove_owner(sql, scope).await?;
                    let target = positive(input, "user_id")?;
                    let recipient = ownership::offer_recipient(sql, owner.scope(), target)
                        .await
                        .map_err(ownership_error)?;
                    ownership::require_no_pending_offer(sql, owner.scope())
                        .await
                        .map_err(ownership_error)?;
                    Ok(json!({"summary":format!("Offer installation ownership to {}",recipient.name),"user_id":target,"name":recipient.name,"email":recipient.email,"expires_in_minutes":OFFER_MINUTES,"step_up":[ownership::START]}).into())
                }
                Self::Accept => {
                    let offer = positive(input, "offer_id")?;
                    let from = ownership::pending_acceptance(sql, scope, offer)
                        .await
                        .map_err(ownership_error)?;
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
fn reviewed_output() -> Value {
    json!({"type":"object","x-plan-only":true,"description":"Review the exact account or offer with plan and complete the confirmation in Bilibi before retrying commit."})
}
inventory::submit! { Contribution::new(DEFINITIONS,"core/user.ownership-transfer",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{
    operations:&[
        Operation{key:"core.user.ownership_transfer.read",title:"Read installation ownership",summary:"Read whether you are the installation owner and any current offer involving your account.",keywords:&["owner","ownership","transfer"],capability:SIGNED_IN,input:empty,output,handler:Handler::Read(&Read),channels:Channels::Every,step_up:&[]},
        Operation{key:ownership::START,title:"Offer installation ownership",summary:"Offer the installation's highest authority to another active staff account for 15 minutes.",keywords:&["owner","ownership","transfer","offer"],capability:SIGNED_IN,input:start,output:reviewed_output,handler:Handler::SafeWrite(&Write::Start),channels:Channels::Every,step_up:&[ownership::START]},
        Operation{key:ownership::ACCEPT,title:"Accept installation ownership",summary:"Accept a current ownership offer addressed to your account.",keywords:&["owner","ownership","transfer","accept"],capability:SIGNED_IN,input:accept,output:reviewed_output,handler:Handler::SafeWrite(&Write::Accept),channels:Channels::Every,step_up:&[ownership::ACCEPT]},
    ],guides:&[],
})}
