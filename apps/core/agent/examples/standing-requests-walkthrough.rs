//! Exercise weekly requests through the tenant schedule and the chat transport.
use bilibi_agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_agent_api::{
    page::{Call, PageContracts},
    ChatNextInput, ChatTransport,
};
use bilibi_database::Db;
use bilibi_queue::{Config, Executor};
use bilibi_schedule::Schedule;
use bilibi_tenancy::Scope;
use serde_json::json;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn sweep(db: &mut Db, schedule: &Schedule, owner: &Scope) -> Result<()> {
    let job = schedule
        .run_now_for_tenant(
            db.get_mut().await?,
            owner,
            "core/agent.standing_requests",
            jiff::Timestamp::now(),
        )
        .await?
        .map_err(|reason| reason.as_str())?
        .job
        .id();
    for _ in 0..300 {
        let state: String = db
            .get()
            .await?
            .query_one(
                "SELECT state FROM base_queue_jobs WHERE tenant_id=2 AND id=$1",
                &[&job],
            )
            .await?
            .get(0);
        if state == "completed" {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("Saved requests did not finish".into())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_REQUESTS").as_deref() != Ok("yes") {
        return Err("Use a freshly migrated disposable database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let app = bilibi_web::App::new(&pool, "https://example.test")?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    let sessions = app
        .services
        .get::<bilibi_session::Sessions>(bilibi_session::SERVICE)?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let pages = app.services.get::<PageContracts>("base/agent_api.pages")?;
    let schedule = app.services.get::<Schedule>("base/schedule.store")?;
    let credential = uuid::Uuid::new_v4().to_string();
    let client = db.get().await?;
    client
        .execute(
            "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority)
         VALUES($1,2,5,'walkthrough',now()+interval '1 hour','portable')",
            &[&bilibi_session::session_id(&credential)],
        )
        .await?;
    client
        .batch_execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability)
         VALUES(2,5,'agent.chat.view'),(2,5,'admin.schedule.tenant.execute') ON CONFLICT DO NOTHING;
         INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
         VALUES('agent_chat.max_queued_per_connection',2,'tenant',2,'1',false);",
        )
        .await?;
    let owner = sessions.check(&**client, &credential).await?;
    assert!(owner.current_company().is_none());
    let start = access.start_device(&db, CLIENT_ID, "Weekly").await?;
    access
        .decide(&mut db, &owner, &start.user_code, Decision::Approve)
        .await?;
    let tokens = access
        .exchange(&mut db, CLIENT_ID, &start.device_code)
        .await?;
    let claims = access.authenticate(&db, &tokens.access_token, None).await?;
    let bot = access.seal(&mut db, &claims, "weekly", None).await?;
    access
        .start_conversation(&mut db, &owner, "@weekly Check   deliveries")
        .await
        .expect("fill the queue");
    let save = async |db: &mut Db, scope: &Scope, words: &str| -> Result<()> {
        pages
            .submit(
                db,
                &Call {
                    scope,
                    credential: &credential,
                    service: "core/agent.pages",
                    event: "save_request",
                    contract: "core.agent.standing_request.create",
                },
                json!({"connection_id":claims.connection,"text":words,"frequency":"weekly",
                  "weekday":1,"at_minute":540,"timezone":"Etc/UTC"}),
            )
            .await?;
        Ok(())
    };
    save(&mut db, &owner, "  Check unpaid invoices  ").await?;

    // A second request belongs to the new desk. The company later requires its own sign-in.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,100);
         UPDATE users SET last_desk_id=100 WHERE tenant_id=2 AND id=5;",
        )
        .await?;
    let at_desk = sessions.check(&**db.get().await?, &credential).await?;
    assert_eq!(at_desk.current_company().map(|c| c.get()), Some(100));
    save(&mut db, &at_desk, "Check orders").await?;
    db.get().await?.batch_execute(
        "WITH provider AS (
           INSERT INTO user_identity_providers(tenant_id,company_id,public_id,configured_by,method,enabled,enforce_sso)
           VALUES(2,100,'weekly-access',5,'oidc',true,true) RETURNING id)
         INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject)
         SELECT 2,id,100,5,'https://example.test','weekly' FROM provider;
         UPDATE core_agent_standing_requests SET next_run_at='2025-01-06 09:00Z' WHERE tenant_id=2 AND user_id=5;",
    ).await?;
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let workers = tokio::spawn(
        Executor::from_services(
            &app.services,
            &pool,
            Config {
                concurrency: 1,
                poll_interval: Duration::from_millis(25),
                ..Config::default()
            },
        )?
        .run(receiver),
    );
    sweep(&mut db, &schedule, &owner).await?;
    let rows = db.get().await?.query(
        "SELECT last_result, next_run_at='2025-01-06 09:00Z', retry_at>now(),
                conversation_id IS NULL AND message_id IS NULL AND uncollected_at IS NULL AND missed_at IS NULL
         FROM core_agent_standing_requests WHERE tenant_id=2 AND user_id=5 ORDER BY id", &[]
    ).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<_, String>(0), "queue_full");
    assert_eq!(rows[1].get::<_, String>(0), "company_unavailable");
    assert!(rows[1].get::<_, bool>(2));
    for row in &rows {
        assert!(row.get::<_, bool>(1), "the original occurrence stays due");
        assert!(row.get::<_, bool>(3), "no empty chat or reminder");
    }
    println!("Both requests keep the Monday due time without an empty chat or reminder.");
    let delivered = access
        .next(&mut db, &bot, ChatNextInput::default())
        .await
        .expect("collect the earlier message");
    let ack = delivered["messages"][0]["message_id"]
        .as_str()
        .ok_or("missing earlier message")?
        .to_owned();
    // Delivery alone does not free a slot. A hundred pending requests must
    // leave room in the sweep for a later company check.
    db.get().await?.batch_execute(
        "INSERT INTO core_agent_standing_requests
             (tenant_id,user_id,connection_id,request_text,frequency,at_minute,weekday,timezone,next_run_at,last_result)
         SELECT tenant_id,user_id,connection_id,'Other request',frequency,at_minute,weekday,timezone,next_run_at,last_result
         FROM core_agent_standing_requests CROSS JOIN generate_series(1,99)
         WHERE tenant_id=2 AND user_id=5 AND last_result='queue_full';
         UPDATE core_agent_standing_requests SET retry_at=now() WHERE tenant_id=2 AND company_id=100;",
    ).await?;
    sweep(&mut db, &schedule, &owner).await?;
    let checked: bool = db.get().await?.query_one(
        "SELECT retry_at>now() AND last_result='company_unavailable' FROM core_agent_standing_requests
         WHERE tenant_id=2 AND user_id=5 AND company_id=100", &[]
    ).await?.get(0);
    assert!(checked, "the company check got a turn");
    db.get().await?.execute(
        "DELETE FROM core_agent_standing_requests WHERE tenant_id=2 AND user_id=5 AND request_text='Other request'", &[]
    ).await?;
    println!("A full queue leaves a turn for another request.");
    access
        .next(
            &mut db,
            &bot,
            ChatNextInput {
                ack: vec![ack],
                ..Default::default()
            },
        )
        .await
        .expect("free one slot");
    sweep(&mut db, &schedule, &owner).await?;
    sweep(&mut db, &schedule, &owner).await?;
    let messages = access
        .next(&mut db, &bot, ChatNextInput::default())
        .await
        .expect("collect the weekly request");
    let messages = messages["messages"].as_array().ok_or("missing messages")?;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["scheduled"], json!(true));
    let text = messages[0]["text"].as_str().ok_or("missing text")?;
    assert!(text.starts_with("Check unpaid invoices"));
    assert!(text.contains("06 Jan 2025 at 09:00"));
    let advanced: bool = db
        .get()
        .await?
        .query_one(
            "SELECT next_run_at>now() AND last_run_at='2025-01-06 09:00Z' AND last_result='queued'
                    AND uncollected_at>now()-interval '1 hour' AND missed_at IS NULL
         FROM core_agent_standing_requests WHERE tenant_id=2 AND user_id=5 AND company_id IS NULL",
            &[],
        )
        .await?
        .get(0);
    assert!(advanced);
    println!("One weekly message arrived with its original date after acknowledgement.");
    let id = messages[0]["message_id"]
        .as_str()
        .ok_or("missing scheduled message")?;
    access
        .next(
            &mut db,
            &bot,
            ChatNextInput {
                ack: vec![id.to_owned()],
                ..Default::default()
            },
        )
        .await
        .expect("acknowledge the weekly request");
    db.get().await?.batch_execute(
        "UPDATE user_identity_providers SET enforce_sso=false WHERE tenant_id=2 AND company_id=100;
         UPDATE core_agent_standing_requests SET retry_at=now() WHERE tenant_id=2 AND company_id=100;",
    ).await?;
    sweep(&mut db, &schedule, &owner).await?;
    sweep(&mut db, &schedule, &owner).await?;
    let fresh_clock: bool = db
        .get()
        .await?
        .query_one(
            "SELECT uncollected_at>now()-interval '1 hour' AND missed_at IS NULL
         FROM core_agent_standing_requests WHERE tenant_id=2 AND user_id=5 AND company_id=100",
            &[],
        )
        .await?
        .get(0);
    assert!(fresh_clock);
    db.get().await?.batch_execute(
        "UPDATE core_agent_standing_requests SET uncollected_at='2026-01-01 09:00Z'
         WHERE tenant_id=2 AND user_id=5 AND company_id=100;
         UPDATE core_agent_chat_messages m
         SET status='not_delivered', ended_at=now(), failure_reason='The AI bot moved to another tenant.'
         FROM core_agent_standing_requests r
         WHERE r.tenant_id=2 AND r.user_id=5 AND r.company_id=100
           AND m.tenant_id=r.tenant_id AND m.id=r.message_id;",
    ).await?;
    sweep(&mut db, &schedule, &owner).await?;
    let kept_clock: bool = db
        .get()
        .await?
        .query_one(
            "SELECT uncollected_at='2026-01-01 09:00Z' AND last_result='queued'
         FROM core_agent_standing_requests WHERE tenant_id=2 AND user_id=5 AND company_id=100",
            &[],
        )
        .await?
        .get(0);
    assert!(kept_clock);
    let result = access
        .next(&mut db, &bot, ChatNextInput::default())
        .await
        .expect("collect the company request");
    let messages = result["messages"]
        .as_array()
        .ok_or("missing company request")?;
    assert_eq!(messages.len(), 1);
    let text = messages[0]["text"].as_str().ok_or("missing company text")?;
    assert!(text.starts_with("Check orders") && text.contains("06 Jan 2025 at 09:00"));
    println!("The next company check sends the pending request once access returns.");
    stop.send(true)?;
    workers.await??;
    Ok(())
}
