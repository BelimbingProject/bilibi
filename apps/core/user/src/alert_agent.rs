//! Notifications and AI apps share the sender's hourly alert limit.
//! A successful write confirms the inbox entry. Delivery depends on the
//! recipient's choices and whether the entry has already been read.
use crate::{
    alerts::own,
    notification_agent::users,
    staff_choices::{self, StaffChoice, MATCHING_STAFF, STAFF_CHOICE_MAX},
    UserService,
};
use bilibi_agent_api::{
    invalid, Channels, Definitions, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_authz::authorize_key;
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_notifications::{local_path, Notice};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Target, ValueType};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::Client;

/// Alert a colleague. Alerting yourself needs no permission.
pub(crate) const SEND: &str = "core.user.notification.send";
const PER_HOUR: &str = "core.user.alerts_per_hour";
const PER_HOUR_DEFAULT: i64 = 60;
const KIND: &str = "core.user.alert";
/// Leaves room for the sender's name within a notification's 255.
pub(crate) const TITLE_MAX: usize = 160;
const SENDER_MAX: usize = 80;
pub(crate) const DETAILS_MAX: usize = 1000;

inventory::submit! { Contribution::new(bilibi_settings::DEFINITIONS, PER_HOUR, Provenance { module: "core/user", source: file!(), line: line!() }, &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: || json!(PER_HOUR_DEFAULT),
    nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(1000.0), validator: None,
    editor: Some(Editor { group: "Notifications", label: "Alerts per person per hour", help: "Includes alerts from AI apps and Notifications.", capability: None, reveal_duration_ms: 5_000 }),
})) }

struct Alert {
    recipient: i64,
    /// The same name and account number shown in the picker.
    colleague: Option<String>,
    notice: Notice,
}

impl UserService {
    /// Checks one alert and words it. The preview and the write share it, so
    /// what was reviewed is what is recorded.
    async fn alert(
        &self,
        client: &Client,
        scope: &Scope,
        input: &Value,
        to_colleague: bool,
    ) -> bilibi_agent_api::Result<Alert> {
        own(scope)?;
        let text = |field: &str| input[field].as_str().unwrap_or_default().trim();
        let title = text("title");
        if title.is_empty()
            || title.chars().count() > TITLE_MAX
            || title.chars().any(char::is_control)
        {
            return Err(invalid(
                "title",
                format!("must be one line of 1 to {TITLE_MAX} characters"),
            ));
        }
        let details = text("details");
        if details.chars().count() > DETAILS_MAX {
            return Err(invalid(
                "details",
                format!("must have at most {DETAILS_MAX} characters"),
            ));
        }
        let path = input["path"].as_str();
        if path.is_some_and(|path| !local_path(path)) {
            return Err(invalid(
                "path",
                "must be a page in Bilibi, such as /activities",
            ));
        }
        let mut recipient = scope.user();
        let mut colleague = None;
        let mut title = title.to_owned();
        if to_colleague {
            authorize_key(client, scope, SEND).await?;
            recipient = input["user_id"]
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| invalid("user_id", "must be a positive id"))?;
            if recipient == scope.user() {
                return Err(invalid(
                    "user_id",
                    "Choose another account. Use core.user.notification.alert_me to alert yourself.",
                ));
            }
            if staff_choices::live_staff(client, scope.tenant(), &[recipient])
                .await?
                .is_empty()
            {
                return Err(invalid(
                    "user_id",
                    format!("is not an active colleague. Find one with {COLLEAGUES}"),
                ));
            }
            let rows = client
                .query(
                    "SELECT id,name FROM users WHERE tenant_id=$1 AND id=ANY($2)",
                    &[&scope.tenant(), &[scope.user(), recipient].as_slice()],
                )
                .await
                .map_err(Error::from)?;
            let name = |id: i64| {
                rows.iter()
                    .find(|row| row.get::<_, i64>(0) == id)
                    .map(|row| row.get::<_, String>(1))
                    .ok_or(Error::NotFound)
            };
            let sender: String = name(scope.user())?.chars().take(SENDER_MAX).collect();
            title = format!("{sender}: {title}");
            colleague = Some(
                StaffChoice {
                    id: recipient,
                    name: name(recipient)?,
                }
                .picker_label(),
            );
        }
        let mut notice = Notice::new(title).kind(KIND).body(details).icon("notify");
        if let Some(path) = path {
            notice = notice.url(path);
        }
        notice.validate()?;
        Ok(Alert {
            recipient,
            colleague,
            notice,
        })
    }

    /// Refuses while the sender is at the hourly limit, saying when the next
    /// alert can go.
    async fn within_limit(&self, client: &Client, scope: &Scope) -> bilibi_agent_api::Result<()> {
        let limit = self
            .settings
            .get(client, scope, Target::Tenant, PER_HOUR)
            .await?
            .value
            .as_i64()
            .unwrap_or(PER_HOUR_DEFAULT);
        let wait = client
            .query_opt(
                "SELECT ceil(extract(epoch FROM created_at + interval '1 hour' - now()) / 60)::bigint FROM notifications WHERE tenant_id=$1 AND sent_by=$2 AND created_at > now() - interval '1 hour' ORDER BY created_at DESC OFFSET $3 LIMIT 1",
                &[&scope.tenant(), &scope.user(), &(limit - 1)],
            )
            .await
            .map_err(Error::from)?;
        match wait {
            Some(row) => Err(Error::Refused(format!(
                "Try again in {} minutes when the hourly limit of {limit} alerts resets.",
                row.get::<_, i64>(0)
            ))
            .into()),
            None => Ok(()),
        }
    }
}

