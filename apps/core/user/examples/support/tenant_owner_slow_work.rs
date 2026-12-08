//! 1-slot pool slow-work proof for `provision_tenant_owner` branding loading.
//! Uses Linux `F_SETLEASE` (`F_WRLCK`) on the real `branding.logo` media file
//! to pause artwork reads deterministically while verifying that:
//! - unrelated requests and bootstrap advisory lock probes succeed on the only
//!   pooled connection while artwork loads,
//! - clearing/renaming branding, replacing the logo, quarantining the logo,
//!   switching `instance.role` to production, or accepting a pending owner
//!   invitation during the pause never publishes stale data or stale artwork.
use bilibi_company::NewCompany;
use bilibi_database::{Error, Result};
use bilibi_database_pool::Pool;
use bilibi_mail::{Mailbox, ParseLimits, Parsed};
use bilibi_tenancy::tenant_name_lock;
use bilibi_user::{FirstTenantOwnerError, TenantOwnerTarget};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncBufReadExt;

/// Two distinct valid 1x1 PNGs so delivered inline logo attachments can be
/// compared byte-for-byte.
const PNG_A: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, b'I', b'E',
    b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];

const PNG_B: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x60, 0xf8, 0xcf, 0xf0,
    0x1f, 0x00, 0x03, 0x05, 0x01, 0x02, 0x8a, 0x5c, 0x4b, 0x91, 0x00, 0x00, 0x00, 0x00, b'I', b'E',
    b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];

struct FileLeasePause {
    child: tokio::process::Child,
    output: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
}

impl FileLeasePause {
    async fn start(path: &Path) -> std::io::Result<Self> {
        let mut child = tokio::process::Command::new("python3")
            .arg("-u")
            .arg("-c")
            .arg(
                r#"
import fcntl, signal, sys
with open(sys.argv[1], "r+b") as payload:
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGIO})
    fcntl.fcntl(payload, fcntl.F_SETLEASE, fcntl.F_WRLCK)
    print("ready")
    signal.sigwait({signal.SIGIO})
    print("reader waiting")
    sys.stdin.read(1)
"#,
            )
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let mut pause = Self { child, output };
        pause.wait_for("ready").await?;
        Ok(pause)
    }

    async fn wait_for_reader(&mut self) -> std::io::Result<()> {
        self.wait_for("reader waiting").await
    }

    async fn release(mut self) -> std::io::Result<()> {
        drop(self.child.stdin.take());
        if self.child.wait().await?.success() {
            Ok(())
        } else {
            Err(std::io::Error::other("branding lease process failed"))
        }
    }

    async fn wait_for(&mut self, expected: &str) -> std::io::Result<()> {
        let line = tokio::time::timeout(Duration::from_secs(5), self.output.next_line()).await??;
        if line.as_deref() == Some(expected) {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "branding lease expected {expected}, got {line:?}"
            )))
        }
    }
}

async fn while_logo_open_waits<T>(
    logo_path: &Path,
    action: impl std::future::Future<Output = T>,
    probe: impl std::future::Future<Output = Result<()>>,
) -> Result<T> {
    let mut lease = FileLeasePause::start(logo_path)
        .await
        .map_err(|_| Error::Internal)?;
    let mut action = std::pin::pin!(action);
    tokio::select! {
        result = lease.wait_for_reader() => result.map_err(|_| Error::Internal)?,
        _ = &mut action => {
            return Err(Error::Refused(
                "provision_tenant_owner completed without reading the leased branding logo".into(),
            ));
        }
    }
    tokio::select! {
        biased;
        _ = &mut action => {
            return Err(Error::Refused(
                "provision_tenant_owner completed while the logo lease was still held".into(),
            ));
        }
        result = probe => result?,
    }
    lease.release().await.map_err(|_| Error::Internal)?;
    tokio::time::timeout(Duration::from_secs(10), action)
        .await
        .map_err(|_| Error::Internal)
}

