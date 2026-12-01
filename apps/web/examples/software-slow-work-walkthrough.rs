use bilibi_base::software::{Software, MANAGE, SERVICE, VIEW};
use bilibi_database::Error;
use bilibi_database_pool::{pool_with, PoolLimits};
use bilibi_tenancy::Authentication;
use std::{io::Write, time::Duration};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = pool_with(
        &std::env::var("DATABASE_URL")?,
        PoolLimits {
            size: 1,
            wait: Duration::from_secs(2),
            independent: 2,
        },
    )?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    let root = std::path::PathBuf::from(std::env::var("BILIBI_INSTANCE_DIR")?);
    std::fs::create_dir_all(root.join("trust"))?;
    let app = bilibi_web::App::new(&pool, "http://localhost")?;
    let software = app.services.get::<Software>(SERVICE)?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let scope = {
        let client = db.get().await?;
        client.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES (1,1,$1),(1,1,$2) ON CONFLICT DO NOTHING", &[&VIEW, &MANAGE]).await?;
        auth.authenticate(&**client, 1, 1, "slow-work".into())
            .await?
    };
    db.release();
    let fifo = root.join("trust/release.json");
    if !std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()?
        .success()
    {
        return Err("mkfifo failed".into());
    }
    for revoke in [false, true] {
        let (opened_tx, opened_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let path = fifo.clone();
        let writer = std::thread::spawn(move || -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
            let _ = opened_tx.send(());
            let _ = resume_rx.blocking_recv();
            file.write_all(b"{}")
        });
        let software = software.clone();
        let scope = scope.clone();
        let mut unit = pool.open();
        let pending = tokio::spawn(async move { software.status(&mut unit, &scope).await });
        tokio::time::timeout(Duration::from_secs(5), opened_rx).await??;
        {
            let client = db.get().await?;
            let _: i32 = client.query_one("SELECT 1", &[]).await?.get(0);
            if revoke {
                client.execute("DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability=$1", &[&VIEW]).await?;
            }
        }
        db.release();
        let _ = resume_tx.send(());
        writer.join().map_err(|_| "FIFO writer panicked")??;
        let result = tokio::time::timeout(Duration::from_secs(5), pending).await??;
        if revoke {
            assert!(
                matches!(result, Err(Error::Forbidden)),
                "revoked view must be refused"
            );
        } else {
            result?;
        }
    }
    std::fs::remove_file(fifo)?;
    Ok(())
}