struct Send {
    to_colleague: bool,
}
impl WriteHandler for Send {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        (!self.to_colleague).then(|| bilibi_agent_api::ResultPage::fixed("/notifications"))
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn without_approval(&self) -> Option<&'static str> {
        (!self.to_colleague).then_some(
            "It only tells your own person something, which may have to reach them while they are away, and the number an hour is limited.",
        )
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let sql = client.sql_client().await?;
            let users = users()?;
            let alert = users.alert(sql, scope, input, self.to_colleague).await?;
            users.within_limit(sql, scope).await?;
            let summary = match &alert.colleague {
                Some(name) => format!(
                    "Add the alert “{}” to notifications for {name}",
                    alert.notice.title
                ),
                None => format!(
                    "Add the alert “{}” to your notifications",
                    alert.notice.title
                ),
            };
            Ok(json!({"summary":summary,"to":alert.colleague,"title":alert.notice.title,"details":alert.notice.body,"path":alert.notice.url}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let users = users()?;
            // One alert at a time per sender, so the limit sees every earlier one.
            tx.sql()
                .execute(
                    "SELECT pg_advisory_xact_lock(hashtextextended('core.user.alerts:' || $1::bigint::text || ':' || $2::bigint::text, 0))",
                    &[&scope.tenant(), &scope.user()],
                )
                .await
                .map_err(Error::from)?;
            let alert = users
                .alert(tx.sql().client(), scope, input, self.to_colleague)
                .await?;
            users.within_limit(tx.sql().client(), scope).await?;
            users
                .notifications
                .send_in(tx, scope, alert.recipient, &alert.notice)
                .await?;
            let summary = match &alert.colleague {
                Some(name) => format!("Recorded a notification for {name}."),
                None => "Added to your notifications.".into(),
            };
            Ok(json!({"added":true,"summary":summary,"to":alert.colleague,"title":alert.notice.title}).into())
        })
    }
}

/// The dialog and the operation show the same accounts. Look one row ahead
/// so a full last page does not offer an empty next page.
pub(crate) async fn colleagues(
    client: &Client,
    scope: &Scope,
    name: &str,
    page: i64,
) -> bilibi_database::Result<(Vec<StaffChoice>, bool)> {
    own(scope)?;
    authorize_key(client, scope, SEND).await?;
    let size = STAFF_CHOICE_MAX as i64;
    let rows = client
        .query(
            &format!(
                "SELECT u.id,u.name {MATCHING_STAFF} AND u.id<>$3 \
                 ORDER BY lower(u.name),u.id LIMIT $4 OFFSET $5"
            ),
            &[
                &scope.tenant(),
                &name.to_lowercase(),
                &scope.user(),
                &(size + 1),
                &((page - 1) * size),
            ],
        )
        .await?;
    let more = rows.len() > STAFF_CHOICE_MAX;
    let choices = rows
        .into_iter()
        .take(STAFF_CHOICE_MAX)
        .map(|row| StaffChoice {
            id: row.get(0),
            name: row.get(1),
        })
        .collect();
    Ok((choices, more))
}

