//! Proves migration 013 on legacy data: the prior schema (migrations 001 to
//! 012) is built in a scratch schema inside a transaction that is rolled back,
//! filled with rows that hold every collision between a free tag and a shape
//! code, then migrated. Every row keeps its kind as its one shape tag, keeps
//! its free tags (a reserved code moves to `<code>-tag` with the same label),
//! and no row or membership is lost.
//!
//! BILIBI_UNIFORM_EVENTS=disposable DATABASE_URL=… cargo run -p bilibi-activity --example uniform-events-migration-walkthrough
use std::env;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const PRIOR: [&str; 12] = [
    include_str!("../migrations/001-activities.sql"),
    include_str!("../migrations/002-invitations.sql"),
    include_str!("../migrations/003-series.sql"),
    include_str!("../migrations/004-reminders.sql"),
    include_str!("../migrations/005-calendar-feeds.sql"),
    include_str!("../migrations/006-followups.sql"),
    include_str!("../migrations/007-rule-followups.sql"),
    include_str!("../migrations/008-logical-followups.sql"),
    include_str!("../migrations/009-watcher-followups.sql"),
    include_str!("../migrations/010-tags.sql"),
    include_str!("../migrations/011-todo-index.sql"),
    include_str!("../migrations/012-search.sql"),
];

