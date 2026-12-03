//! Reviewed notification reads and read-state writes for the signed-in account.
use crate::{notifications, UserService};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub(crate) const MARK_READ: &str = "core.user.notification.mark_read";
pub(crate) const MARK_ALL_READ: &str = "core.user.notification.mark_all_read";

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();

pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate notification operation binding".into(),
        )
    })
}

fn users() -> bilibi_agent_api::Result<&'static Arc<UserService>> {
    USERS.get().ok_or_else(|| Error::Internal.into())
}

fn id(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["notification_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("notification_id", "must be a positive id"))
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "core/user"
    }

    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let status = notifications::Status::parse(input["status"].as_str().unwrap_or("all"));
            let page = input["page"].as_i64().unwrap_or(1).clamp(1, 1_000_000);
            let page_size = input["page_size"].as_i64().unwrap_or(50).clamp(1, 100);
            let sql = client.sql_client().await?;
            let items =
                notifications::list(sql, scope, status, page_size, (page - 1) * page_size).await?;
            let count = notifications::count(sql, scope, status).await?;
            Ok(json!({
                "status":status.key(),"page":page,"page_size":page_size,"count":count,
                "notifications":items.into_iter().map(|item| json!({
                    "id":item.id,"kind":item.kind,"title":item.title,"body":item.body,
                    "url":item.url,"read":item.read
                })).collect::<Vec<_>>()
            })
            .into())
        })
    }
}

enum Write {
    One,
    All,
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
            match self {
                Self::One => {
                    let wanted = id(input)?;
                    let found = notifications::get(client.sql_client().await?, scope, wanted)
                        .await?
                        .ok_or(Error::NotFound)?;
                    Ok(json!({"summary":format!("Mark notification {} as read",found.title),"notification_id":wanted,"already_read":found.read}).into())
                }
                Self::All => {
                    let unread = notifications::unread(client.sql_client().await?, scope).await?;
                    Ok(json!({"summary":format!("Mark {unread} notifications as read"),"unread":unread}).into())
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
                Self::One => {
                    let item =
                        notifications::mark_read_in(tx, scope, id(input)?, &users()?.notifications)
                            .await?;
                    Ok(json!({"notification_id":item.id,"read":item.read,"url":item.url,"path":"/notifications"}).into())
                }
                Self::All => {
                    let changed =
                        notifications::mark_all_read_in(tx, scope, &users()?.notifications).await?;
                    Ok(json!({"changed":changed,"path":"/notifications"}).into())
                }
            }
        })
    }
}

fn list_schema() -> Value {
    json!({"type":"object","properties":{"status":{"type":"string","enum":["all","unread","read"]},"page":{"type":"integer","minimum":1,"maximum":1000000},"page_size":{"type":"integer","minimum":1,"maximum":100}}})
}
fn one_schema() -> Value {
    json!({"type":"object","required":["notification_id"],"properties":{"notification_id":{"type":"integer","minimum":1}}})
}
fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn output() -> Value {
    json!({"type":"object"})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.notifications",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{
    operations:&[
        Operation{key:"core.user.notification.list",title:"List my notifications",summary:"List your own notifications and their read state.",keywords:&["notification","inbox","unread"],capability:SIGNED_IN,input:list_schema,output,handler:Handler::Read(&List),channels:Channels::Every,step_up:&[]},
        Operation{key:MARK_READ,title:"Mark a notification as read",summary:"Mark one of your own notifications as read.",keywords:&["notification","read","inbox"],capability:SIGNED_IN,input:one_schema,output,handler:Handler::SafeWrite(&Write::One),channels:Channels::Every,step_up:&[]},
        Operation{key:MARK_ALL_READ,title:"Mark all notifications as read",summary:"Mark every unread notification of your account as read.",keywords:&["notification","read","inbox","all"],capability:SIGNED_IN,input:empty_schema,output,handler:Handler::SafeWrite(&Write::All),channels:Channels::Every,step_up:&[]},
    ],guides:&[],
})}
