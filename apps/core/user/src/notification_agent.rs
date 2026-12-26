//! Reviewed notification reads and read-state writes for the signed-in account.
use crate::{notifications, UserService};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_notifications::Reach;
use bilibi_records::Reference;
use bilibi_tenancy::{Channel, Scope};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub(crate) const MARK_READ: &str = "core.user.notification.mark_read";
pub(crate) const SET_CHANNEL: &str = "core.user.notification.channel.set";
pub(crate) const MARK_ALL_READ: &str = "core.user.notification.mark_all_read";

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();

pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate notification operation binding".into(),
        )
    })
}

pub(crate) fn users() -> bilibi_agent_api::Result<&'static Arc<UserService>> {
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
            let sql = client.sql_client().await?;
            let notifications::Page {
                items,
                total: count,
                ..
            } = notifications::page(
                sql,
                scope,
                notifications::PageRequest::Agent,
                PAGE_SIZE,
                (page - 1) * PAGE_SIZE,
            )
            .await?;
            let records = &users()?.records;
            // No owner's read check asks for a company's own sign-in, so with a
            // company left out, access cannot be shown for any record.
            let left_out = scope.withheld_company().is_some();
            let about = |url: &Option<String>| {
                records
                    .record_on_path(url.as_deref().filter(|_| !left_out)?)
                    .map(|(kind, id)| Reference::new(kind, id))
            };
            let named: Vec<_> = items.iter().filter_map(|item| about(&item.url)).collect();
            let openable = records.readable_references(sql, scope, &named).await?;
            Ok(json!({
                "page":page,"page_size":PAGE_SIZE,"count":count,
                "notifications":items.into_iter().map(|item| {
                    let at = jiff::Timestamp::try_from(item.created_at).map_err(|_| Error::Internal)?;
                    let mut shown = json!({
                        "id":item.id,"kind":item.kind,
                        "created_at":at.to_string(),"read":item.read
                    });
                    if about(&item.url).is_some_and(|record| openable.contains(&record)) {
                        shown["title"] = json!(item.title);
                        shown["path"] = json!(item.url);
                    }
                    Ok(shown)
                }).collect::<bilibi_database::Result<Vec<_>>>()?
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
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let query = bilibi_notifications::TodoQuery {
                company_id: input["company_id"].as_i64(),
                role: input
                    .get("role")
                    .map(|r| serde_json::from_value(r.clone()))
                    .transpose()
                    .map_err(|_| bilibi_agent_api::invalid("role", "use decide or do"))?,
                since: input["since"]
                    .as_str()
                    .map(str::parse)
                    .transpose()
                    .map_err(|_| {
                        bilibi_agent_api::invalid("since", "give a timestamp with its UTC offset")
                    })?,
                counts_only: false,
            };
            let read = users()?
                .notification_boundary
                .todos(db, scope, query)
                .await?;
            Ok(json!({
                "count":read.count, "more":read.more, "incomplete":read.skipped, "denied":read.denied,
                "lists":read.lists.into_iter().map(|list| json!({
                    "key":list.key,"label":list.label,"role":list.role,"count":list.count,"more":list.more,"path":list.see_all,
                    "has_more_items":list.more || list.count > list.items.len(),
                    "next_operation":list.next_operation,
                    "continuation_scope":list.next_operation.map(|_| "all_pending"),
                    "totals":list.totals,"oldest_due":list.oldest_due.map(|d| d.to_string()),
                    "items":list.items.into_iter().map(|item| json!({
                        "title":item.title,"path":item.url,"overdue":item.due_at.is_some_and(|d| d <= read.now),
                        "record":{"kind":item.record_kind,"id":item.record_id},
                        "company_id":item.company_id,"reason":item.reason,"amount":item.amount,
                        "due_at":item.due_at.map(|d| d.to_string()),"since":item.since.to_string(),"next":item.next,
                    })).collect::<Vec<_>>()
                })).collect::<Vec<_>>()
            }).into())
        })
    }
}

fn channels_json(offered: Vec<crate::alerts::Offered>) -> Value {
    json!({"channels": offered.into_iter().map(|channel| {
        let mut shown = json!({"channel":channel.key,"name":channel.label,"on":channel.on,"last_failed":channel.failed});
        match channel.reach {
            Reach::Ready { address } => {
                shown["state"] = json!("ready");
                shown["address"] = json!(address);
            }
            Reach::SetUp { label, url } => {
                shown["state"] = json!("not_connected");
                shown["next"] = json!(label);
                shown["path"] = json!(url);
            }
            Reach::Unavailable { reason } => {
                shown["state"] = json!("unavailable");
                shown["next"] = json!(reason);
            }
        }
        shown
    }).collect::<Vec<_>>()})
}

