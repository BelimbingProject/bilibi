//! The signed-in account's notifications:
//! persistence for the `base/notifications` boundary, the reads the bell and
//! `/notifications` render, and the read operations. Every read and write is
//! the sealed actor's own: no call names another account's notifications.
//!
//! Delivery is process-local and recipient-scoped: a committed write wakes the
//! mounted live states of exactly the accounts it touched, through
//! [`Notifications::subscribe`]. Web drops a wake addressed to anyone else.
//! A recipient who turned a channel on also gets it there (`crate::alerts`).
use bilibi_database::{Change, Error, MutationTransaction, Result as DbResult};
use bilibi_notifications::Notice;
use bilibi_queue::Queue;
use bilibi_security::Scope;
use bilibi_ui::page::{self, Subscription};
use serde_json::json;
use std::{sync::Arc, time::SystemTime};
use tokio::sync::broadcast;
use tokio_postgres::{GenericClient, Row};

/// The `/notifications` filter tabs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    All,
    Unread,
    Read,
}
impl Status {
    pub const KEYS: [&'static str; 3] = ["all", "unread", "read"];
    pub fn parse(value: &str) -> Self {
        match value {
            "unread" => Self::Unread,
            "read" => Self::Read,
            _ => Self::All,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unread => "unread",
            Self::Read => "read",
        }
    }
    fn clause(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Unread => " AND read_at IS NULL",
            Self::Read => " AND read_at IS NOT NULL",
        }
    }
}

/// One stored notification as its recipient sees it.
#[derive(Clone, Debug)]
pub struct Item {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub body: String,
    /// Only a link that is still a local path; stored data is not trusted.
    pub url: Option<String>,
    pub icon: Option<String>,
    pub read: bool,
    pub created_at: SystemTime,
}
const COLUMNS: &str = "id,type,title,body,url,icon,read_at IS NOT NULL,created_at";
fn item(row: &Row) -> Item {
    Item {
        id: row.get(0),
        kind: row.get(1),
        title: row.get(2),
        body: row.get(3),
        url: row
            .get::<_, Option<String>>(4)
            .filter(|url| bilibi_notifications::local_path(url)),
        icon: row.get(5),
        read: row.get(6),
        created_at: row.get(7),
    }
}

/// The in-process fan-out the live pages and the bell subscribe to.
#[derive(Clone)]
pub struct Notifications {
    tx: broadcast::Sender<page::Change>,
    /// Where a recipient's other channels are queued.
    pub(crate) queue: Arc<Queue>,
}
impl Notifications {
    pub(crate) fn new(queue: Arc<Queue>) -> Self {
        let (tx, _) = broadcast::channel(128);
        Self { tx, queue }
    }
    pub fn subscribe(&self) -> Subscription {
        Subscription {
            receiver: self.tx.subscribe(),
        }
    }
    /// After commit only. A send with no live subscriber is not a failure.
    pub fn changed(&self, tenant: i64, users: &[i64]) {
        for user in users {
            let _ = self.tx.send(page::Change {
                tenant,
                user: Some(*user),
            });
        }
    }
}

pub async fn unread(client: &impl GenericClient, scope: &Scope) -> DbResult<i64> {
    count(client, scope, Status::Unread).await
}

/// The unread total and newest `limit` notifications from one snapshot.
pub(crate) async fn unread_and_recent(
    client: &impl GenericClient,
    scope: &Scope,
    limit: i64,
) -> DbResult<(i64, Vec<Item>)> {
    if !(1..=300).contains(&limit) {
        return Err(Error::Invalid);
    }
    let rows = client
        .query(
            "WITH unread AS (
                SELECT count(*)::bigint AS total
                FROM notifications
                WHERE tenant_id=$1 AND user_id=$2 AND read_at IS NULL
            ),
            recent AS (
                SELECT id,type,title,body,url,icon,read_at IS NOT NULL AS read,created_at
                FROM notifications
                WHERE tenant_id=$1 AND user_id=$2
                ORDER BY created_at DESC,id DESC
                LIMIT $3
            )
            SELECT u.total,r.id,r.type,r.title,r.body,r.url,r.icon,r.read,r.created_at
            FROM unread u
            LEFT JOIN recent r ON true
            ORDER BY r.created_at DESC NULLS LAST,r.id DESC NULLS LAST",
            &[&scope.tenant(), &scope.user(), &limit],
        )
        .await?;
    let total = rows.first().map_or(0, |row| row.get(0));
    let items = rows
        .iter()
        .filter_map(|row| {
            row.get::<_, Option<i64>>(1).map(|id| Item {
                id,
                kind: row.get(2),
                title: row.get(3),
                body: row.get(4),
                url: row
                    .get::<_, Option<String>>(5)
                    .filter(|url| bilibi_notifications::local_path(url)),
                icon: row.get(6),
                read: row.get(7),
                created_at: row.get(8),
            })
        })
        .collect();
    Ok((total, items))
}