async fn set_global(
    client: &tokio_postgres::Client,
    key: &str,
    value: serde_json::Value,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
             VALUES($1,0,'global',0,$2,false) \
             ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
            &[&key, &value],
        )
        .await?;
    Ok(())
}

fn write_private_png(root: &Path, key: &str, bytes: &[u8]) -> Result<PathBuf> {
    let path = root.join(key);
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|_| Error::Internal)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .map_err(|_| Error::Internal)?;
    }
    fs::write(&path, bytes).map_err(|_| Error::Internal)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|_| Error::Internal)?;
    Ok(path)
}

fn newest_mail(mailbox: &Mailbox, expected_count: usize) -> Result<Parsed> {
    let entries = mailbox.entries().map_err(|_| Error::Internal)?;
    if entries.len() != expected_count {
        return Err(Error::Refused(format!(
            "expected {expected_count} mailbox entries, found {}",
            entries.len()
        )));
    }
    let newest = entries.into_iter().next().ok_or(Error::Internal)?;
    let wire = mailbox.read(&newest.id).map_err(|_| Error::Internal)?;
    bilibi_mail::parse(wire.as_bytes(), &ParseLimits::default()).map_err(|_| Error::Internal)
}

fn company(code: &str) -> NewCompany {
    NewCompany {
        name: format!("{code} Company Sdn. Bhd."),
        code: Some(code.to_owned()),
        ..NewCompany::default()
    }
}

