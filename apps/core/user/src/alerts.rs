//! Notifications sent on through the channels a person turned on
//! (`base/notifications`, [`Channel`]): the choices, the job queued beside
//! each notification, and the email channel.
//!
//! The job commits with the notification, so a rolled-back write sends
//! nothing. It runs as [`PRINCIPAL`] and reads everything again: a
//! notification read meanwhile, a channel turned off or an account that can no
//! longer sign in ends it quietly. A channel receives the title and the link,
//! never the body.
//!
//! A notice with its owner's own email ([`bilibi_notifications::Notice::email`])
//! queues that instead of the email channel's: the owner's writer reads the
//! record again and words it, and it is sent and retried the same way. It has
//! its own worker and capability, so a tenant that denies channel delivery
//! still sends it.
use crate::{identity, two_factor, Notifications, UserService};
use bilibi_authz::SystemScope;
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_mail::{Address, Mailer, Message};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_notifications::{
    channel_key, local_path, Alert, Channel, Delivery, DeliveryFuture, Letter,
    NotificationBoundary, OwnEmail, Reach, ReachFuture, Recipient, EMAIL,
};
use bilibi_queue::{
    Ended, Ending, EndingBinding, EndingFuture, Execution, Handler, HandlerBinding, HandlerFuture,
    Outcome, Worker, ENDINGS, HANDLERS, WORKERS,
};
use bilibi_templates::{Templates, Value as Fact};
use bilibi_tenancy::{AccountKind, Scope};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio_postgres::Client;

/// The system principal deliveries run as. An Extension's channel offers it
/// the capability its own settings need (`bilibi_authz::OfferedCapabilities`).
pub const PRINCIPAL: &str = "notification-delivery";
pub(crate) const DELIVER: &str = "core.user.notification.deliver";
pub(crate) const EMAIL_DELIVER: &str = "core.user.notice-email.deliver";
pub(crate) const HANDLER: &str = "core/user.notification_delivery";
pub(crate) const ENDED: &str = "core/user.notification_delivery_ended";
const WORKER: &str = "core/user-notification-delivery";
const EMAIL_WORKER: &str = "core/user-notice-email-delivery";
/// The audit kind of one person's choice of one channel.
const CHOICE: &str = "user_notification_channel";
/// About an hour of retries with Queue's backoff.
const ATTEMPTS: i32 = 12;
const SEND_BOUND: Duration = Duration::from_secs(60);
pub(crate) const SETTINGS_PATH: &str = "/settings/notifications";

macro_rules! provenance {
    () => {
        Provenance {
            module: "core/user",
            source: file!(),
            line: line!(),
        }
    };
}

/// A channel's delivery of one notification.
fn channel_arguments(args: Value) -> Result<Value> {
    let valid = args.as_object().is_some_and(|object| {
        object.len() == 2
            && args["notification_id"].as_i64().is_some_and(|id| id > 0)
            && args["channel"].as_str().is_some_and(channel_key)
    });
    if valid {
        Ok(args)
    } else {
        Err(Error::Invalid)
    }
}
/// An owner's email to one person.
fn email_arguments(args: Value) -> Result<Value> {
    let id = |name: &str| args[name].as_i64().is_some_and(|id| id > 0);
    let valid = args.as_object().is_some_and(|object| {
        object.len() == 3
            && id("user_id")
            && args["email"].as_str().is_some_and(channel_key)
            && id("record")
    });
    if valid {
        Ok(args)
    } else {
        Err(Error::Invalid)
    }
}
inventory::submit! { Contribution::new(WORKERS, WORKER, provenance!(), &Worker { max_attempts: ATTEMPTS, validate: channel_arguments }) }
inventory::submit! { Contribution::new(HANDLERS, WORKER, provenance!(), &HandlerBinding { service: HANDLER, capability: DELIVER }) }
inventory::submit! { Contribution::new(ENDINGS, WORKER, provenance!(), &EndingBinding { service: ENDED, principal: PRINCIPAL, capability: DELIVER }) }
inventory::submit! { Contribution::new(WORKERS, EMAIL_WORKER, provenance!(), &Worker { max_attempts: ATTEMPTS, validate: email_arguments }) }
inventory::submit! { Contribution::new(HANDLERS, EMAIL_WORKER, provenance!(), &HandlerBinding { service: HANDLER, capability: EMAIL_DELIVER }) }
inventory::submit! { Contribution::new(ENDINGS, EMAIL_WORKER, provenance!(), &EndingBinding { service: ENDED, principal: PRINCIPAL, capability: EMAIL_DELIVER }) }