pub async fn count(client: &impl GenericClient, scope: &Scope, status: Status) -> DbResult<i64> {
    let sql = format!(
        "SELECT count(*) FROM notifications WHERE tenant_id=$1 AND user_id=$2{}",
        status.clause()
    );
    Ok(client
        .query_one(&sql, &[&scope.tenant(), &scope.user()])
        .await?
        .get(0))
}

/// The agent keeps the requested offset. The inbox moves an out-of-range
/// request to the last matching page, or to page one if no rows match.
pub(crate) enum PageRequest {
    Agent,
    Inbox(Status),
}

pub(crate) struct Page {
    pub items: Vec<Item>,
    pub total: i64,
    pub unread: Option<i64>,
    pub offset: i64,
}

/// Reads the rows and matching total from one snapshot, even on an empty page.
/// For the inbox, the same snapshot supplies the unread count and the offset
/// used by both the row query and the pager.
pub(crate) async fn page(
    client: &impl GenericClient,
    scope: &Scope,
    request: PageRequest,
    limit: i64,
    offset: i64,
) -> DbResult<Page> {
    if !(1..=300).contains(&limit) || offset < 0 {
        return Err(Error::Invalid);
    }
    let (status, start, unread) = match request {
        PageRequest::Agent => (Status::All, "$4::bigint", "NULL::bigint"),
        PageRequest::Inbox(status) => {
            // Reuse the filtered count on Unread. Otherwise the badge can use
            // the partial unread index independently of the filtered count.
            let unread = match status {
                Status::Unread => "count(*)",
                _ => "(SELECT count(*) FROM notifications WHERE tenant_id=$1 AND user_id=$2 AND read_at IS NULL)",
            };
            (
                status,
                "LEAST($4::bigint, GREATEST(c.total - 1, 0) / $3 * $3)",
                unread,
            )
        }
    };
    let sql = format!(
        "WITH counted AS (
            SELECT count(*) AS total, {unread} AS unread
            FROM notifications WHERE tenant_id=$1 AND user_id=$2{clause}
        )
        SELECT p.*,c.total,c.unread,bounds.page_offset
        FROM counted c
        CROSS JOIN LATERAL (VALUES ({start})) bounds(page_offset)
        LEFT JOIN LATERAL (
            SELECT {COLUMNS} FROM notifications
            WHERE tenant_id=$1 AND user_id=$2{clause}
            ORDER BY created_at DESC,id DESC
            LIMIT $3 OFFSET bounds.page_offset
        ) p ON true
        ORDER BY p.created_at DESC,p.id DESC",
        clause = status.clause(),
    );
    let rows = client
        .query(&sql, &[&scope.tenant(), &scope.user(), &limit, &offset])
        .await?;
    let counts = rows.first().ok_or(Error::Internal)?;
    Ok(Page {
        total: counts.get("total"),
        unread: counts.get("unread"),
        offset: counts.get("page_offset"),
        items: rows
            .iter()
            .filter(|row| row.get::<_, Option<i64>>(0).is_some())
            .map(item)
            .collect(),
    })
}

/// Newest first, `limit` rows from `offset`.
pub async fn list(
    client: &impl GenericClient,
    scope: &Scope,
    status: Status,
    limit: i64,
    offset: i64,
) -> DbResult<Vec<Item>> {
    if !(1..=300).contains(&limit) || offset < 0 {
        return Err(Error::Invalid);
    }
    let sql = format!(
        "SELECT {COLUMNS} FROM notifications WHERE tenant_id=$1 AND user_id=$2{} ORDER BY created_at DESC,id DESC LIMIT $3 OFFSET $4",
        status.clause()
    );
    let rows = client
        .query(&sql, &[&scope.tenant(), &scope.user(), &limit, &offset])
        .await?;
    Ok(rows.iter().map(item).collect())
}

pub(crate) async fn get(
    client: &impl GenericClient,
    scope: &Scope,
    id: i64,
) -> DbResult<Option<Item>> {
    Ok(client
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM notifications WHERE tenant_id=$1 AND user_id=$2 AND id=$3"
            ),
            &[&scope.tenant(), &scope.user(), &id],
        )
        .await?
        .as_ref()
        .map(item))
}

