//! Service walkthrough on a disposable migrated database.
//! Prints outcomes and checks the slugs from concurrent creations.
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_module_registry::Services;
use bilibi_security::Scope;
use bilibi_user::{database_queries::*, UserService};

async fn run(
    db: &mut Db,
    service: &QueryService,
    scope: &Scope,
    label: &str,
    sql: &str,
    options: ConsoleOptions,
    page: i64,
    per_page: i64,
) -> Result<()> {
    let answer = service
        .execute(
            db,
            scope,
            ConsoleRequest {
                sql,
                name: Some(label),
                page,
                per_page,
            },
            &options,
            None,
        )
        .await?;
    println!(
        "{label}: {:?}; result={:?}; audit={}",
        answer.outcome, answer.result, answer.action_id
    );
    Ok(())
}
#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_QUERY_DEMO").as_deref() != Ok("yes") {
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let modules = bilibi_module_registry::discover()?;
    let mut services = Services::default();
    services.provide(
        "bootstrap.independent",
        std::sync::Arc::new(pool.independent()),
    )?;
    services.provide(
        "bootstrap.background",
        std::sync::Arc::new(pool.background()),
    )?;
    services.provide(
        "bootstrap.composition",
        std::sync::Arc::new(bilibi_web::composition()),
    )?;
    services.install(&modules)?;
    let queries = services.get::<QueryService>("core/user.database_queries")?;
    let users = services.get::<UserService>("core/user.accounts")?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    // Explicit disposable fixture setup, never a production operator shortcut.
    client.execute("INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT(singleton) DO UPDATE SET tenant_id=1", &[]).await?;
    for (tenant, email) in [
        (1_i64, "admin@example.test"),
        (1, "manager@example.test"),
        (2, "manager@other.example.test"),
    ] {
        client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) SELECT u.tenant_id,u.id,$3,true FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND i.email=$2 ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true", &[&tenant,&email,&LIST]).await?;
    }
    let mut scopes = Vec::new();
    let mut tokens = Vec::new();
    for email in [
        "admin@example.test",
        "manager@example.test",
        "manager@other.example.test",
    ] {
        let login = users
            .login(db, email, "bilibi-dev")
            .await
            .map_err(|_| bilibi_database::Error::Unauthorized)?;
        scopes.push(users.sessions.check(&**client, &login.token).await?);
        tokens.push(login.token);
    }
    let actor = &scopes[0];
    // A session row keeps only its token's digest (#533): nothing is stored
    // under the cookie value, and the stored id is no cookie.
    let digest = bilibi_session::session_id(&tokens[0]);
    for (label, id) in [("the token", &tokens[0]), ("its digest", &digest)] {
        let rows: i64 = client
            .query_one("SELECT count(*) FROM sessions WHERE id=$1", &[id])
            .await?
            .get(0);
        println!("session rows stored under {label}: {rows}");
    }
    println!(
        "stored id presented as a cookie: {:?}",
        users
            .sessions
            .check(&**client, &digest)
            .await
            .map(|scope| scope.user())
    );
    let input = QueryInput {
        name: "C9 owned report".into(),
        sql_query: "SELECT :minimum::int AS minimum, :minimum::int + 1 AS next".into(),
        description: "A named-parameter query".into(),
    };
    let first = queries.create(db, actor, &input).await.map_err(|e| {
        println!("create: {e}");
        Error::Internal
    })?;
    println!("created: {first:?}");
    // The child units need the pool slot while the parent waits for them.
    db.release();
    let (a, b) = tokio::join!(
        tokio::spawn({
            let mut db = pool.open();
            let queries = queries.clone();
            let input = input.clone();
            let actor = (*actor).clone();
            async move { queries.create(&mut db, &actor, &input).await }
        }),
        tokio::spawn({
            let mut db = pool.open();
            let queries = queries.clone();
            let input = input.clone();
            let actor = (*actor).clone();
            async move { queries.create(&mut db, &actor, &input).await }
        })
    );
    let a = a
        .map_err(|_| Error::Internal)?
        .expect("first query was saved");
    let b = b
        .map_err(|_| Error::Internal)?
        .expect("second query was saved");
    assert_ne!(a.slug, b.slug);
    assert_ne!(a.slug, first.slug);
    assert_ne!(b.slug, first.slug);
    println!("concurrent same-name creations: {a:?} / {b:?}");
    println!(
        "list: {:?}",
        queries.list(db, actor, &ListQuery::default()).await
    );
    let mut changed = first.input();
    changed.description = "Updated description".into();
    let updated = queries
        .update(
            db,
            actor,
            QueryKey::Slug(&first.slug),
            first.version,
            &changed,
        )
        .await;
    println!("updated: {updated:?}");
    println!(
        "stale update: {:?}",
        queries
            .update(db, actor, QueryKey::Id(first.id), first.version, &changed)
            .await
    );
    let duplicate = queries.duplicate(db, actor, QueryKey::Id(first.id)).await;
    println!("duplicate: {duplicate:?}");
    if let Ok(duplicate) = duplicate {
        let actor_delete = actor
            .clone()
            .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(&duplicate.name));
        println!(
            "delete duplicate: {:?}",
            queries
                .delete(
                    db,
                    &actor_delete,
                    QueryKey::Id(duplicate.id),
                    duplicate.version
                )
                .await
        );
    }
    println!(
        "foreign owner get: {:?}",
        queries.get(db, &scopes[1], QueryKey::Id(first.id)).await
    );
    println!(
        "foreign tenant get: {:?}",
        queries.get(db, &scopes[2], QueryKey::Id(first.id)).await
    );
    println!(
        "invalid blank: {:?}",
        queries.create(db, actor, &QueryInput::default()).await
    );
    let options = ConsoleOptions {
        parameters: [("minimum".into(), Some("41".into()))].into(),
        ..Default::default()
    };
    run(
        db,
        &queries,
        actor,
        "bound integer",
        &first.sql_query,
        options,
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "duplicate column names",
        "SELECT 1 AS x, 2 AS x",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "page sorted",
        "SELECT generate_series(1,7) AS n",
        ConsoleOptions {
            order_by: Some("n".into()),
            descending: true,
            ..Default::default()
        },
        2,
        3,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "row cap",
        "SELECT generate_series(1,1002) AS n",
        ConsoleOptions::default(),
        2,
        5000,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "overflow page",
        "SELECT 1",
        ConsoleOptions::default(),
        i64::MAX,
        1000,
    )
    .await?;
    run(db, &queries, actor, "parameter lexical contexts", "SELECT :real::int AS n, ':ignored' AS s, $$:ignored$$ AS d, E'quote\\\':ignored' AS e, 1 AS \":ignored\" /* outer /* :ignored */ :ignored */ -- :ignored\n", ConsoleOptions { parameters: [("real".into(),Some("7".into()))].into(), ..Default::default() }, 1, 25).await?;
    run(
        db,
        &queries,
        actor,
        "parameter injection",
        "SELECT :value::text AS value",
        ConsoleOptions {
            parameters: [("value".into(), Some("'; DELETE FROM users; --".into()))].into(),
            ..Default::default()
        },
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "empty",
        "",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "statement",
        "DELETE FROM users",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "keyword",
        "WITH changed AS (DELETE FROM users RETURNING id) SELECT * FROM changed",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    // The sessions table stays out of the console however it is named; a
    // near name, or the word in a literal, is not refused.
    for (label, sql) in [
        (
            "hidden table",
            "SELECT id, csrf, tenant_id, user_id FROM sessions",
        ),
        ("hidden table quoted", "SELECT * FROM public.\"sessions\""),
        (
            "hidden table unicode name",
            "SELECT * FROM U&\"\\0073essions\"",
        ),
        (
            "hidden table through text",
            "SELECT query_to_xml('SELECT * FROM sess' || 'ions', true, false, '')",
        ),
        (
            "hidden table through a schema dump",
            "SELECT schema_to_xml('public', true, false, '')",
        ),
        (
            "near name allowed",
            "SELECT count(*) AS sign_ins FROM session_sign_ins",
        ),
        ("word in a literal allowed", "SELECT 'sessions' AS word"),
    ] {
        run(
            db,
            &queries,
            actor,
            label,
            sql,
            ConsoleOptions::default(),
            1,
            25,
        )
        .await?;
    }
    run(
        db,
        &queries,
        actor,
        "syntax failure",
        "SELECT FROM",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "multi statement",
        "SELECT 1; SELECT 2",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "missing parameter is NULL",
        "SELECT :missing::text AS value",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "invalid integer parameter",
        "SELECT :value::int",
        ConsoleOptions {
            parameters: [("value".into(), Some("PRIVATE_BOUND_VALUE".into()))].into(),
            ..Default::default()
        },
        1,
        25,
    )
    .await?;
    // A fixture function hides writes from the advisory text guard: PostgreSQL
    // itself must refuse it, leaving the sentinel count unchanged.
    client.batch_execute("CREATE TABLE IF NOT EXISTS c9_sentinel(value text); CREATE OR REPLACE FUNCTION c9_attempt_write() RETURNS int LANGUAGE plpgsql AS $$ BEGIN INSERT INTO c9_sentinel VALUES ('should not persist'); RETURN 1; END $$; CREATE OR REPLACE FUNCTION c9_read_value() RETURNS text LANGUAGE sql AS $$ SELECT 'PRIVATE_RESULT_VALUE'::text $$;").await?;
    run(
        db,
        &queries,
        actor,
        "DB refused hidden write",
        "SELECT c9_attempt_write()",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    println!(
        "sentinel rows: {}",
        client
            .query_one("SELECT count(*) FROM c9_sentinel", &[])
            .await?
            .get::<_, i64>(0)
    );
    // A session advisory lock outlives a rolled-back read-only transaction.
    // The console closes its connection after each command (#575), so the
    // lock every audited commit takes is free again once the command ends.
    run(
        db,
        &queries,
        actor,
        "session advisory lock",
        "SELECT pg_advisory_lock(841332, base_audit_chain_key('actions', 1))",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    let mut free = false;
    for _ in 0..50 {
        free = client
            .query_one(
                "SELECT pg_try_advisory_xact_lock(841332, base_audit_chain_key('actions', 1))",
                &[],
            )
            .await?
            .get(0);
        if free {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    println!("audit chain lock free after the console command: {free}");
    if !free {
        return Err(Error::Internal);
    }
    run(
        db,
        &queries,
        actor,
        "result never audited",
        "SELECT c9_read_value()",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    client.execute("UPDATE principal_capabilities SET is_allowed=false WHERE tenant_id=1 AND user_id=$1 AND capability=$2", &[&scopes[1].user(), &LIST]).await?;
    run(
        db,
        &queries,
        &scopes[1],
        "capability denied",
        "SELECT 1",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        &scopes[2],
        "non operator",
        "SELECT 1",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "connection terminated",
        "SELECT pg_terminate_backend(pg_backend_pid())",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "numeric precision",
        "SELECT 9007199254740993.123456789::numeric AS precise",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    run(
        db,
        &queries,
        actor,
        "large numeric",
        "SELECT 1e309::numeric AS huge",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    client
        .execute(
            "UPDATE users SET status='inactive' WHERE tenant_id=$1 AND id=$2",
            &[&scopes[1].tenant(), &scopes[1].user()],
        )
        .await?;
    run(
        db,
        &queries,
        &scopes[1],
        "inactive actor",
        "SELECT 1",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    client
        .execute(
            "UPDATE users SET status='active' WHERE tenant_id=$1 AND id=$2",
            &[&scopes[1].tenant(), &scopes[1].user()],
        )
        .await?;
    run(
        db,
        &queries,
        actor,
        "timeout",
        "SELECT pg_sleep(11)",
        ConsoleOptions::default(),
        1,
        25,
    )
    .await?;
    // Audit failure is fail-closed for both saved writes and console answers.
    client.batch_execute("CREATE FUNCTION c9_refuse_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture audit refusal'; END $$; CREATE TRIGGER c9_refuse_audit BEFORE INSERT ON base_audit_actions FOR EACH ROW EXECUTE FUNCTION c9_refuse_audit();").await?;
    println!(
        "audit-refused save: {:?}",
        queries
            .create(
                db,
                actor,
                &QueryInput {
                    name: "Must roll back".into(),
                    sql_query: "SELECT 1".into(),
                    ..Default::default()
                }
            )
            .await
    );
    println!(
        "audit-refused execute: {:?}",
        queries
            .execute(
                db,
                actor,
                ConsoleRequest {
                    sql: "SELECT 1",
                    name: Some("Audit failure"),
                    page: 1,
                    per_page: 25
                },
                &ConsoleOptions::default(),
                None
            )
            .await
    );
    client
        .batch_execute(
            "DROP TRIGGER c9_refuse_audit ON base_audit_actions; DROP FUNCTION c9_refuse_audit();",
        )
        .await?;
    println!(
        "rolled-back saved rows: {}",
        client
            .query_one(
                "SELECT count(*) FROM user_database_queries WHERE name='Must roll back'",
                &[]
            )
            .await?
            .get::<_, i64>(0)
    );
    for row in client.query("SELECT event,payload::text FROM base_audit_actions WHERE event LIKE 'database_query.%' ORDER BY id", &[]).await? {
        println!("audit {} {}", row.get::<_,String>(0), row.get::<_,String>(1));
    }
    println!("audit private-value matches: {}", client.query_one("SELECT count(*) FROM base_audit_actions WHERE payload::text LIKE '%PRIVATE_BOUND_VALUE%' OR payload::text LIKE '%PRIVATE_RESULT_VALUE%'", &[]).await?.get::<_,i64>(0));
    Ok(())
}