/// Whether the account turned `channel` on.
pub(crate) async fn chose(client: &Client, tenant: i64, user: i64, channel: &str) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_notification_channels WHERE tenant_id=$1 AND user_id=$2 AND channel=$3)",
            &[&tenant, &user, &channel],
        )
        .await?
        .get(0))
}

impl Notifications {
    /// One job for each channel a recipient turned on, and one for each
    /// recipient of the owner's own email, in the notification's transaction.
    /// Without an email of the owner's, someone who chose nothing costs one
    /// indexed read.
    pub(crate) async fn queue_alerts(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        notifications: &[i64],
        recipients: &[i64],
        email: Option<OwnEmail>,
    ) -> Result<()> {
        // A job belongs to its transaction's tenant, so a notice for an owner
        // in another tenant (a 2FA reset request) queues nothing.
        if tx.context().tenant != tenant {
            return Ok(());
        }
        let replaced = email.map(|_| EMAIL);
        let mut jobs: Vec<(&str, Value)> = tx
            .sql()
            .query(
                "SELECT n.id,c.channel FROM notifications n JOIN user_notification_channels c ON c.tenant_id=n.tenant_id AND c.user_id=n.user_id WHERE n.tenant_id=$1 AND n.id=ANY($2) AND c.channel IS DISTINCT FROM $3 ORDER BY n.id,c.channel",
                &[&tenant, &notifications, &replaced],
            )
            .await?
            .iter()
            .map(|row| (WORKER, json!({"notification_id": row.get::<_, i64>(0), "channel": row.get::<_, String>(1)})))
            .collect();
        if let Some(email) = email {
            jobs.extend(recipients.iter().map(|user| {
                (
                    EMAIL_WORKER,
                    json!({"user_id": user, "email": email.kind, "record": email.record}),
                )
            }));
        }
        if jobs.is_empty() {
            return Ok(());
        }
        // A suspended tenant queues nothing; its write goes on.
        let Some(system) = principal(tx, tenant).await? else {
            return Ok(());
        };
        let channels = bilibi_authz::decide_system(tx.sql(), &system, DELIVER)
            .await?
            .allowed;
        let emails = bilibi_authz::decide_system(tx.sql(), &system, EMAIL_DELIVER)
            .await?
            .allowed;
        for (worker, job) in jobs {
            if !(if worker == WORKER { channels } else { emails }) {
                continue;
            }
            self.queue
                .enqueue_system_within(tx, &system, worker, job)
                .await?;
        }
        Ok(())
    }

    /// Whether an owner's email queued in `tenant` could send: the tenant is
    /// live and has not denied the delivery principal that email.
    pub(crate) async fn delivers(&self, tx: &MutationTransaction<'_>, tenant: i64) -> Result<bool> {
        Ok(match principal(tx, tenant).await? {
            Some(system) => {
                bilibi_authz::decide_system(tx.sql(), &system, EMAIL_DELIVER)
                    .await?
                    .allowed
            }
            None => false,
        })
    }
}