const STUBS: &str = "
CREATE SCHEMA legacy_proof;
SET LOCAL search_path TO legacy_proof, public;
CREATE FUNCTION bilibi_searchable(text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT $1';
CREATE TABLE tenants (id bigint PRIMARY KEY);
CREATE TABLE users (tenant_id bigint NOT NULL, id bigint NOT NULL, PRIMARY KEY (tenant_id, id));
CREATE TABLE companies (tenant_id bigint NOT NULL, id bigint NOT NULL, PRIMARY KEY (tenant_id, id));
CREATE TABLE persons (tenant_id bigint NOT NULL, id bigint NOT NULL, PRIMARY KEY (tenant_id, id));
";
const PICKLISTS: &str = include_str!("../../../base/picklists/migrations/001-values.sql");
const MIGRATION: &str = include_str!("../migrations/013-uniform-events.sql");

/// (tenant, title, kind, free tags) of each legacy row; the first four are the
/// collisions a free tag can make with a shape code.
const ROWS: [(i64, &str, &str, &[&str]); 8] = [
    (1, "meeting tagged call", "meeting", &["call", "visit"]),
    (1, "note tagged meeting", "note", &["meeting"]),
    (1, "meeting tagged task", "meeting", &["task"]),
    (1, "note tagged note", "note", &["note"]),
    (1, "plain call", "call", &[]),
    (1, "plain task", "task", &["follow-up"]),
    (2, "other tenant meeting tagged call", "meeting", &["call"]),
    (2, "other tenant plain note", "note", &[]),
];

#[tokio::main]
async fn main() -> Result<()> {
    if env::var("BILIBI_UNIFORM_EVENTS").as_deref() != Ok("disposable") {
        return Err("Use BILIBI_UNIFORM_EVENTS=disposable with a migrated database".into());
    }
    let pool = bilibi_database_pool::pool(&env::var("DATABASE_URL")?)?;
    let unit = pool.open();
    let client = unit.get().await?;
    client.batch_execute("BEGIN").await?;
    let outcome = prove(client).await;
    client.batch_execute("ROLLBACK").await?;
    outcome?;
    println!("uniform events migration: kinds, free tags and counts kept");
    Ok(())
}

async fn prove(client: &tokio_postgres::Client) -> Result<()> {
    client.batch_execute(STUBS).await?;
    client.batch_execute(PICKLISTS).await?;
    for sql in PRIOR {
        client.batch_execute(sql).await?;
    }
    client
        .batch_execute(
            "INSERT INTO tenants VALUES (1), (2);
             INSERT INTO users VALUES (1, 1), (2, 1);
             INSERT INTO companies VALUES (1, 1), (2, 1);
             INSERT INTO base_picklist_values (tenant_id, list, code, label, position, hint)
             VALUES (1, 'core.activity.tags', 'meeting', 'Meeting', 1, NULL),
                    (1, 'core.activity.tags', 'call', 'Phone call', 2, 'Spoke by phone'),
                    (1, 'core.activity.tags', 'visit', 'Visit', 3, NULL),
                    (1, 'core.activity.tags', 'follow-up', 'Follow-up', 4, NULL),
                    (2, 'core.activity.tags', 'call', 'Call', 1, NULL)",
        )
        .await?;
    for (tenant, title, kind, tags) in ROWS {
        let (status, priority, direction, times) = match kind {
            "call" => ("held", None, Some("outbound"), true),
            "meeting" => ("scheduled", None, None, true),
            "task" => ("not_started", Some("medium"), None, false),
            _ => ("", None, None, false),
        };
        let status = (!status.is_empty()).then_some(status);
        let id: i64 = client
            .query_one(
                "INSERT INTO core_activities (tenant_id, company_id, kind, subject, status, priority, direction, starts_at, ends_at, closed_at, assignee_user_id, created_by)
                 VALUES ($1, 1, $2, $3, $4, $5, $6,
                         CASE WHEN $7 THEN '2026-01-01T09:00Z'::timestamptz END,
                         CASE WHEN $7 THEN '2026-01-01T10:00Z'::timestamptz END,
                         CASE WHEN $4 = 'held' THEN now() END, 1, 1) RETURNING id",
                &[&tenant, &kind, &title, &status, &priority, &direction, &times],
            )
            .await?
            .get(0);
        for tag in tags {
            client
                .execute(
                    "INSERT INTO core_activity_tags (tenant_id, activity_id, code) VALUES ($1, $2, $3)",
                    &[&tenant, &id, tag],
                )
                .await?;
        }
    }
    let rows_before: i64 = client
        .query_one("SELECT count(*) FROM core_activities", &[])
        .await?
        .get(0);
    let memberships_before: i64 = client
        .query_one("SELECT count(*) FROM core_activity_tags", &[])
        .await?
        .get(0);

    client.batch_execute(MIGRATION).await?;

    let rows_after: i64 = client
        .query_one("SELECT count(*) FROM core_activities", &[])
        .await?
        .get(0);
    assert_eq!(rows_before, rows_after, "no row is lost");
    let memberships_after: i64 = client
        .query_one("SELECT count(*) FROM core_activity_tags", &[])
        .await?
        .get(0);
    assert_eq!(
        memberships_after,
        memberships_before + rows_after,
        "every free tag stays and every row gains its one shape tag"
    );
    for (tenant, title, kind, tags) in ROWS {
        let held: Vec<String> = client
            .query(
                "SELECT t.code FROM core_activity_tags t JOIN core_activities a ON a.tenant_id = t.tenant_id AND a.id = t.activity_id
                 WHERE a.tenant_id = $1 AND a.subject = $2 ORDER BY t.code",
                &[&tenant, &title],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let mut expected: Vec<String> = tags
            .iter()
            .map(|tag| match *tag {
                "call" | "meeting" | "task" | "note" => format!("{tag}-tag"),
                other => other.to_owned(),
            })
            .collect();
        expected.push(kind.to_owned());
        expected.sort();
        assert_eq!(held, expected, "{title}: its kind and its free tags");
        let shapes = held
            .iter()
            .filter(|code| ["call", "meeting", "task", "note"].contains(&code.as_str()))
            .count();
        assert_eq!(shapes, 1, "{title}: exactly one shape tag");
    }
    async fn label(client: &tokio_postgres::Client, tenant: i64, code: &str) -> Result<String> {
        Ok(client
            .query_one(
                "SELECT label || '/' || COALESCE(hint, '') FROM base_picklist_values WHERE tenant_id = $1 AND list = 'core.activity.tags' AND code = $2",
                &[&tenant, &code],
            )
            .await?
            .get(0))
    }
    assert_eq!(
        label(client, 1, "call-tag").await?,
        "Phone call/Spoke by phone"
    );
    assert_eq!(label(client, 1, "meeting-tag").await?, "Meeting/");
    assert_eq!(label(client, 1, "task-tag").await?, "Task/");
    assert_eq!(label(client, 1, "note-tag").await?, "Note/");
    assert_eq!(label(client, 2, "call-tag").await?, "Call/");
    Ok(())
}
