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

const POLICY: &str = r#"{"version":1,"kind":"github","repository":"example/app","repository_id":4242,"workflow":"example/app/.github/workflows/release.yml@refs/heads/main","minimum_tag":"setup-v1.0.0","changed_at":"2026-01-01T00:00:00Z","changed_by":"walkthrough"}"#;
const STALE_CACHE: &str =
    r#"{"repository":"example/app","fetched_at":"2000-01-01T00:00:00Z","releases":[]}"#;

fn cache() -> Vec<u8> {
    let target = match std::env::consts::ARCH {
        "x86_64" => "x86_64-unknown-linux-gnu",
        "aarch64" => "aarch64-unknown-linux-gnu",
        _ => panic!("unsupported architecture"),
    };
    serde_json::to_vec(&json!({"repository":"example/app","repository_id":4242,"fetched_at":jiff::Timestamp::now().to_string(),"limited_until":"2099-01-01T00:00:00Z","available":true,"complete":true,"latest":"setup-v1.1.0","latest_notes":{"stable":"Release 1.1.0"},"releases":[{"release_id":5001,"asset_id":9001,"tag":"setup-v1.1.0","version":"1.1.0","target":target,"digest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","name":"setup.tar.gz","bytes":100,"prerelease":false}]})).unwrap()
}

fn install_op() -> PlannedOperation {
    let target = if std::env::consts::ARCH == "x86_64" {
        "x86_64-unknown-linux-gnu"
    } else {
        "aarch64-unknown-linux-gnu"
    };
    PlannedOperation {
        key: "base.software.install".into(),
        input: json!({"asset":9001,"repository_id":4242,"release_id":5001,"tag":"setup-v1.1.0","target":target,"digest":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}),
    }
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut data = input.to_vec();
    let bits = (data.len() as u64) * 8;
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bits.to_be_bytes());
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let n = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = n;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0; 20];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn totp(key: &str, offset: i64) -> String {
    let mut bits = 0u32;
    let mut count = 0;
    let mut decoded = Vec::new();
    for c in key.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let n = match c {
            b'A'..=b'Z' => c - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => panic!("invalid base32"),
        };
        bits = (bits << 5) | u32::from(n);
        count += 5;
        if count >= 8 {
            count -= 8;
            decoded.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    let mut inner = vec![0x36; 64];
    let mut outer = vec![0x5c; 64];
    for (i, byte) in decoded.iter().enumerate() {
        inner[i] ^= byte;
        outer[i] ^= byte;
    }
    let step = (jiff::Timestamp::now().as_second() / 30 + offset) as u64;
    inner.extend_from_slice(&step.to_be_bytes());
    outer.extend_from_slice(&sha1(&inner));
    let digest = sha1(&outer);
    let i = usize::from(digest[19] & 15);
    let n = u32::from_be_bytes(digest[i..i + 4].try_into().unwrap()) & 0x7fffffff;
    format!("{:06}", n % 1_000_000)
}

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
                    eprintln!(
                        "unexpected proxy request: {}",
                        String::from_utf8_lossy(&request)
                    );
                    return;
                }
                eprintln!("proxy: CONNECT api.github.com:443");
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