/// The principal deliveries in `tenant` run as, while the tenant is live.
async fn principal(tx: &MutationTransaction<'_>, tenant: i64) -> Result<Option<SystemScope>> {
    match SystemScope::rehydrate(tx.sql(), tenant, Some(PRINCIPAL)).await {
        Ok(system) => Ok(Some(system)),
        Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

/// One channel as the person's settings show it.
pub(crate) struct Offered {
    pub key: String,
    pub label: String,
    pub reach: Reach,
    pub on: bool,
    /// The last delivery through it was given up.
    pub failed: bool,
}

/// Only the person decides where their notifications go: not a system
/// principal, not an administrator acting as them, and not a customer, who
/// reads theirs on the portal.
pub(crate) fn own(scope: &Scope) -> Result<()> {
    if scope.user() <= 0
        || scope.principal().is_some()
        || scope.impersonator().is_some()
        || scope.actor().kind() != AccountKind::Staff
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}

/// Refuses to turn on a channel that cannot reach the person yet, saying
/// what to do first.
pub(crate) fn ready(reach: &Reach) -> bilibi_agent_api::Result<()> {
    match reach {
        Reach::Ready { .. } => Ok(()),
        Reach::SetUp { label, url } => Err(bilibi_agent_api::invalid(
            "channel",
            format!("is not connected yet. {label} at {url}, then turn it on"),
        )),
        Reach::Unavailable { reason } => Err(bilibi_agent_api::invalid("channel", reason.clone())),
    }
}

async fn reach(channel: &dyn Channel, client: &Client, scope: &Scope) -> Reach {
    let unreadable = || Reach::Unavailable {
        reason: "This could not be checked. Reload the page to try again.".into(),
    };
    match channel.reach(client, Recipient::own(scope)).await {
        Ok(Reach::SetUp { url, .. }) if !local_path(&url) => unreadable(),
        Ok(reach) => reach,
        Err(error) => {
            bilibi_module_registry::server_log!(
                Warning,
                "notification channel {} could not be read: {error}",
                channel.key()
            );
            unreadable()
        }
    }
}

impl UserService {
    pub(crate) async fn notification_channels(
        &self,
        client: &Client,
        scope: &Scope,
    ) -> Result<Vec<Offered>> {
        let chosen: Vec<(String, bool)> = client
            .query(
                "SELECT channel,failed_at IS NOT NULL FROM user_notification_channels WHERE tenant_id=$1 AND user_id=$2",
                &[&scope.tenant(), &scope.user()],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let mut offered = Vec::new();
        for channel in self.notification_boundary.channels()? {
            let choice = chosen.iter().find(|(key, _)| key == channel.key());
            offered.push(Offered {
                key: channel.key().into(),
                label: channel.label().into(),
                reach: reach(channel.as_ref(), client, scope).await,
                on: choice.is_some(),
                failed: choice.is_some_and(|(_, failed)| *failed),
            });
        }
        Ok(offered)
    }

    /// Turns one channel on or off for the signed-in person. Repeating a
    /// choice writes nothing, except that turning on again clears a failure.
    pub(crate) async fn set_notification_channel_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        on: bool,
    ) -> bilibi_agent_api::Result<()> {
        own(scope)?;
        let (tenant, user) = (scope.tenant(), scope.user());
        if on {
            let channel = self
                .notification_boundary
                .channel(key)?
                .ok_or_else(|| bilibi_agent_api::invalid("channel", "is not offered here"))?;
            ready(&reach(channel.as_ref(), tx.sql().client(), scope).await)?;
        }
        let stored: Option<bool> = tx
            .sql()
            .query_opt(
                "SELECT failed_at IS NOT NULL FROM user_notification_channels WHERE tenant_id=$1 AND user_id=$2 AND channel=$3 FOR UPDATE",
                &[&tenant, &user, &key],
            )
            .await
            .map_err(bilibi_database::Error::from)?
            .map(|row| row.get(0));
        if stored == on.then_some(false) {
            return Ok(());
        }
        let channel = key.to_owned();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = if on {
                    sql.query_opt(
                        "INSERT INTO user_notification_channels(tenant_id,user_id,channel) VALUES($1,$2,$3) ON CONFLICT(tenant_id,user_id,channel) DO UPDATE SET chosen_at=now(),failed_at=NULL RETURNING id",
                        &[&tenant, &user, &channel],
                    )
                    .await?
                } else {
                    sql.query_opt(
                        "DELETE FROM user_notification_channels WHERE tenant_id=$1 AND user_id=$2 AND channel=$3 RETURNING id",
                        &[&tenant, &user, &channel],
                    )
                    .await?
                };
                let id = row.ok_or(Error::Conflict)?.get(0);
                let state = |on: bool| json!({"user_id": user, "channel": channel, "on": on});
                Ok((
                    (),
                    vec![Change {
                        kind: CHOICE.into(),
                        id,
                        old: state(stored.is_some()),
                        new: state(on),
                    }],
                ))
            })
        })
        .await?;
        let notifications = self.notifications.clone();
        tx.after_commit(move || notifications.changed(tenant, &[user]));
        Ok(())
    }
}