impl Notifications {
    /// One row per recipient, each refused unless it is an active account of
    /// the transaction's own tenant. The sink's half of the boundary, and the
    /// server-side reset command's, which has no sealed scope.
    pub(crate) async fn record_in_tenant(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        recipients: &[i64],
        notice: &Notice,
    ) -> DbResult<()> {
        if tx.context().tenant != tenant {
            return Err(Error::Forbidden);
        }
        self.record_rows(tx, tenant, recipients, None, notice).await
    }

    pub(crate) async fn notify_bootstrap_owner(
        &self,
        tx: &mut MutationTransaction<'_>,
        notice: &Notice,
    ) -> DbResult<()> {
        notice.validate()?;
        let row = tx
            .sql()
            .query_one(
                "SELECT tenant_id,user_id FROM user_bootstrap WHERE id=1 FOR SHARE",
                &[],
            )
            .await?;
        let tenant = row.get(0);
        let user = row.get(1);
        self.record_rows(tx, tenant, &[user], None, notice).await?;
        let notifications = self.clone();
        tx.after_commit(move || notifications.changed(tenant, &[user]));
        Ok(())
    }

    /// An alert the actor's AI bot sends to one account, stored with its
    /// sender. The caller checked who may send it and the hourly limit.
    pub(crate) async fn send_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        recipient: i64,
        notice: &Notice,
    ) -> DbResult<()> {
        let tenant = scope.tenant();
        self.record_rows(tx, tenant, &[recipient], Some(scope.user()), notice)
            .await?;
        let notifications = self.clone();
        tx.after_commit(move || notifications.changed(tenant, &[recipient]));
        Ok(())
    }

    async fn record_rows(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        recipients: &[i64],
        sent_by: Option<i64>,
        notice: &Notice,
    ) -> DbResult<()> {
        let users = recipients.to_vec();
        let recipients = users.clone();
        let email = notice.email;
        let notice = notice.clone();
        let ids: Vec<i64> = tx.mutate(move |sql| {
        Box::pin(async move {
            if eligible_accounts(sql, tenant, &recipients).await?.len() != recipients.len() {
                return Err(Error::NotFound);
            }
            let rows = sql
                .query(
                    "INSERT INTO notifications(tenant_id,user_id,type,title,body,url,icon,sent_by) SELECT $1,recipient,$3,$4,$5,$6,$7,$8 FROM unnest($2::bigint[]) recipient RETURNING id,user_id",
                    &[&tenant, &recipients, &notice.kind, &notice.title, &notice.body, &notice.url, &notice.icon, &sent_by],
                )
                .await?;
            let changes = rows
                .iter()
                .map(|row| Change {
                    kind: "notification".into(),
                    id: row.get(0),
                    old: json!({}),
                    new: json!({"recipient": row.get::<_, i64>(1), "tenant_id": tenant, "type": notice.kind, "title": notice.title}),
                })
                .collect();
            Ok((rows.iter().map(|row| row.get(0)).collect(), changes))
        })
    })
    .await?;
        self.queue_alerts(tx, tenant, &ids, &users, email).await
    }
}

async fn lock_read_state(sql: &tokio_postgres::Transaction<'_>, scope: &Scope) -> DbResult<()> {
    sql.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('core.user.notifications:' || $1::bigint::text || ':' || $2::bigint::text, 0))",
        &[&scope.tenant(), &scope.user()],
    )
    .await?;
    Ok(())
}

/// Marks one of the actor's own notifications read and returns it; one
/// already read is returned unchanged with no write. Another account's
/// notification is `NotFound`, never a hint that it exists.
pub(crate) async fn mark_read_in(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    notifications: &Notifications,
) -> DbResult<Item> {
    lock_read_state(tx.sql(), scope).await?;
    let (tenant, user) = (scope.tenant(), scope.user());
    let row = tx
        .sql()
        .query_opt(
            &format!("SELECT {COLUMNS} FROM notifications WHERE tenant_id=$1 AND user_id=$2 AND id=$3 FOR UPDATE"),
            &[&tenant, &user, &id],
        )
        .await?
        .ok_or(Error::NotFound)?;
    let found = item(&row);
    if found.read {
        return Ok(found);
    }
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.execute(
                "UPDATE notifications SET read_at=now() WHERE tenant_id=$1 AND user_id=$2 AND id=$3",
                &[&tenant, &user, &id],
            )
            .await?;
            Ok((
                (),
                vec![Change {
                    kind: "notification".into(),
                    id,
                    old: json!({"read": false}),
                    new: json!({"read": true}),
                }],
            ))
        })
    })
    .await?;
    let notifications = notifications.clone();
    tx.after_commit(move || notifications.changed(tenant, &[user]));
    Ok(Item {
        read: true,
        ..found
    })
}