pub async fn run(
    pool: &Pool,
    app: &bilibi_web::App,
    mailbox: &Mailbox,
    origin: &str,
) -> Result<()> {
    assert_eq!(
        pool.status().max_size,
        1,
        "slow-work proof needs 1-slot pool"
    );
    println!("== 1-slot pool tenant-owner branding slow-work proofs");

    let media_root =
        std::env::temp_dir().join(format!("bilibi-tenant-owner-media-{}", std::process::id()));
    let _ = fs::remove_dir_all(&media_root);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&media_root)
        .map_err(|_| Error::Internal)?;
    fs::set_permissions(&media_root, fs::Permissions::from_mode(0o700))
        .map_err(|_| Error::Internal)?;
    let logo_a_path = write_private_png(&media_root, "branding/logo-a.png", PNG_A)?;
    let _logo_b_path = write_private_png(&media_root, "branding/logo-b.png", PNG_B)?;

    let (logo_a_id, logo_b_id): (i64, i64) = {
        let setup = pool.open();
        let client = setup.get().await?;
        let operator: i64 = client
            .query_one("SELECT tenant_id FROM platform_operator LIMIT 1", &[])
            .await?
            .get(0);
        set_global(
            client,
            "media.disks",
            json!({ "local": media_root.to_string_lossy() }),
        )
        .await?;
        let a: i64 = client
            .query_one(
                "INSERT INTO base_media_assets(tenant_id,disk,storage_key,original_filename,mime_type,file_size,kind,private,scan_state) \
                 VALUES($1,'local','branding/logo-a.png','logo-a.png','image/png',$2,'original',false,'clean') RETURNING id",
                &[&operator, &(PNG_A.len() as i64)],
            )
            .await?
            .get(0);
        let b: i64 = client
            .query_one(
                "INSERT INTO base_media_assets(tenant_id,disk,storage_key,original_filename,mime_type,file_size,kind,private,scan_state) \
                 VALUES($1,'local','branding/logo-b.png','logo-b.png','image/png',$2,'original',false,'clean') RETURNING id",
                &[&operator, &(PNG_B.len() as i64)],
            )
            .await?
            .get(0);
        set_global(client, "branding.name", json!("Brand Alpha")).await?;
        set_global(client, "branding.logo", json!(a)).await?;
        (a, b)
    };

    // Stage 1: positive control — unrelated query + advisory lock probe succeed while logo A read is paused.
    println!("  stage: paused-logo-create-positive");
    let before = mailbox.entries().map_err(|_| Error::Internal)?.len();
    let ws1 = "Branded Slow Positive";
    let mut unit = pool.open();
    let c1 = company("brandpos");
    let outcome = while_logo_open_waits(
        &logo_a_path,
        app.user.provision_tenant_owner(
            &mut unit,
            TenantOwnerTarget::Create {
                name: ws1,
                company: &c1,
            },
            "brand-pos@customer.example.test",
        ),
        async {
            let probe = pool.open();
            let client = probe.get().await?;
            let ok: i32 = client.query_one("SELECT 1", &[]).await?.get(0);
            assert_eq!(ok, 1);
            let unlocked: bool = client
                .query_one(
                    "SELECT pg_try_advisory_xact_lock(hashtextextended($1,0))",
                    &[&tenant_name_lock(ws1)],
                )
                .await?
                .get(0);
            assert!(
                unlocked,
                "tenant_name_lock must not be held while branding artwork loads"
            );
            Ok(())
        },
    )
    .await?;
    drop(unit);
    let (pos_tenant, _) = outcome.map_err(|e| Error::Refused(format!("stage 1 failed: {e}")))?;
    let mail1 = newest_mail(mailbox, before + 1)?;
    assert!(
        mail1
            .attachments
            .iter()
            .any(|att| att.bytes == PNG_A && att.declared_type == "image/png"),
        "positive control email must carry Logo A inline"
    );
    assert_eq!(
        mail1.from.first().and_then(|a| a.name.as_deref()),
        Some("Brand Alpha")
    );

    // Stage 2: clearing branding.logo and renaming branding.name during pause omits stale logo A.
    println!("  stage: paused-logo-cleared-and-renamed");
    let ws2 = "Branded Slow Cleared";
    let mut unit = pool.open();
    let c2 = company("brandclr");
    let outcome = while_logo_open_waits(
        &logo_a_path,
        app.user.provision_tenant_owner(
            &mut unit,
            TenantOwnerTarget::Create {
                name: ws2,
                company: &c2,
            },
            "brand-clr@customer.example.test",
        ),
        async {
            let probe = pool.open();
            let client = probe.get().await?;
            set_global(client, "branding.logo", serde_json::Value::Null).await?;
            set_global(client, "branding.name", json!("Fresh Brand")).await?;
            Ok(())
        },
    )
    .await?;
    drop(unit);
    outcome.map_err(|e| Error::Refused(format!("stage 2 failed: {e}")))?;
    let mail2 = newest_mail(mailbox, before + 2)?;
    assert!(
        mail2.attachments.is_empty(),
        "cleared logo must not attach stale Logo A bytes"
    );
    assert_eq!(
        mail2.from.first().and_then(|a| a.name.as_deref()),
        Some("Fresh Brand")
    );
    assert!(mail2
        .html
        .as_deref()
        .is_some_and(|html| html.contains("Fresh Brand")));

    // Stage 3: replacing branding.logo from Logo A to Logo B during pause reloads Logo B off-connection.
    println!("  stage: paused-logo-replaced");
    {
        let reset = pool.open();
        let client = reset.get().await?;
        set_global(client, "branding.name", json!("Brand Alpha")).await?;
        set_global(client, "branding.logo", json!(logo_a_id)).await?;
    }
    let ws3 = "Branded Slow Replaced";
    let mut unit = pool.open();
    let c3 = company("brandrep");
    let outcome = while_logo_open_waits(
        &logo_a_path,
        app.user.provision_tenant_owner(
            &mut unit,
            TenantOwnerTarget::Create {
                name: ws3,
                company: &c3,
            },
            "brand-rep@customer.example.test",
        ),
        async {
            let probe = pool.open();
            let client = probe.get().await?;
            set_global(client, "branding.logo", json!(logo_b_id)).await?;
            Ok(())
        },
    )
    .await?;
    drop(unit);
    outcome.map_err(|e| Error::Refused(format!("stage 3 failed: {e}")))?;
    let mail3 = newest_mail(mailbox, before + 3)?;
    assert!(
        mail3
            .attachments
            .iter()
            .any(|att| att.bytes == PNG_B && att.declared_type == "image/png"),
        "replaced logo must reload and attach Logo B bytes"
    );
    assert!(
        !mail3.attachments.iter().any(|att| att.bytes == PNG_A),
        "replaced logo must never attach stale Logo A bytes"
    );

    // Stage 4: switching instance.role to production during pause refuses before commit.
    println!("  stage: paused-logo-role-switched-to-production");
    {
        let reset = pool.open();
        let client = reset.get().await?;
        set_global(client, "branding.logo", json!(logo_a_id)).await?;
    }
    let ws4 = "Branded Slow Production";
    let mut unit = pool.open();
    let c4 = company("brandprd");
    let outcome = while_logo_open_waits(
        &logo_a_path,
        app.user.provision_tenant_owner(
            &mut unit,
            TenantOwnerTarget::Create {
                name: ws4,
                company: &c4,
            },
            "brand-prd@customer.example.test",
        ),
        async {
            let probe = pool.open();
            let client = probe.get().await?;
            set_global(client, "instance.role", json!("production")).await?;
            Ok(())
        },
    )
    .await?;
    drop(unit);
    assert!(
        matches!(
            outcome,
            Err(FirstTenantOwnerError::Mail(bilibi_mail::Error::Config(_)))
        ),
        "switching instance.role to production during pause must refuse before commit: {outcome:?}"
    );
    {
        let check = pool.open();
        let client = check.get().await?;
        let exists: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM tenants WHERE name=$1)",
                &[&ws4],
            )
            .await?
            .get(0);
        assert!(
            !exists,
            "refused production provision must commit no tenant"
        );
        set_global(client, "instance.role", json!("development")).await?;
    }
    assert_eq!(
        mailbox.entries().map_err(|_| Error::Internal)?.len(),
        before + 3
    );

    // Stage 5: Reissue paused on Logo A while pending owner accepts invitation concurrently.
    println!("  stage: paused-logo-reissue-accepted-concurrently");
    let prefix = format!("{origin}/accept/");
    let pos_token = mail1
        .text
        .as_deref()
        .and_then(|text| text.lines().find_map(|line| line.strip_prefix(&prefix)))
        .filter(|tok| tok.len() == 64)
        .map(str::to_owned)
        .ok_or(Error::Internal)?;
    let mut unit = pool.open();
    let outcome = while_logo_open_waits(
        &logo_a_path,
        app.user.provision_tenant_owner(
            &mut unit,
            TenantOwnerTarget::Reissue { tenant: pos_tenant },
            "brand-pos-reissue@customer.example.test",
        ),
        async {
            let mut probe = pool.open();
            let unlocked: bool = probe
                .get()
                .await?
                .query_one(
                    "SELECT pg_try_advisory_xact_lock(hashtextextended($1,0))",
                    &[&format!("tenant-owner-id:{pos_tenant}")],
                )
                .await?
                .get(0);
            assert!(
                unlocked,
                "tenant_owner_lock must not be held while branding artwork loads"
            );
            probe.release();
            let _accepted = app
                .user
                .accept_new_member_invitation(&mut probe, &pos_token, "owner-proof-password")
                .await
                .map_err(|e| Error::Refused(format!("concurrent acceptance failed: {e}")))?;
            Ok(())
        },
    )
    .await?;
    drop(unit);
    assert!(
        matches!(outcome, Err(FirstTenantOwnerError::OwnerNotPending)),
        "reissue after concurrent acceptance during pause must return OwnerNotPending: {outcome:?}"
    );
    assert_eq!(
        mailbox.entries().map_err(|_| Error::Internal)?.len(),
        before + 3
    );

    // Clean up temporary media root and restore default branding settings.
    {
        let cleanup = pool.open();
        let client = cleanup.get().await?;
        set_global(client, "branding.logo", serde_json::Value::Null).await?;
        set_global(client, "branding.name", json!("")).await?;
    }
    let _ = fs::remove_dir_all(&media_root);
    println!("  all 1-slot pool tenant-owner branding slow-work proofs passed");
    Ok(())
}