struct Colleagues;
impl ReadHandler for Colleagues {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn describes_write(&self) -> Option<&'static str> {
        Some(ALERT_COLLEAGUE)
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let sql = client.sql_client().await?;
            let name = input["name"].as_str().unwrap_or_default().trim();
            let page = input["page"].as_i64().unwrap_or(1);
            let (found, more) = colleagues(sql, scope, name, page).await?;
            Ok(json!({
                "page":page,"page_size":STAFF_CHOICE_MAX,"next_page":more.then_some(page + 1),
                "colleagues":found.into_iter().map(|one| json!({
                    "user_id":one.id,"name":one.name,"label":one.picker_label()
                })).collect::<Vec<_>>()
            })
            .into())
        })
    }
}

fn fields(mut properties: Value, required: &[&str]) -> Value {
    properties["title"] = json!({"type":"string","maxLength":TITLE_MAX,"description":"What it is about, in one line. Email and other channels may show this and the link."});
    properties["details"] = json!({"type":"string","maxLength":DETAILS_MAX,"description":"More to read in Bilibi. Never sent to email or other channels."});
    properties["path"] = json!({"type":"string","maxLength":2048,"description":"The Bilibi page to open, such as /activities/12."});
    json!({"type":"object","required":required,"properties":properties})
}
fn me_schema() -> Value {
    fields(json!({}), &["title"])
}
fn colleague_schema() -> Value {
    fields(
        json!({"user_id":{"type":"integer","minimum":1,"description":"From core.user.notification.colleague.list."}}),
        &["user_id", "title"],
    )
}
fn alert_output() -> Value {
    json!({"type":"object","properties":{"added":{"type":"boolean","description":"Added to notifications. Delivery by email or other channels is not confirmed."},"summary":{"type":"string"},"to":{"type":"string","nullable":true},"title":{"type":"string"}}})
}
fn name_schema() -> Value {
    json!({"type":"object","properties":{
        "name":{"type":"string","maxLength":staff_choices::STAFF_SEARCH_MAX,"description":"The start of any word in their name."},
        "page":{"type":"integer","minimum":1,"maximum":1_000_000,"description":"Start at 1. For more matches, use next_page with the same name."}
    }})
}
fn colleagues_output() -> Value {
    json!({"type":"object","properties":{
        "page":{"type":"integer"},"page_size":{"type":"integer"},"next_page":{"type":"integer","nullable":true},
        "colleagues":{"type":"array","items":{"type":"object","properties":{
            "user_id":{"type":"integer"},"name":{"type":"string"},"label":{"type":"string"}
        }}}
    }})
}

pub(crate) const ALERT_COLLEAGUE: &str = "core.user.notification.alert_colleague";
const COLLEAGUES: &str = "core.user.notification.colleague.list";
inventory::submit! { Contribution::new(DEFINITIONS,"core/user.alerts",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{
    operations:&[
        Operation{key:"core.user.notification.alert_me",title:"Alert me",summary:"Send your person an alert, for example when something you watch for them happens. Confirm only that the alert was added to notifications. It needs no approval, so do not ask them first. The number an hour is limited.",keywords:&["alert","notify","notification","remind","tell","message","watch", "let me know", "tell me when", "send me a message"],capability:SIGNED_IN,input:me_schema,output:alert_output,handler:Handler::SafeWrite(&Send{to_colleague:false}),channels:Channels::Every,step_up:&[]},
        Operation{key:ALERT_COLLEAGUE,title:"Alert a colleague",summary:"Send one colleague an alert. The title starts with your person's name. Confirm only that the alert was added to notifications. The number an hour is limited.",keywords:&["alert","notify","notification","colleague","tell","message", "let someone know", "send a colleague a message"],capability:SEND,input:colleague_schema,output:alert_output,handler:Handler::SafeWrite(&Send{to_colleague:true}),channels:Channels::Every,step_up:&[]},
        Operation{key:COLLEAGUES,title:"Find a colleague to alert",summary:"Search active colleagues by name. Follow next_page for more matches. If names repeat, use the account labels to check who is meant before passing user_id to core.user.notification.alert_colleague.",keywords:&["colleague","staff","person","find","alert","notify"],capability:SEND,input:name_schema,output:colleagues_output,handler:Handler::Read(&Colleagues),channels:Channels::Every,step_up:&[]},
    ],guides:&[],
})}