fn fifo(path: &Path, payload: Vec<u8>) -> Result<Fifo, Box<dyn std::error::Error>> {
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
        file.write_all(&payload)
    });
    Ok((opened_rx, resume_tx, writer))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (gate, proxy_url) = proxy().await?;
    for key in [
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "REQUEST_METHOD",
    ] {
        std::env::remove_var(key);
    }
    for key in ["HTTPS_PROXY", "https_proxy"] {
        std::env::set_var(key, &proxy_url);
    }
    for key in ["NO_PROXY", "no_proxy"] {
        std::env::set_var(key, "127.0.0.1,localhost");
    }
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
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    db.get().await?.execute("INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id,affiliation_settled_at) VALUES(1,'Walkthrough','Company 001','C001','ai@agent.my',1,6,1,now()) ON CONFLICT DO NOTHING", &[]).await?;
    db.release();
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
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let owner_login = app
        .user
        .login(&mut db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let owner_scope = app.security.guard(&db, &owner_login.token).await?;
    let enrollment = app
        .user
        .begin_two_factor(&mut db, &owner_scope, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    app.user
        .confirm_two_factor(&mut db, &owner_scope, &totp(&enrollment.key, -1))
        .await?;
    db.release();
    let owner_browser = Arc::new(Browser {
        app: app.clone(),
        token: owner_login.token,
    });

    let trust = root.join("trust/release.json");
    eprintln!("stage: status");
    for case in 0..4 {
        let running = if case == 3 {
            let id = db.get().await?.query_one("INSERT INTO base_software_jobs(tenant_id,kind,state,request,review,requested_by) VALUES(1,'install','running','{\"source\":{\"kind\":\"upload\",\"bundle\":\"running-proof\"}}','{}',1) RETURNING id", &[]).await?.get::<_, i64>(0);
            db.release();
            Some(id)
        } else {
            None
        };
        let (opened, resume, writer) = fifo(&trust, POLICY.as_bytes().to_vec())?;
        let registry = registry.clone();
        let scope = if case == 1 {
            scope.clone()
        } else {
            owner_scope.clone()
        };
        let mut unit = pool.open();
        let pending = tokio::spawn(async move {
            registry
                .read(&mut unit, &scope, "base.software.status", &json!({}))
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), opened).await??;
        slot(&pool).await?;
        let client = db.get().await?;
        if case == 1 {
            client.execute("DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=1 AND capability=$1", &[&VIEW]).await?;
        }
        if case == 2 {
            client.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES(1,6,$1,false,'all')", &[&MANAGE]).await?;
        }
        if case == 3 {
            client.execute("UPDATE base_software_jobs SET state='done',finished_at=now(),settled_at=now() WHERE id=$1", &[&running]).await?;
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
            let envelope = result?;
            let value = &envelope["result"];
            assert_eq!(
                value["release_trust"]["repository"], "example/app",
                "case {case}: {value}"
            );
            if case == 2 {
                assert!(value["backups"][0]["file"].is_null());
            } else {
                assert_eq!(value["backups"][0]["file"], "/backup/proof");
            }
            if case == 3 {
                assert_eq!(value["job"]["id"].as_i64(), running);
                assert_eq!(value["job"]["state"], "done");
            }
        }
        if let Some(id) = running {
            db.get()
                .await?
                .execute("DELETE FROM base_software_jobs WHERE id=$1", &[&id])
                .await?;
            db.release();
        }
        if case == 1 {
            db.get().await?.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,$1) ON CONFLICT DO NOTHING", &[&VIEW]).await?;
            db.release();
        }
        if case == 2 {
            db.get().await?.execute("DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=6 AND capability=$1", &[&MANAGE]).await?;
            db.release();
        }
    }
    std::fs::remove_file(&trust)?;
    std::fs::write(&trust, POLICY)?;
    eprintln!("stage: releases");
    for case in 0..3 {
        std::fs::write(root.join("data/github-listing.json"), STALE_CACHE)?;
        let release_software = software.clone();
        let release_scope = scope.clone();
        let mut unit = pool.open();
        let mut pending = tokio::spawn(async move {
            release_software
                .releases_with(&mut unit, &release_scope, true, false)
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = gate.hit.notified() => Ok(()),
                result = &mut pending => Err(format!("releases case {case} returned before proxy: {result:?}")),
            }
        }).await??;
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
    eprintln!("stage: install-preview-proxy");
    let preview_plans = plans.clone();
    let preview_browser = owner_browser.clone();
    let mut preview_db = pool.open();
    let mut preview = tokio::spawn(async move {
        let operations = [PlannedOperation {
            key: "base.software.install".into(),
            input: json!({"asset": 1, "repository_id": 42, "release_id": 1, "tag": "setup-v2.0.0", "target": "x86_64-unknown-linux-gnu", "digest": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}),
        }];
        preview_plans
            .preview(&mut preview_db, &*preview_browser, &operations)
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            _ = gate.hit.notified() => Ok(()),
            result = &mut preview => Err(format!("install-preview-proxy returned before proxy: {result:?}")),
        }
    }).await??;
    slot(&pool).await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES(1,6,$1,false,'all')",
            &[&MANAGE],
        )
        .await?;
    db.release();
    gate.release.notify_one();
    let review = tokio::time::timeout(Duration::from_secs(10), preview).await???;
    assert_eq!(review["results"][0]["error"]["code"], "missing_capability");
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=6 AND capability=$1",
            &[&MANAGE],
        )
        .await?;
    db.release();

    eprintln!("stage: install-preview-fifo");
    let cache_path = root.join("data/github-listing.json");
    let cached = cache();
    std::fs::write(&cache_path, &cached)?;
    let baseline = plans
        .preview(&mut db, &*owner_browser, &[install_op()])
        .await?;
    assert_eq!(
        baseline["valid"], true,
        "valid release must preview before revocation: {baseline}"
    );
    db.release();
    let (opened, resume, writer) = fifo(&cache_path, cached.clone())?;
    let preview_plans = plans.clone();
    let preview_browser = owner_browser.clone();
    let mut unit = pool.open();
    let preview = tokio::spawn(async move {
        preview_plans
            .preview(&mut unit, &*preview_browser, &[install_op()])
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), opened).await??;
    slot(&pool).await?;
    db.get().await?.execute("INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES(1,6,$1,false,'all')", &[&MANAGE]).await?;
    db.release();
    let _ = resume.send(());
    writer.join().map_err(|_| "FIFO writer panicked")??;
    let review = tokio::time::timeout(Duration::from_secs(10), preview).await???;
    assert_eq!(review["valid"], false);
    assert_eq!(review["results"][0]["error"]["code"], "missing_capability");
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=6 AND capability=$1",
            &[&MANAGE],
        )
        .await?;
    db.release();
    std::fs::remove_file(&cache_path)?;

    eprintln!("stage: install-commit");
    for case in 0..3 {
        let (opened, resume, writer) = fifo(&cache_path, cached.clone())?;
        let commit_plans = plans.clone();
        let commit_browser = owner_browser.clone();
        let commit_scope = owner_scope
            .clone()
            .presenting_step_up(&totp(&enrollment.key, 0));
        let mut unit = pool.open();
        let task = tokio::spawn(async move {
            commit_plans
                .commit(&mut unit, &commit_scope, &*commit_browser, &[install_op()])
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), opened).await??;
        slot(&pool).await?;
        let before: i64 = db
            .get()
            .await?
            .query_one("SELECT count(*) FROM base_software_jobs", &[])
            .await?
            .get(0);
        let competing = if case == 0 {
            Some(db.get().await?.query_one("INSERT INTO base_software_jobs(tenant_id,kind,state,request,review,requested_by) VALUES(1,'install','queued','{\"source\":{\"kind\":\"upload\",\"bundle\":\"competing\"}}','{}',1) RETURNING id", &[]).await?.get::<_, i64>(0))
        } else {
            None
        };
        db.release();
        if case == 1 {
            std::fs::write(&trust, POLICY.replace("setup-v1.0.0", "setup-v1.0.1"))?;
        }
        let _ = resume.send(());
        writer.join().map_err(|_| "FIFO writer panicked")??;
        let result = tokio::time::timeout(Duration::from_secs(10), task).await??;
        let client = db.get().await?;
        if case < 2 {
            assert!(matches!(
                result,
                Err(bilibi_agent_api::Error::PlanRejected(_))
            ));
            let after: i64 = client
                .query_one("SELECT count(*) FROM base_software_jobs", &[])
                .await?
                .get(0);
            assert_eq!(after, before + i64::from(competing.is_some()));
        } else {
            let committed = result?;
            let id = committed["results"][0]["result"]["result"]["id"]
                .as_i64()
                .ok_or("missing committed job")?;
            assert!(client
                .query_opt(
                    "SELECT id FROM base_software_jobs WHERE id=$1 AND state='queued'",
                    &[&id]
                )
                .await?
                .is_some());
            client
                .execute("DELETE FROM base_software_jobs WHERE id=$1", &[&id])
                .await?;
        }
        if let Some(id) = competing {
            client
                .execute("DELETE FROM base_software_jobs WHERE id=$1", &[&id])
                .await?;
        }
        db.release();
        std::fs::remove_file(&cache_path)?;
        std::fs::write(&trust, POLICY)?;
    }

    std::fs::write(root.join("data/github-listing.json"), STALE_CACHE)?;
    eprintln!("stage: terminal-update");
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
    eprintln!("stage: update-notice-proxy");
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
    eprintln!("stage: update-notice-fifo");
    for changed in [true, false] {
        let (opened, resume, writer) = fifo(&cache_path, cached.clone())?;
        let check = software.clone();
        let mut unit = pool.open();
        let worker = tokio::spawn(async move { check.check_for_update(&mut unit).await });
        tokio::time::timeout(Duration::from_secs(5), opened).await??;
        slot(&pool).await?;
        if changed {
            std::fs::write(&trust, POLICY.replace("setup-v1.0.0", "setup-v1.0.1"))?;
        }
        let _ = resume.send(());
        writer.join().map_err(|_| "FIFO writer panicked")??;
        tokio::time::timeout(Duration::from_secs(10), worker).await???;
        let count: i64 = db
            .get()
            .await?
            .query_one("SELECT count(*) FROM base_software_update_notices", &[])
            .await?
            .get(0);
        assert_eq!(count, if changed { 0 } else { 1 });
        db.release();
        std::fs::remove_file(&cache_path)?;
        std::fs::write(&trust, POLICY)?;
    }
    eprintln!("stage: installer-follow");
    let job: i64 = db.get().await?.query_one("INSERT INTO base_software_jobs(tenant_id,kind,state,request,review,requested_by) VALUES(1,'install','running','{\"source\":{\"kind\":\"upload\",\"bundle\":\"follow\"}}','{}',1) RETURNING id", &[]).await?.get(0);
    db.get().await?.execute("INSERT INTO base_software_steps(tenant_id,job_id,seq,key,label,state,detail) VALUES(1,$1,1,'backup','Backup','running','{}')", &[&job]).await?;
    db.release();
    let (opened, resume, writer) = fifo(&trust, POLICY.as_bytes().to_vec())?;
    let follow_registry = registry.clone();
    let follow_scope = owner_scope.clone();
    let mut unit = pool.open();
    let follow = tokio::spawn(async move {
        let result = bilibi_web::follow_job(&follow_registry, &mut unit, &follow_scope, job).await;
        (result, unit.holds())
    });
    tokio::time::timeout(Duration::from_secs(5), opened).await??;
    slot(&pool).await?;
    let _ = resume.send(());
    writer.join().map_err(|_| "FIFO writer panicked")??;
    std::fs::remove_file(&trust)?;
    std::fs::write(&trust, POLICY)?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    slot(&pool).await?;
    db.get().await?.execute("UPDATE base_software_jobs SET state='done',finished_at=now(),settled_at=now() WHERE id=$1", &[&job]).await?;
    db.release();
    let (result, holds) = tokio::time::timeout(Duration::from_secs(10), follow).await??;
    result?;
    assert!(!holds);
    Ok(())
}