/// Marks every unread notification of the actor read in one audited bulk
/// write, and returns how many changed.
pub(crate) async fn mark_all_read_in(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    notifications: &Notifications,
) -> DbResult<u64> {
    lock_read_state(tx.sql(), scope).await?;
    let (tenant, user) = (scope.tenant(), scope.user());
    // Lock the rows first so the bulk write changes exactly what was seen.
    let ids: Vec<i64> = tx
        .sql()
        .query(
            "SELECT id FROM notifications WHERE tenant_id=$1 AND user_id=$2 AND read_at IS NULL ORDER BY id FOR UPDATE",
            &[&tenant, &user],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let changed = tx
        .mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE notifications SET read_at=now() WHERE tenant_id=$1 AND user_id=$2 AND id=ANY($3)",
                    &[&tenant, &user, &ids],
                )
                .await?;
                let changes: Vec<_> = ids
                    .iter()
                    .map(|id| Change {
                        kind: "notification".into(),
                        id: *id,
                        old: json!({"read": false}),
                        new: json!({"read": true}),
                    })
                    .collect();
                Ok((changes.len() as u64, changes))
            })
        })
        .await?;
    let notifications = notifications.clone();
    tx.after_commit(move || notifications.changed(tenant, &[user]));
    Ok(changed)
}

async fn eligible_accounts(
    client: &dyn bilibi_security::ProofClient,
    tenant: i64,
    recipients: &[i64],
) -> DbResult<Vec<i64>> {
    Ok(client
        .query_opt(
            "SELECT ARRAY(SELECT id FROM users WHERE tenant_id=$1 AND id=ANY($2) AND deleted_at IS NULL AND status='active' ORDER BY id)",
            &[&tenant, &recipients],
        )
        .await?
        .ok_or(Error::Internal)?
        .get(0))
}

impl bilibi_notifications::NotificationSink for Notifications {
    fn record<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        recipients: &'a [i64],
        notice: &'a Notice,
    ) -> bilibi_notifications::RecordFuture<'a> {
        Box::pin(self.record_in_tenant(tx, scope.tenant(), recipients, notice))
    }
    fn installation_owner<'a>(
        &'a self,
        tx: &'a MutationTransaction<'_>,
    ) -> bilibi_notifications::OwnerFuture<'a> {
        Box::pin(async move {
            let tenant = tx.context().tenant;
            let Some(row) = tx
                .sql()
                .query_opt(
                    "SELECT user_id FROM user_bootstrap WHERE tenant_id=$1",
                    &[&tenant],
                )
                .await?
            else {
                return Ok(None);
            };
            let user: i64 = row.get(0);
            // The receipt names the owner; it is only a recipient while that
            // account is live and eligible.
            Ok(matches!(
                crate::identity::standing(tx.sql(), tenant, user).await?,
                crate::identity::Standing::Live(_)
            )
            .then_some(user))
        })
    }
    fn installation_owner_address<'a>(
        &'a self,
        tx: &'a MutationTransaction<'_>,
    ) -> bilibi_notifications::AddressFuture<'a> {
        Box::pin(async move {
            let Some(user) = self.installation_owner(tx).await? else {
                return Ok(None);
            };
            Ok(
                match crate::identity::standing(tx.sql(), tx.context().tenant, user).await? {
                    crate::identity::Standing::Live(account) => Some(account.email),
                    _ => None,
                },
            )
        })
    }
    fn committed(&self, tenant: i64, recipients: &[i64]) {
        self.changed(tenant, recipients);
    }
    fn chose<'a>(
        &'a self,
        client: &'a tokio_postgres::Client,
        tenant: i64,
        user: i64,
        channel: &'a str,
    ) -> bilibi_notifications::ChoseFuture<'a> {
        Box::pin(crate::alerts::chose(client, tenant, user, channel))
    }
    fn eligible<'a>(
        &'a self,
        tx: &'a MutationTransaction<'_>,
        recipients: &'a [i64],
    ) -> bilibi_notifications::EligibleFuture<'a> {
        Box::pin(eligible_accounts(tx.sql(), tx.context().tenant, recipients))
    }
    fn eligible_on<'a>(
        &'a self,
        client: &'a dyn bilibi_security::ProofClient,
        scope: &'a Scope,
        recipients: &'a [i64],
    ) -> bilibi_notifications::EligibleFuture<'a> {
        Box::pin(eligible_accounts(client, scope.tenant(), recipients))
    }
}