/// Where the person's notifications are sent besides the bell.
struct ReadChannels;
impl ReadHandler for ReadChannels {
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
            let offered = users()?
                .notification_channels(client.sql_client().await?, scope)
                .await?;
            Ok(channels_json(offered).into())
        })
    }
}

fn choice(input: &Value) -> bilibi_agent_api::Result<(&str, bool)> {
    let channel = input["channel"]
        .as_str()
        .ok_or_else(|| bilibi_agent_api::invalid("channel", "must name a channel"))?;
    let on = input["on"]
        .as_bool()
        .ok_or_else(|| bilibi_agent_api::invalid("on", "must be true or false"))?;
    Ok((channel, on))
}

struct SetChannel;
impl WriteHandler for SetChannel {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(
            crate::alerts::SETTINGS_PATH,
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            crate::alerts::own(scope)?;
            let (key, on) = choice(input)?;
            let offered = users()?
                .notification_channels(client.sql_client().await?, scope)
                .await?;
            let channel = offered
                .into_iter()
                .find(|channel| channel.key == key)
                .ok_or_else(|| bilibi_agent_api::invalid("channel", "is not offered here"))?;
            if on {
                crate::alerts::ready(&channel.reach)?;
            }
            let summary = match (&channel.reach, on) {
                (Reach::Ready { address }, true) => {
                    format!(
                        "Also send your notifications to {} ({address})",
                        channel.label
                    )
                }
                (_, true) => format!("Also send your notifications to {}", channel.label),
                (_, false) => format!("Stop sending your notifications to {}", channel.label),
            };
            Ok(json!({"summary":summary,"before":channel.on,"after":on}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (key, on) = choice(input)?;
            users()?
                .set_notification_channel_in(tx, scope, key, on)
                .await?;
            Ok(json!({"channel":key,"on":on,"path":crate::alerts::SETTINGS_PATH}).into())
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
fn list_output() -> Value {
    json!({"type":"object","properties":{
        "page":{"type":"integer"},"page_size":{"type":"integer"},"count":{"type":"integer"},
        "notifications":{"type":"array","items":{"type":"object","properties":{
            "id":{"type":"integer"},"kind":{"type":"string"},
            "title":{"type":"string","description":"Given, with path, only when it is about a record this connection may open."},
            "path":{"type":"string","description":"The record it opens. Its full message is on /notifications."},
            "created_at":{"type":"string","description":"UTC."},"read":{"type":"boolean"}
        }}}
    }})
}
fn channel_schema() -> Value {
    json!({"type":"object","required":["channel","on"],"properties":{
        "channel":{"type":"string","maxLength":64,"description":"A channel from core.user.notification.channel.list."},
        "on":{"type":"boolean","description":"Whether your notifications are also sent there."}
    }})
}
fn channels_output() -> Value {
    json!({"type":"object","properties":{"channels":{"type":"array","items":{"type":"object","properties":{
        "channel":{"type":"string"},"name":{"type":"string"},"on":{"type":"boolean"},
        "state":{"type":"string","enum":["ready","not_connected","unavailable"]},
        "address":{"type":"string","description":"Where it reaches you, when ready."},
        "next":{"type":"string","description":"What is needed first, when not ready."},
        "path":{"type":"string","description":"The page where you connect it."},
        "last_failed":{"type":"boolean","description":"The last notification sent there did not arrive."}
    }}}}})
}
fn todo_input() -> Value {
    json!({"type":"object","properties":{
        "company_id":{"type":"integer","minimum":1,"description":"Only work for this company. Omit for all companies and account-wide work."},
        "role":{"type":"string","enum":["decide","do"]},
        "since":{"type":"string","description":"Approvals whose current stage started, and other work created, at or after this instant. Include a UTC offset, for example 2026-01-01T00:00:00Z."}
    }})
}
fn todo_output() -> Value {
    let list = json!({"type":"object","properties":{
        "key":{"type":"string"},"role":{"type":"string","enum":["decide","do"]},
        "label":{"type":"string"},
        "totals":{"type":"object","description":"Exact decimal strings by currency. Empty unless every item of the list was counted and has an amount."},
        "has_more_items":{"type":"boolean"},
        "next_operation":{"type":"string","nullable":true},
        "continuation_scope":{"type":"string","enum":["all_pending"],"nullable":true},
        "oldest_due":{"type":"string","nullable":true},
        "count":{"type":"integer","description":"All open items of this list, up to 99."},
        "more":{"type":"boolean","description":"The read stopped early, so count is a lower bound and there may be more; with count 0, it is not known whether anything waits."},
        "path":{"type":"string","nullable":true,"description":"The page that lists them all."},
        "items":{"type":"array","description":"The first few, in the order the bell shows them.","items":{"type":"object","properties":{
            "title":{"type":"string"},"path":{"type":"string"},"overdue":{"type":"boolean"},
            "record":{"type":"object","properties":{"kind":{"type":"string"},"id":{"type":"string"}}},
            "company_id":{"type":"integer","nullable":true},"reason":{"type":"string"},
            "amount":{"type":"object","nullable":true,"properties":{"currency":{"type":"string"},"value":{"type":"string"}}},
            "due_at":{"type":"string","nullable":true},"since":{"type":"string"},
            "next":{"type":"object","nullable":true,"description":"Suggested operation and input. Confirm the decision, seat and any required reason before planning a write.","properties":{"operation":{"type":"string"},"input":{"type":"object"}}}
        }}}
    }});
    json!({"type":"object","properties":{
        "denied":{"type":"array","description":"Lists this caller cannot read.","items":{"type":"string"}},
        "count":{"type":"integer","description":"Open items across the lists."},"more":{"type":"boolean","description":"The read stopped early, so count is a lower bound and there may be more; with count 0, it is not known whether anything waits."},
        "incomplete":{"type":"array","description":"Lists that could not be read, so count and lists leave them out. While any is named, do not say nothing waits.","items":{"type":"string"}},
        "lists":{"type":"array","items":list}
    }})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.notifications",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{
    operations:&[
        Operation{key:"core.user.todo.list",title:"What waits for me",summary:"What needs me on the bell’s To do tab. Filter by company, role or time. Late decisions come first, then late work and upcoming items.",keywords:&["to do","todo","today","waiting","pending","need","attention","approve","task","overdue", "what needs my attention", "anything to approve", "what must I do today", "waiting for me"],capability:SIGNED_IN,input:todo_input,output:todo_output,handler:Handler::Read(&Todos),channels:Channels::Every,step_up:&[]},
        Operation{key:"core.user.notification.list",title:"List my notifications",summary:"List your own notifications, newest first, with when each came and whether it was read. What one is about and the record it opens are given only where this connection may open that record.",keywords:&["notification","inbox","unread","alert","new", "what is new", "any news for me"],capability:SIGNED_IN,input:list_schema,output:list_output,handler:Handler::Read(&List),channels:Channels::Every,step_up:&[]},
        Operation{key:MARK_READ,title:"Mark a notification as read",summary:"Mark one of your own notifications as read.",keywords:&["notification","read","inbox"],capability:SIGNED_IN,input:one_schema,output,handler:Handler::SafeWrite(&Write::One),channels:Channels::Every,step_up:&[]},
        Operation{key:MARK_ALL_READ,title:"Mark all notifications as read",summary:"Mark every unread notification of your account as read.",keywords:&["notification","read","inbox","all"],capability:SIGNED_IN,input:empty_schema,output,handler:Handler::SafeWrite(&Write::All),channels:Channels::Every,step_up:&[]},
        Operation{key:"core.user.notification.channel.list",title:"Where I get my notifications",summary:"List the channels that can also send you your notifications, such as email, and which are on. The bell always has them.",keywords:&["notification","alert","channel","email","message"],capability:SIGNED_IN,input:empty_schema,output:channels_output,handler:Handler::Read(&ReadChannels),channels:Channels::Every,step_up:&[]},
        Operation{key:SET_CHANNEL,title:"Choose where I get my notifications",summary:"Turn one channel on or off for your own notifications. You can have several on. An impersonated session cannot change this.",keywords:&["notification","alert","channel","email","message"],capability:SIGNED_IN,input:channel_schema,output,handler:Handler::SafeWrite(&SetChannel),channels:Channels::Every,step_up:&[]},
    ],guides:&[],
})}

inventory::submit! { Contribution::new(bilibi_agent_api::READY_JOBS, "core/user.monday",
Provenance{module:"core/user", source:file!(), line:line!()}, &bilibi_agent_api::ReadyJob {
    title: "Monday priorities", weekday: 1, hour: 8,
    task: "rank my open to-dos by urgency",
}) }
inventory::submit! { Contribution::new(bilibi_agent_api::READY_JOBS, "core/user.friday",
Provenance{module:"core/user", source:file!(), line:line!()}, &bilibi_agent_api::ReadyJob {
    title: "Friday follow-up", weekday: 5, hour: 9,
    task: "draft follow-ups for my overdue to-dos",
}) }
