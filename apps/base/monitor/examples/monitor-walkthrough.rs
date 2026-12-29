//! Proves that a server problem reaches the owner's bell and email once, that
//! it clears, that a mail outage is mailed once mail works again, that a
//! server going down is mailed once, and that a failed backup is reported.
use bilibi_base::monitor::{open_problems, Answer, Memory, Monitor};
use bilibi_database::Db;
use bilibi_walkthrough_fixture::{set_instance_role, Checking};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const STUCK: &str = "Background jobs are stuck";
const NO_MAIL: &str = "Email cannot be sent";
const NO_BACKUP: &str = "The last backup failed";

async fn open(db: &Db) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(open_problems(&**db.get().await?).await?)
}

async fn count(client: &Checking, sql: &str) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(client.query_one(sql, &[]).await?.get(0))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_DISPOSABLE_MONITOR_DEMO").as_deref() != Ok("yes") {
        return Err("use a disposable migrated database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    // The installation owner, as `create-owner` records it.
    client.execute("INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id) VALUES(1,'Example Labs','Company 001','company_001','manager@example.test',1,1,1)", &[]).await?;
    set_instance_role(db, "development").await?;
    // A server install's folder, where the backup command records each try.
    let instance = std::path::PathBuf::from(std::env::var("BILIBI_INSTANCE_DIR")?);
    std::fs::create_dir_all(&instance)?;
    let origin = "https://walkthrough.localhost";
    let app = bilibi_web::App::new(&pool, origin)?;
    app.services
        .get::<bilibi_base::authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let mailer = app
        .services
        .get::<bilibi_mail::Mailer>(bilibi_mail::SERVICE)?;
    let mailbox = mailer.dev_mailbox().ok_or("unset MAIL_HOST")?;
    let mails = || -> Result<Vec<String>, bilibi_mail::Error> {
        mailbox
            .entries()?
            .iter()
            .map(|entry| mailbox.read(&entry.id))
            .collect()
    };
    let bell = "SELECT count(*) FROM notifications WHERE tenant_id=1 AND user_id=1 AND type='server.problem'";
    // The disk of the computer running this is not what is being proved.
    client.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('monitor.disk_free_percent',0,'global',0,to_jsonb(1),false)", &[]).await?;
    let mut monitor = Monitor::from_services(&app.services, origin)?;

    monitor.round(db).await?;
    assert!(
        open(db).await?.is_empty(),
        "a healthy server reports nothing"
    );

    let stuck = "INSERT INTO base_queue_jobs(tenant_id,worker_id,worker_module,args,actor_kind,actor_id,trace_id,max_attempts,available_at) VALUES(1,'walkthrough-stuck','base/monitor','{}','user',1,'walkthrough',1,now()-interval '1 hour')";
    client.execute(stuck, &[]).await?;
    monitor.round(db).await?;
    assert!(open(db).await?.is_empty(), "one bad run is not reported");
    monitor.round(db).await?;
    assert_eq!(open(db).await?, [STUCK]);
    monitor.round(db).await?;
    assert_eq!(count(&client, bell).await?, 1, "one bell notification");
    // No queue worker runs here, so what is in the mailbox did not wait for one.
    let sent = mails()?;
    assert_eq!(sent.len(), 1, "one email");
    assert!(sent[0].contains(STUCK) && sent[0].contains("manager@example.test"));
    println!("stuck job: one bell notification, one email");

    client
        .execute(
            "DELETE FROM base_queue_jobs WHERE worker_id='walkthrough-stuck'",
            &[],
        )
        .await?;
    monitor.round(db).await?;
    assert!(open(db).await?.is_empty());
    assert_eq!(
        count(&client, "SELECT count(*) FROM base_monitor_problems").await?,
        0
    );
    assert_eq!(mails()?.len(), 1, "clearing sends nothing");
    println!("stuck job gone: cleared quietly");

    // Off development with no mail server, nothing can be sent.
    set_instance_role(db, "production").await?;
    monitor.round(db).await?;
    monitor.round(db).await?;
    assert_eq!(open(db).await?, [NO_MAIL]);
    assert_eq!(mails()?.len(), 1, "nothing left while mail is off");
    set_instance_role(db, "development").await?;
    monitor.round(db).await?;
    assert!(open(db).await?.is_empty());
    let sent = mails()?;
    assert_eq!(sent.len(), 2, "the outage is reported once mail works");
    assert!(sent[0].contains(&format!("Fixed: {NO_MAIL}")));
    assert_eq!(
        count(&client, "SELECT count(*) FROM base_monitor_problems").await?,
        0
    );
    println!("mail outage: reported once mail worked again");

    let folder = std::env::temp_dir().join(format!("monitor-watch-{}", std::process::id()));
    let (data, runtime) = (folder.join("data"), folder.join("runtime"));
    std::fs::create_dir_all(&data)?;
    std::fs::create_dir_all(&runtime)?;
    let memory = Memory {
        data: &data,
        runtime: &runtime,
    };
    monitor.watched(db, memory, "example", Answer::Up).await?;
    monitor
        .watched(db, memory, "example", Answer::Silent)
        .await?;
    assert_eq!(mails()?.len(), 2, "one bad answer is not mailed");
    for _ in 0..2 {
        monitor
            .watched(db, memory, "example", Answer::Silent)
            .await?;
    }
    let sent = mails()?;
    assert_eq!(sent.len(), 3, "down is mailed once");
    assert!(sent[0].contains("The server is down") && sent[0].contains("manager@example.test"));
    monitor.watched(db, memory, "example", Answer::Up).await?;
    monitor.watched(db, memory, "example", Answer::Up).await?;
    let sent = mails()?;
    assert_eq!(sent.len(), 4, "back is mailed once");
    assert!(sent[0].contains("The server is back"));
    println!("server down: one email, one when it was back");

    client.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('monitor.email_owner',0,'global',0,to_jsonb(false),false)", &[]).await?;
    client.execute(stuck, &[]).await?;
    monitor.round(db).await?;
    monitor.round(db).await?;
    assert_eq!(open(db).await?, [STUCK]);
    assert_eq!(
        count(&client, bell).await?,
        3,
        "the bell still tells the owner"
    );
    assert_eq!(mails()?.len(), 4, "email switched off");
    println!("email switched off: bell only");
    monitor.watched(db, memory, "example", Answer::Up).await?;
    for _ in 0..2 {
        monitor
            .watched(db, memory, "example", Answer::NoDatabase)
            .await?;
    }
    assert_eq!(mails()?.len(), 4, "email switched off covers the watch too");
    std::fs::remove_dir_all(&folder)?;

    client
        .execute(
            "DELETE FROM base_queue_jobs WHERE worker_id='walkthrough-stuck'",
            &[],
        )
        .await?;
    monitor.round(db).await?;
    client
        .execute(
            "DELETE FROM base_settings WHERE key='monitor.email_owner'",
            &[],
        )
        .await?;
    let record = instance.join("backup.json");
    std::fs::write(&record, r#"{"last_try":{"ok":false}}"#)?;
    monitor.round(db).await?;
    monitor.round(db).await?;
    assert_eq!(open(db).await?, [NO_BACKUP]);
    let sent = mails()?;
    assert_eq!(sent.len(), 5, "one email");
    assert!(sent[0].contains("sudo bilibi backup instance"));
    // Removed, so this server has no nightly backup to report on.
    std::fs::remove_file(&record)?;
    monitor.round(db).await?;
    assert!(open(db).await?.is_empty());
    println!("failed backup: one email, cleared when it is gone");
    Ok(())
}
