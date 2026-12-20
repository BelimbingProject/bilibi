//! Platform feedback inbox shared by human users (status-bar quick modal) and
//! connected AI bots (`platform.feedback.submit`). All writes go through
//! `MutationBoundary` and stay private to the platform operator until triaged.
use bilibi_database::{Change, Db, Error, MutationBoundary, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::OnceLock;
use tokio::sync::broadcast;

pub const KINDS: &[&str] = &["bug", "friction", "idea"];
pub const STATUSES: &[&str] = &["new", "triaged", "promoted", "dismissed"];
pub const SOURCES: &[&str] = &["human", "agent"];

fn changes() -> &'static broadcast::Sender<bilibi_ui::page::Change> {
    static CHANGES: OnceLock<broadcast::Sender<bilibi_ui::page::Change>> = OnceLock::new();
    CHANGES.get_or_init(|| broadcast::channel(64).0)
}

/// Subscribe to feedback submissions and status changes for live inbox updates.
pub fn subscribe() -> bilibi_ui::page::Subscription {
    bilibi_ui::page::Subscription {
        receiver: changes().subscribe(),
    }
}

/// Wake open `/system/feedback` views after a feedback write commits.
pub fn notify(tenant: i64) {
    let _ = changes().send(bilibi_ui::page::Change { tenant, user: None });
}

#[derive(Clone, Debug)]
pub struct NewFeedback {
    pub source: String,
    pub actor_name: String,
    pub kind: String,
    pub area: String,
    pub summary: String,
    pub details: String,
    pub app_version: String,
}

#[derive(Clone, Debug)]
pub struct FeedbackEntry {
    pub id: i64,
    pub source: String,
    pub actor_name: String,
    /// The AI connection that sent it, when an AI did; NULL for people and
    /// for rows written before connections were recorded.
    pub actor_connection_id: Option<i64>,
    pub kind: String,
    pub area: String,
    pub summary: String,
    pub details: String,
    pub app_version: String,
    pub status: String,
    pub created_at: std::time::SystemTime,
}

pub async fn submit(
    db: &mut Db,
    boundary: &MutationBoundary,
    scope: &Scope,
    input: NewFeedback,
) -> Result<i64> {
    let source = input.source.trim().to_ascii_lowercase();
    if !SOURCES.contains(&source.as_str()) {
        return Err(Error::Invalid);
    }
    let kind = input.kind.trim().to_ascii_lowercase();
    if !KINDS.contains(&kind.as_str()) {
        return Err(Error::Invalid);
    }
    let summary = input.summary.trim().to_owned();
    if summary.is_empty() || summary.chars().count() > 200 {
        return Err(Error::Invalid);
    }
    let details = input.details.trim().chars().take(4000).collect::<String>();
    let area = input.area.trim().chars().take(200).collect::<String>();
    let actor_name = input
        .actor_name
        .trim()
        .chars()
        .take(120)
        .collect::<String>();
    let app_version = input
        .app_version
        .trim()
        .chars()
        .take(80)
        .collect::<String>();
    let tenant_id = scope.tenant();
    let user_id = scope.user();

    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(
            &mut *client,
            scope.mutation_context("platform.feedback.submit"),
        )
        .await?;
    let id = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_one(
                        "INSERT INTO base_feedback (tenant_id, user_id, source, actor_name, kind, area, summary, details, app_version) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
                        &[
                            &tenant_id,
                            &user_id,
                            &source,
                            &actor_name,
                            &kind,
                            &area,
                            &summary,
                            &details,
                            &app_version,
                        ],
                    )
                    .await?;
                let id: i64 = row.get(0);
                let change = Change {
                    kind: "platform_feedback".into(),
                    id,
                    old: Value::Null,
                    new: json!({
                        "source": source,
                        "kind": kind,
                        "area": area,
                        "summary": summary,
                    }),
                };
                Ok((id, vec![change]))
            })
        })
        .await?;
    let wake_tenant = bilibi_tenancy::platform_operator(tx.sql())
        .await?
        .map_or(tenant_id, |operator| operator.id);
    tx.after_commit(move || notify(wake_tenant));
    tx.commit().await?;
    Ok(id)
}

pub async fn list(
    db: &mut Db,
    status: &str,
    source: &str,
    search: &str,
    limit: i64,
    offset: i64,
) -> Result<(Vec<FeedbackEntry>, u64)> {
    let client = db.get().await?;
    let query = format!(
        "%{}%",
        search
            .trim()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let total: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM base_feedback \
             WHERE ($1 = '' OR status = $1 OR ($1 = 'triaged' AND status = 'promoted')) \
               AND ($2 = '' OR source = $2) \
               AND ($3 = '%%' OR summary ILIKE $3 OR details ILIKE $3 OR area ILIKE $3 OR actor_name ILIKE $3)",
            &[&status, &source, &query],
        )
        .await?
        .get(0);
    let rows = client
        .query(
            "SELECT id, source, actor_name, actor_connection_id, kind, area, summary, details, app_version, status, created_at \
             FROM base_feedback \
             WHERE ($1 = '' OR status = $1 OR ($1 = 'triaged' AND status = 'promoted')) \
               AND ($2 = '' OR source = $2) \
               AND ($3 = '%%' OR summary ILIKE $3 OR details ILIKE $3 OR area ILIKE $3 OR actor_name ILIKE $3) \
             ORDER BY id DESC LIMIT $4 OFFSET $5",
            &[&status, &source, &query, &limit, &offset],
        )
        .await?;
    let entries = rows
        .into_iter()
        .map(|row| FeedbackEntry {
            id: row.get(0),
            source: row.get(1),
            actor_name: row.get(2),
            actor_connection_id: row.get(3),
            kind: row.get(4),
            area: row.get(5),
            summary: row.get(6),
            details: row.get(7),
            app_version: row.get(8),
            status: row.get(9),
            created_at: row.get(10),
        })
        .collect();
    Ok((entries, total.max(0) as u64))
}

pub async fn set_status(
    db: &mut Db,
    boundary: &MutationBoundary,
    scope: &Scope,
    id: i64,
    status: &str,
) -> Result<()> {
    let next = status.trim().to_ascii_lowercase();
    if id < 1 || !STATUSES.contains(&next.as_str()) {
        return Err(Error::Invalid);
    }
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(
            &mut *client,
            scope.mutation_context("platform.feedback.triage"),
        )
        .await?;
    tx.mutate(move |sql| {
        Box::pin(async move {
            let row = sql
                .query_opt("SELECT status FROM base_feedback WHERE id = $1", &[&id])
                .await?
                .ok_or(Error::NotFound)?;
            let old_status: String = row.get(0);
            sql.execute(
                "UPDATE base_feedback SET status = $2 WHERE id = $1",
                &[&id, &next],
            )
            .await?;
            Ok((
                (),
                vec![Change {
                    kind: "platform_feedback".into(),
                    id,
                    old: json!({"status": old_status}),
                    new: json!({"status": next}),
                }],
            ))
        })
    })
    .await?;
    let wake_tenant = bilibi_tenancy::platform_operator(tx.sql())
        .await?
        .map_or(scope.tenant(), |operator| operator.id);
    tx.after_commit(move || notify(wake_tenant));
    tx.commit().await?;
    Ok(())
}
