//! Reviewed notification reads and read-state writes for the signed-in account.
use crate::{notifications, UserService};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::{Channel, Scope};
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

const PAGE_SIZE: i64 = 50;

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
            let page = input["page"].as_i64().unwrap_or(1);
            let status = notifications::Status::All;
            let sql = client.sql_client().await?;
            let (items, count) =
                notifications::page(sql, scope, status, PAGE_SIZE, (page - 1) * PAGE_SIZE).await?;
            Ok(json!({
                "page":page,"page_size":PAGE_SIZE,"count":count,
                "notifications":items.into_iter().map(|item| json!({
                    "id":item.id,"kind":item.kind,"created_at":item.created_at,"read":item.read
                })).collect::<Vec<_>>()
            })
            .into())
        })
    }
}

/// The bell's To do tab: each owner lists only the open work this caller may
/// see, so an AI gets what its person already has.
struct Todos;
impl ReadHandler for Todos {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let read = users()?.notification_boundary.todos(db, scope).await?;
            let mut lists = read.lists;
            lists.retain(|list| list.count > 0 || list.more);
            Ok(json!({
                "count":lists.iter().map(|list| list.count).sum::<usize>(),
                "more":lists.iter().any(|list| list.more),
                "incomplete":read.skipped,
                "lists":lists.into_iter().map(|list| json!({
                    "label":list.label,"count":list.count,"more":list.more,"path":list.see_all,
                    "items":list.items.into_iter().map(|item| json!({
                        "title":item.title,"path":item.url,"overdue":item.overdue
                    })).collect::<Vec<_>>()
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
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/notifications"))
    }

    fn audit_as_operation(&self) -> bool {
        true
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
                    Ok(json!({"summary":"Mark this notification as read","notification_id":wanted,"already_read":found.read}).into())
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
                    let mut result =
                        json!({"notification_id":item.id,"read":item.read,"path":"/notifications"});
                    if scope.channel() == Channel::Web && scope.agent().is_none() {
                        result["url"] = json!(item.url);
                    }
                    Ok(result.into())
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
    json!({"type":"object","properties":{"page":{"type":"integer","minimum":1,"maximum":1000000}}})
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
fn todo_output() -> Value {
    let list = json!({"type":"object","properties":{
        "label":{"type":"string"},
        "count":{"type":"integer","description":"All open items of this list, up to 99."},
        "more":{"type":"boolean","description":"The read stopped early, so count is a lower bound and there may be more; with count 0, it is not known whether anything waits."},
        "path":{"type":"string","nullable":true,"description":"The page that lists them all."},
        "items":{"type":"array","description":"The first few, in the order the bell shows them.","items":{"type":"object","properties":{
            "title":{"type":"string"},"path":{"type":"string"},"overdue":{"type":"boolean"}
        }}}
    }});
    json!({"type":"object","properties":{
        "count":{"type":"integer"},"more":{"type":"boolean","description":"The read stopped early, so count is a lower bound and there may be more; with count 0, it is not known whether anything waits."},
        "incomplete":{"type":"array","description":"Lists that could not be read, so count and lists leave them out. While any is named, do not say nothing waits.","items":{"type":"string"}},
        "lists":{"type":"array","items":list}
    }})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.notifications",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{
    operations:&[
        Operation{key:"core.user.todo.list",title:"What waits for me",summary:"Everything that needs you now, as on the bell's To do tab: approvals to decide, AI reviews to finish, and your open tasks, calls and meetings. Each list gives its count and first items; base.workflow.approvals.list and core.activity.list read the rest.",keywords:&["to do","todo","today","waiting","pending","need","attention","approve","task","overdue", "what needs my attention", "anything to approve", "what must I do today", "waiting for me"],capability:SIGNED_IN,input:empty_schema,output:todo_output,handler:Handler::Read(&Todos),channels:Channels::Every,step_up:&[]},
        Operation{key:"core.user.notification.list",title:"List my notifications",summary:"List your own notifications and their read state.",keywords:&["notification","inbox","unread"],capability:SIGNED_IN,input:list_schema,output,handler:Handler::Read(&List),channels:Channels::Every,step_up:&[]},
        Operation{key:MARK_READ,title:"Mark a notification as read",summary:"Mark one of your own notifications as read.",keywords:&["notification","read","inbox"],capability:SIGNED_IN,input:one_schema,output,handler:Handler::SafeWrite(&Write::One),channels:Channels::Every,step_up:&[]},
        Operation{key:MARK_ALL_READ,title:"Mark all notifications as read",summary:"Mark every unread notification of your account as read.",keywords:&["notification","read","inbox","all"],capability:SIGNED_IN,input:empty_schema,output,handler:Handler::SafeWrite(&Write::All),channels:Channels::Every,step_up:&[]},
    ],guides:&[],
})}
