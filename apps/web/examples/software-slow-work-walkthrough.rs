use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_base::software::{Software, MANAGE, SERVICE, VIEW};
use bilibi_database::Error;
use bilibi_database_pool::{pool_with, Pool, PoolLimits};
use bilibi_tenancy::{Authentication, ProofFuture};
use serde_json::json;
use std::{io::Write, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Notify,
};

const POLICY: &str = r#"{"version":1,"kind":"github","repository":"example/app","repository_id":42,"workflow":"example/app/.github/workflows/release.yml@refs/heads/main","minimum_tag":"setup-v1.0.0","changed_at":"2026-01-01T00:00:00Z","changed_by":"walkthrough"}"#;
const STALE_CACHE: &str =
    r#"{"repository":"example/app","fetched_at":"2000-01-01T00:00:00Z","releases":[]}"#;

struct Browser {
    app: Arc<bilibi_web::App>,
    token: String,
}
impl PlanAuthority for Browser {
    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, &self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

struct ProxyGate {
    hit: Notify,
    release: Notify,
}

async fn proxy() -> Result<(Arc<ProxyGate>, String), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = format!("http://{}", listener.local_addr()?);
    let gate = Arc::new(ProxyGate {
        hit: Notify::new(),
        release: Notify::new(),
    });
    let worker_gate = gate.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let gate = worker_gate.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                if !request.starts_with(b"CONNECT api.github.com:443 ") {
                    return;
                }
                gate.hit.notify_one();
                gate.release.notified().await;
                let _ = socket
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                    .await;
                let _ = socket.shutdown().await;
            });
        }
    });
    Ok((gate, address))
}

async fn slot(pool: &Pool) -> Result<(), Box<dyn std::error::Error>> {
    let mut db = pool.open();
    let client = db.get().await?;
    let value: i32 = client.query_one("SELECT 1", &[]).await?.get(0);
    assert_eq!(value, 1);
    db.release();
    Ok(())
}

type Fifo = (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    std::thread::JoinHandle<std::io::Result<()>>,
);