/// Forgets an erased account's choices, with the change each deletion is.
pub(crate) async fn forget(
    sql: &tokio_postgres::Transaction<'_>,
    tenant: i64,
    user: i64,
) -> Result<Vec<Change>> {
    Ok(sql
        .query(
            "DELETE FROM user_notification_channels WHERE tenant_id=$1 AND user_id=$2 RETURNING id,channel",
            &[&tenant, &user],
        )
        .await?
        .iter()
        .map(|row| Change {
            kind: CHOICE.into(),
            id: row.get(0),
            old: json!({"user_id": user, "channel": row.get::<_, String>(1), "on": true}),
            new: json!({"on": false}),
        })
        .collect())
}

pub(crate) struct Deliver {
    pub notices: Arc<NotificationBoundary>,
    /// Sends an owner's own email, with the email channel or without it.
    pub email: Arc<Email>,
    /// The public origin links point at (`APP_ORIGIN`).
    pub origin: String,
}

impl Handler for Deliver {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let attempt = match args["email"].as_str() {
                Some(kind) => self.own_email(db, execution, kind, &args).await,
                None => self.channel(db, execution, &args).await,
            };
            attempt.unwrap_or_else(|error| {
                bilibi_module_registry::server_log!(Error, "error: notification delivery: {error}");
                Outcome::Retry("delivery_not_read")
            })
        })
    }
}

impl Deliver {
    async fn channel(&self, db: &mut Db, execution: &Execution, args: &Value) -> Result<Outcome> {
        let scope = execution.scope().ok_or(Error::Unauthorized)?;
        let tenant = scope.tenant();
        let notification = args["notification_id"].as_i64().ok_or(Error::Invalid)?;
        let key = args["channel"].as_str().ok_or(Error::Invalid)?;
        // Taken out since: the choice waits for the module to come back.
        let Some(channel) = self.notices.channel(key)? else {
            return Ok(Outcome::Completed);
        };
        let client = db.get().await?;
        let Some(row) = client
            .query_opt(
                "SELECT n.user_id,n.title,n.url,c.failed_at IS NOT NULL FROM notifications n JOIN user_notification_channels c ON c.tenant_id=n.tenant_id AND c.user_id=n.user_id AND c.channel=$3 WHERE n.tenant_id=$1 AND n.id=$2 AND n.read_at IS NULL",
                &[&tenant, &notification, &key],
            )
            .await?
        else {
            return Ok(Outcome::Completed);
        };
        let user: i64 = row.get(0);
        if !matches!(
            identity::standing(&**client, tenant, user).await?,
            identity::Standing::Live(_)
        ) {
            return Ok(Outcome::Completed);
        }
        let failed: bool = row.get(3);
        let path = row
            .get::<_, Option<String>>(2)
            .filter(|url| local_path(url))
            .unwrap_or_else(|| "/notifications".into());
        let alert = Alert {
            // One line, whatever the owner wrote: it becomes an email subject.
            title: row
                .get::<_, String>(1)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            link: format!("{}{path}", self.origin),
            key: format!("{tenant}-{notification}-{key}"),
        };
        let sent = tokio::time::timeout(
            SEND_BOUND,
            channel.send(db, Recipient::delivery(scope, user), &alert),
        )
        .await
        .unwrap_or(Delivery::Retry("channel_timeout"));
        Ok(outcome(db, execution, user, key, failed, sent).await)
    }

