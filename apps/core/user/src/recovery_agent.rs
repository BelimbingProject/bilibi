//! Reviewed administrator-requested password recovery.
use crate::{
    accounts::reject_impersonation, contributions::UPDATE, identity::read_account, AccountError,
    UserService,
};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, WriteHandler,
    DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub(crate) const SEND: &str = "core.user.recovery.send";
static USERS: OnceLock<Arc<UserService>> = OnceLock::new();

pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate recovery operation binding".into(),
        )
    })
}
fn users() -> bilibi_agent_api::Result<&'static Arc<UserService>> {
    USERS.get().ok_or_else(|| Error::Internal.into())
}
fn user(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["user_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("user_id", "must be a positive id"))
}
fn account_error(error: AccountError) -> bilibi_agent_api::Error {
    match error {
        AccountError::NotFound => bilibi_agent_api::invalid("user_id", "is not an active member"),
        AccountError::Impersonating => Error::Refused(error.to_string()).into(),
        AccountError::Access(error) => error.into(),
        other => Error::Refused(other.to_string()).into(),
    }
}

struct Send;
impl WriteHandler for Send {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/users/{id}",
            "/user_id",
        ))
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn requires_homogeneous_plan(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            reject_impersonation(scope).map_err(account_error)?;
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_key(sql, scope, UPDATE).await?;
            let id = user(input)?;
            let account = users()?.account_on(sql, scope, id).await?;
            if bilibi_authz::holds_owner_authority(sql, scope, id).await? {
                return Err(account_error(AccountError::Outranked));
            }
            if !account.recoverable() {
                return Err(Error::Invalid.into());
            }
            client.reserve_plan_lock(
                self.owner(),
                String::new(),
                account.identity_id,
                Box::new(move |tx, scope, identity| {
                    Box::pin(async move {
                        let locked = read_account(tx, scope, id, true)
                            .await?
                            .ok_or(Error::NotFound)?;
                        if locked.identity_id != identity {
                            return Err(Error::Conflict.into());
                        }
                        Ok(())
                    })
                }),
            );
            Ok(json!({"summary":format!("Send a recovery email to {}",account.name),"user_id":id,"name":account.name,"verified_email":true}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = user(input)?;
            users()?
                .send_password_recovery_in(tx, scope, id)
                .await
                .map_err(account_error)?;
            Ok(json!({"user_id":id,"requested":true,"path":format!("/users/{id}")}).into())
        })
    }
}
fn input() -> Value {
    json!({"type":"object","required":["user_id"],"properties":{"user_id":{"type":"integer","minimum":1}}})
}
fn output() -> Value {
    json!({"type":"object"})
}
inventory::submit! { Contribution::new(DEFINITIONS,"core/user.recovery",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{
    operations:&[Operation{key:SEND,title:"Send a recovery email",summary:"Send a verified active member a password-recovery link. The account holder chooses the new password.",keywords:&["user","password","recovery","email", "forgot password", "cannot sign in"],capability:UPDATE,input,output,handler:Handler::SafeWrite(&Send),channels:Channels::Every,step_up:&[]}],guides:&[],
})}