fn fifo(path: &Path) -> Result<Fifo, Box<dyn std::error::Error>> {
    let _ = std::fs::remove_file(path);
    if !std::process::Command::new("mkfifo")
        .arg(path)
        .status()?
        .success()
    {
        return Err("mkfifo failed".into());
    }
    let (opened_tx, opened_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    let path = path.to_owned();
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
        let _ = opened_tx.send(());
        let _ = resume_rx.blocking_recv();
        file.write_all(POLICY.as_bytes())
    });
    Ok((opened_rx, resume_tx, writer))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (gate, proxy_url) = proxy().await?;
    std::env::set_var("HTTPS_PROXY", proxy_url);
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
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
    for dir in ["trust", "data", "incoming/installer-jobs", "releases/1"] {
        std::fs::create_dir_all(root.join(dir))?;
    }
    std::fs::write(root.join("trust/release.json"), POLICY)?;
    std::fs::write(
        root.join("releases/1/release.json"),
        r#"{"setup":{"repository":"example/app","tag":"setup-v1.0.0"}}"#,
    )?;
    std::os::unix::fs::symlink("releases/1", root.join("current"))?;
    let app = Arc::new(bilibi_web::App::new(&pool, "http://localhost")?);
    let software = app.services.get::<Software>(SERVICE)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let scope = {
        let client = db.get().await?;
        client.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES (1,1,$1),(1,1,$2) ON CONFLICT DO NOTHING", &[&VIEW, &MANAGE]).await?;
        let job: i64 = client.query_one("INSERT INTO base_software_jobs(tenant_id,kind,state,request,review,requested_by,finished_at) VALUES(1,'install','done','{\"source\":{\"kind\":\"upload\",\"bundle\":\"old\"}}','{}',1,now()) RETURNING id", &[]).await?.get(0);
        client.execute("INSERT INTO base_software_steps(tenant_id,job_id,seq,key,label,state,detail) VALUES(1,$1,1,'backup','Backup','done','{\"backup\":\"/backup/proof\",\"backup_at\":\"2026-01-01T00:00:00Z\"}')", &[&job]).await?;
        auth.authenticate(&**client, 1, 1, "slow-work".into())
            .await?
    };
    db.release();
    let login = app
        .user
        .login(
            &mut db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    db.release();
    let browser = Arc::new(Browser {
        app: app.clone(),
        token: login.token,
    });
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let trust = root.join("trust/release.json");
    for case in 0..4 {
        let (opened, resume, writer) = fifo(&trust)?;
        let registry = registry.clone();
        let scope = scope.clone();
        let mut unit = pool.open();
        let pending = tokio::spawn(async move {
            registry
                .read(&mut unit, &scope, "base.software.status", &json!({}))
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), opened).await??;
        slot(&pool).await?;
        let client = db.get().await?;
        if case == 1 || case == 2 {
            let capability = if case == 1 { VIEW } else { MANAGE };
            client.execute("DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability=$1", &[&capability]).await?;
        }
        if case == 3 {
            client.execute("INSERT INTO base_software_jobs(tenant_id,kind,state,request,review,requested_by) VALUES(1,'install','running','{\"source\":{\"kind\":\"upload\",\"bundle\":\"competing\"}}','{}',1)", &[]).await?;
            client.execute("UPDATE base_software_jobs SET state='done',finished_at=now() WHERE state='running'", &[]).await?;
        }
        db.release();
        let _ = resume.send(());
        writer.join().map_err(|_| "FIFO writer panicked")??;
        let result = tokio::time::timeout(Duration::from_secs(5), pending).await??;
        if case == 1 {
            assert!(matches!(
                result,
                Err(bilibi_agent_api::Error::Backend(Error::Forbidden))
            ));
        } else {
            let value = result?;
            assert_eq!(value["release_trust"]["repository"], "example/app");
            if case == 2 {
                assert!(value["backups"][0]["file"].is_null());
            } else {
                assert_eq!(value["backups"][0]["file"], "/backup/proof");
            }
            if case == 3 {
                assert_eq!(value["job"]["state"], "done");
            }
        }
        if case == 1 || case == 2 {
            let client = db.get().await?;
            let capability = if case == 1 { VIEW } else { MANAGE };
            client.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1) ON CONFLICT DO NOTHING", &[&capability]).await?;
            db.release();
        }
    }
    std::fs::remove_file(&trust)?;
    std::fs::write(&trust, POLICY)?;
    for case in 0..3 {
        std::fs::write(root.join("data/github-listing.json"), STALE_CACHE)?;
        let release_software = software.clone();
        let release_scope = scope.clone();
        let mut unit = pool.open();
        let pending = tokio::spawn(async move {
            release_software
                .releases_with(&mut unit, &release_scope, true, false)
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), gate.hit.notified()).await?;
        slot(&pool).await?;
        if case == 0 {
            let mut unit = pool.open();
            software.status(&mut unit, &scope).await?;
            unit.release();
        }
        if case == 1 {
            db.get().await?.execute("DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability=$1", &[&VIEW]).await?;
            db.release();
        }
        if case == 2 {
            std::fs::write(&trust, POLICY.replace("setup-v1.0.0", "setup-v2.0.0"))?;
        }
        gate.release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(10), pending).await??;
        if case == 0 {
            result?;
        } else {
            assert!(result.is_err());
        }
        if case == 1 {
            db.get().await?.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1) ON CONFLICT DO NOTHING", &[&VIEW]).await?;
            db.release();
        }
        if case == 2 {
            std::fs::write(&trust, POLICY)?;
        }
    }
    std::fs::write(root.join("data/github-listing.json"), STALE_CACHE)?;
    let preview_plans = plans.clone();
    let preview_browser = browser.clone();
    let mut preview_db = pool.open();
    let preview = tokio::spawn(async move {
        let operations = [PlannedOperation {
            key: "base.software.install".into(),
            input: json!({"asset": 1, "repository_id": 42, "release_id": 1, "tag": "setup-v2.0.0", "target": "x86_64-unknown-linux-gnu", "digest": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}),
        }];
        preview_plans
            .preview(&mut preview_db, &*preview_browser, &operations)
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), gate.hit.notified()).await?;
    slot(&pool).await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability=$1",
            &[&MANAGE],
        )
        .await?;
    db.release();
    gate.release.notify_one();
    let review = tokio::time::timeout(Duration::from_secs(10), preview).await???;
    assert_eq!(review["valid"], false);
    db.get().await?.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1) ON CONFLICT DO NOTHING", &[&MANAGE]).await?;
    db.release();

    std::fs::write(root.join("data/github-listing.json"), STALE_CACHE)?;
    let update_software = software.clone();
    let update_scope = scope.clone();
    let mut update_db = pool.open();
    let terminal = tokio::spawn(async move {
        update_software
            .terminal_update(&mut update_db, &update_scope, None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), gate.hit.notified()).await?;
    slot(&pool).await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability=$1",
            &[&VIEW],
        )
        .await?;
    db.release();
    gate.release.notify_one();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(10), terminal).await??,
        Err(Error::Forbidden)
    ));
    db.get().await?.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1) ON CONFLICT DO NOTHING", &[&VIEW]).await?;
    db.release();

    std::fs::write(root.join("data/github-listing.json"), STALE_CACHE)?;
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(software.clone().run_update_checks(pool.open(), receiver));
    tokio::time::timeout(Duration::from_secs(10), gate.hit.notified()).await?;
    slot(&pool).await?;
    std::fs::write(&trust, POLICY.replace("setup-v1.0.0", "setup-v2.0.0"))?;
    gate.release.notify_one();
    stop.send(true)?;
    tokio::time::timeout(Duration::from_secs(10), worker).await??;
    let client = db.get().await?;
    let notices: i64 = client
        .query_one("SELECT count(*) FROM base_software_update_notices", &[])
        .await?
        .get(0);
    assert_eq!(notices, 0);
    db.release();
    std::fs::write(&trust, POLICY)?;
    for _ in 0..3 {
        let mut unit = pool.open();
        registry
            .read(&mut unit, &scope, "base.software.status", &json!({}))
            .await?;
        unit.release();
        assert!(!unit.holds());
        slot(&pool).await?;
    }
    Ok(())
}