    async fn own_email(
        &self,
        db: &mut Db,
        execution: &Execution,
        kind: &str,
        args: &Value,
    ) -> Result<Outcome> {
        let scope = execution.scope().ok_or(Error::Unauthorized)?;
        let tenant = scope.tenant();
        let user = args["user_id"].as_i64().ok_or(Error::Invalid)?;
        let record = args["record"].as_i64().ok_or(Error::Invalid)?;
        let Some(writer) = self.notices.email_writer(kind)? else {
            return Ok(Outcome::Completed);
        };
        let client = db.get().await?;
        let address = if two_factor::security_email(kind) {
            two_factor::security_address(&**client, tenant, user).await?
        } else {
            match identity::standing(&**client, tenant, user).await? {
                identity::Standing::Live(account) => Some((account.name, account.email)),
                _ => None,
            }
        };
        let Some((name, address)) = address else {
            return Ok(Outcome::Completed);
        };
        let failed: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM user_notification_channels WHERE tenant_id=$1 AND user_id=$2 AND channel=$3 AND failed_at IS NOT NULL)",
                &[&tenant, &user, &EMAIL],
            )
            .await?
            .get(0);
        let recipient = Recipient::delivery(scope, user);
        let Some(letter) = writer.write(db, recipient, kind, record).await? else {
            return Ok(Outcome::Completed);
        };
        let sent = tokio::time::timeout(
            SEND_BOUND,
            self.email.post(db, tenant, &name, &address, &letter),
        )
        .await
        .unwrap_or(Delivery::Retry("channel_timeout"));
        Ok(outcome(db, execution, user, EMAIL, failed, sent).await)
    }
}

/// What Queue does with an attempt; one that arrived clears an earlier failure.
async fn outcome(
    db: &mut Db,
    execution: &Execution,
    user: i64,
    channel: &str,
    failed: bool,
    sent: Delivery,
) -> Outcome {
    match sent {
        Delivery::Delivered => {
            if failed {
                recovered(db, execution, execution.tenant(), user, channel).await;
            }
            Outcome::Completed
        }
        Delivery::Retry(code) => Outcome::Retry(code),
        Delivery::Refused(code) => Outcome::Cancel(code),
    }
}

/// Clears the failure the settings page shows. The message has arrived, so a
/// failure here is logged and never sends it again.
async fn recovered(db: &mut Db, execution: &Execution, tenant: i64, user: i64, key: &str) {
    let cleared: Result<()> = async {
        let client = db.get_mut().await?;
        let mut tx = execution
            .begin(client, "user.notification_channel.recovered")
            .await?;
        mark(&mut tx, tenant, user, key, false).await?;
        tx.commit().await
    }
    .await;
    if let Err(error) = cleared {
        bilibi_module_registry::server_log!(
            Warning,
            "notification channel state was not cleared: {error}"
        );
    }
}

/// Sets or clears the failure of one choice, when that changes it.
async fn mark(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    user: i64,
    channel: &str,
    failed: bool,
) -> Result<()> {
    let Some(row) = tx
        .sql()
        .query_opt(
            "SELECT id FROM user_notification_channels WHERE tenant_id=$1 AND user_id=$2 AND channel=$3 AND (failed_at IS NULL)=$4 FOR UPDATE",
            &[&tenant, &user, &channel, &failed],
        )
        .await?
    else {
        return Ok(());
    };
    let id: i64 = row.get(0);
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute(
                "UPDATE user_notification_channels SET failed_at=CASE WHEN $3 THEN now() END WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &id, &failed],
            )
            .await?;
            Ok((
                (),
                vec![Change {
                    kind: CHOICE.into(),
                    id,
                    old: json!({"failed": !failed}),
                    new: json!({"failed": failed}),
                }],
            ))
        })
    })
    .await
}

/// A delivery given up, by the channel or after the last attempt, shows on the
/// person's settings page.
pub(crate) struct Failed {
    pub notifications: Notifications,
}
impl Ending for Failed {
    fn ended<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        job: &'a Ended,
    ) -> EndingFuture<'a> {
        Box::pin(async move {
            if scope.principal() != Some(PRINCIPAL) {
                return Err(Error::Forbidden);
            }
            let tenant = scope.tenant();
            let (user, channel) = if job.args["email"].is_string() {
                let Some(user) = job.args["user_id"].as_i64() else {
                    return Ok(());
                };
                (user, EMAIL)
            } else {
                let (Some(notification), Some(channel)) = (
                    job.args["notification_id"].as_i64(),
                    job.args["channel"].as_str(),
                ) else {
                    return Ok(());
                };
                let Some(row) = tx
                    .sql()
                    .query_opt(
                        "SELECT user_id FROM notifications WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &notification],
                    )
                    .await?
                else {
                    return Ok(());
                };
                (row.get(0), channel)
            };
            mark(tx, tenant, user, channel, true).await?;
            let notifications = self.notifications.clone();
            tx.after_commit(move || notifications.changed(tenant, &[user]));
            Ok(())
        })
    }
}

/// Email to the account's address, through the installation's mail server.
pub(crate) struct Email {
    pub mailer: Arc<Mailer>,
    pub templates: Arc<Templates>,
    pub origin: String,
}

impl Email {
    fn letter(&self, alert: &Alert) -> Result<Letter> {
        let wording = self.templates.platform_wording(
            crate::wording::NOTIFICATION,
            &[("title", Fact::Text(&alert.title))],
        )?;
        Ok(Letter {
            subject: wording["subject"].clone(),
            body: format!(
                "{}\n\n{}\n{}\n\n{}\n{}{SETTINGS_PATH}\n",
                wording["intro"],
                wording["link_label"],
                alert.link,
                wording["closing"],
                self.origin
            ),
            link: Some(alert.link.clone()),
        })
    }

    /// Holds no connection while the mail server answers.
    async fn post(
        &self,
        db: &mut Db,
        tenant: i64,
        name: &str,
        address: &str,
        letter: &Letter,
    ) -> Delivery {
        let Ok(address) = Address::new(Some(name), address) else {
            return Delivery::Refused("email_not_valid");
        };
        let message = Message::text(address, letter.subject.clone(), letter.body.clone());
        db.release();
        match self
            .mailer
            .deliver_linked_for(db, tenant, &message, letter.link.as_deref())
            .await
        {
            Ok(_) => Delivery::Delivered,
            Err(bilibi_mail::Error::Invalid) => Delivery::Refused("email_not_valid"),
            Err(error) => {
                bilibi_module_registry::server_log!(
                    Warning,
                    "mail: a notification email was not delivered: {error}"
                );
                Delivery::Retry("email_not_sent")
            }
        }
    }
}

impl Channel for Email {
    fn key(&self) -> &str {
        EMAIL
    }
    fn label(&self) -> &str {
        "Email"
    }
    fn reach<'a>(&'a self, client: &'a Client, recipient: Recipient<'a>) -> ReachFuture<'a> {
        Box::pin(async move {
            if self.mailer.ready_on(client).await.is_err() {
                return Ok(Reach::Unavailable {
                    reason:
                        "This server cannot send email yet. Ask your administrator to set it up."
                            .into(),
                });
            }
            match identity::standing(client, recipient.tenant(), recipient.user()).await? {
                identity::Standing::Live(account) => Ok(Reach::Ready {
                    address: account.email,
                }),
                _ => Err(Error::Unauthorized),
            }
        })
    }
    fn send<'a>(
        &'a self,
        db: &'a mut Db,
        recipient: Recipient<'a>,
        alert: &'a Alert,
    ) -> DeliveryFuture<'a> {
        Box::pin(async move {
            let account = match db.get().await {
                Ok(client) => {
                    identity::standing(&**client, recipient.tenant(), recipient.user()).await
                }
                Err(error) => Err(error.into()),
            };
            let account = match account {
                Ok(identity::Standing::Live(account)) => account,
                Ok(_) => return Delivery::Refused("no_live_account"),
                Err(_) => return Delivery::Retry("account_not_read"),
            };
            let Ok(letter) = self.letter(alert) else {
                return Delivery::Refused("email_not_written");
            };
            self.post(
                db,
                recipient.tenant(),
                &account.name,
                &account.email,
                &letter,
            )
            .await
        })
    }
}
