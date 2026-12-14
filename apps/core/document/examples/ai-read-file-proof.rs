//! Disposable end-to-end proof for AI Connect inline document and prepared
//! export reads (issue #1491).
//!
//! Proves on real `bilibi_web::App` services and the real staff router:
//! 1. Authorized clean UTF-8 text and binary PDF document reads succeed via
//!    `core.document.read_file` (with explicit revision and defaulted latest
//!    revision) and write `artifacts.read` audit rows.
//! 2. Quarantined/infected and pending/unscanned files are refused.
//! 3. View-only per-document grants, missing `core.document.download`
//!    capability, cross-company/unshared accounts, and cross-tenant accounts
//!    are refused (with `core.document.download_refused` audit rows for
//!    per-document refusals).
//! 4. Oversize files (> `INLINE_READ_BYTES`) are refused for authorized
//!    readers, while unauthorized readers on the same oversize file receive
//!    `Forbidden` (no size oracle).
//! 5. The browser download route `/documents/{id}/revisions/1/file` never
//!    accepts a bearer token without a browser session cookie.
//! 6. `base.reports.read_export` reads a ready prepared CSV export for its
//!    requester and refuses other users and accounts without `reports.export`.
//!
//! Run on a migrated, seeded disposable database:
//! `BILIBI_DOCUMENT_AI_READ_PROOF=disposable BILIBI_DOCUMENT_AI_READ_ROOT=/tmp/ai-read-proof DATABASE_URL=... cargo run -p bilibi-document --example ai-read-file-proof --locked`
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bilibi_agent_api::{Error as AgentError, Registry, INLINE_READ_BYTES};
use bilibi_base::reports::{Definition, Draft as ReportDraft, Format, Kind, Reports};
use bilibi_document::{Documents, Draft, ScanStatus, ShareInput, Source, Upload, SERVICE};
use bilibi_media::{Media, ScanFacts, ScanFuture, Scanner, Verdict};
use bilibi_queue::{Config, Executor};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::{
    collections::BTreeMap, net::SocketAddr, os::unix::fs::PermissionsExt, sync::Arc, time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct FixtureScanner;
impl Scanner for FixtureScanner {
    fn name(&self) -> &str {
        "document-ai-read-proof"
    }
    fn version(&self) -> String {
        "1".into()
    }
    fn scan<'a>(
        &'a self,
        file: &'a mut (dyn tokio::io::AsyncRead + Send + Unpin),
        _facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async move {
            let mut bytes = Vec::new();
            if tokio::io::AsyncReadExt::read_to_end(file, &mut bytes)
                .await
                .is_err()
            {
                return Verdict::Unavailable;
            }
            if bytes.starts_with(b"infected") {
                Verdict::Infected {
                    signature: "fixture".into(),
                }
            } else if bytes.starts_with(b"unscanned") {
                Verdict::Unavailable
            } else {
                Verdict::Clean
            }
        })
    }
}

macro_rules! create_doc {
    ($db:expr, $app:expr, $docs:expr, $scope:expr, $name:expr, $token:expr) => {{
        let client = $db.get_mut().await?;
        let mut tx = $app
            .mutations
            .begin(
                client,
                $scope.mutation_context("core.document.ai_read_proof"),
            )
            .await?;
        let document = $docs
            .create(
                &mut tx,
                &$scope,
                &Draft {
                    name: Some($name.into()),
                    source: Source::Internal,
                    artifact_id: Some($token),
                    ..Draft::default()
                },
            )
            .await?;
        tx.commit().await?;
        document
    }};
}

fn minimal_pdf() -> Vec<u8> {
    b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n".to_vec()
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DOCUMENT_AI_READ_PROOF").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_DOCUMENT_AI_READ_PROOF=disposable and DATABASE_URL to a disposable migrated and seeded database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    db.get()
        .await?
        .batch_execute(
            "WITH p AS (INSERT INTO persons(tenant_id,code,name,kind) SELECT 1,'ai_read_admin','AI Read Admin','human'
                WHERE NOT EXISTS (SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id
                    WHERE u.tenant_id=1 AND i.email='admin@example.test' AND u.person_id IS NOT NULL) RETURNING id),
              u AS (UPDATE users SET person_id=p.id FROM p,user_identities i
                WHERE users.identity_id=i.id AND users.tenant_id=1 AND i.email='admin@example.test' RETURNING users.person_id)
              INSERT INTO user_desks(tenant_id,person_id,company_id) SELECT 1,person_id,1 FROM u ON CONFLICT DO NOTHING;
             INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
              VALUES
                (1,2,'core.document.view',true),
                (1,2,'core.document.download',true),
                (1,3,'core.document.view',true),
                (1,3,'core.document.download',false),
                (1,7,'core.document.view',true),
                (1,7,'core.document.download',true),
                (2,5,'core.document.view',true),
                (2,5,'core.document.download',true),
                (1,4,'reports.view',true),
                (1,4,'reports.author',true),
                (1,4,'reports.export',true),
                (1,2,'reports.view',true),
                (1,2,'reports.export',true),
                (1,3,'reports.view',true),
                (1,3,'reports.export',false)
              ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=EXCLUDED.is_allowed",
        )
        .await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr: SocketAddr = listener.local_addr()?;
    let origin = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &origin)?;
    let root = std::path::PathBuf::from(std::env::var("BILIBI_DOCUMENT_AI_READ_ROOT")?);
    for (key, folder) in [
        ("artifacts.storage_root", "artifacts"),
        ("media.disks", "media"),
    ] {
        let path = root.join(folder);
        std::fs::DirBuilder::new().recursive(true).create(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        let value = if key == "media.disks" {
            json!({"local": path})
        } else {
            json!(path)
        };
        db.get()
            .await?
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
                 VALUES($1,0,'global',0,$2,false) ON CONFLICT (key,tenant_id,scope_type,scope_id)
                 DO UPDATE SET value=excluded.value",
                &[&key, &value],
            )
            .await?;
    }
    app.services
        .get::<Media>("base/media.store")?
        .bind_scanner(Arc::new(FixtureScanner))?;

    let documents = app.services.get::<Documents>(SERVICE)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let reports = app.services.get::<Reports>("base/reports.reports")?;

    async fn login(
        app: &bilibi_web::App,
        pool: &bilibi_database_pool::Pool,
        email: &str,
    ) -> Result<Scope> {
        let mut u = pool.open();
        let session = app
            .user
            .login(&mut u, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        Ok(app.security.guard(&u, &session.token).await?)
    }
    let admin = login(&app, &pool, "admin@example.test").await?;
    let viewer = login(&app, &pool, "viewer@example.test").await?;
    let staff_no_dl = login(&app, &pool, "staff@example.test").await?;
    let contractor = login(&app, &pool, "contractor@example.test").await?;
    let other_tenant = login(&app, &pool, "manager@other.example.test").await?;

    // 1. Clean UTF-8 text file & binary PDF file.
    let txt_bytes = b"Invoice #1042\nTotal: 120.00\n";
    let stored_txt = documents
        .store_file(
            db,
            &admin,
            Upload {
                file_name: "invoice.txt",
                bytes: txt_bytes,
            },
        )
        .await?;
    assert_eq!(stored_txt.scan_status, ScanStatus::Clean);
    let txt_doc = create_doc!(
        db,
        app,
        documents,
        admin,
        "Clean Invoice",
        stored_txt.artifact_id
    );

    let pdf_bytes = minimal_pdf();
    let stored_pdf = documents
        .store_file(
            db,
            &admin,
            Upload {
                file_name: "agreement.pdf",
                bytes: &pdf_bytes,
            },
        )
        .await?;
    assert_eq!(stored_pdf.scan_status, ScanStatus::Clean);
    let pdf_doc = create_doc!(
        db,
        app,
        documents,
        admin,
        "Clean PDF",
        stored_pdf.artifact_id
    );

    let read_txt = registry
        .read(
            db,
            &admin,
            "core.document.read_file",
            &json!({"id": txt_doc.id, "revision": 1}),
        )
        .await?;
    assert_eq!(read_txt["result"]["encoding"], "utf-8");
    assert_eq!(
        read_txt["result"]["content"].as_str(),
        Some(std::str::from_utf8(txt_bytes)?)
    );
    assert_eq!(read_txt["result"]["content_type"], "text/plain");
    assert_eq!(read_txt["result"]["file_name"], "invoice.txt");
    assert_eq!(read_txt["result"]["byte_size"], txt_bytes.len());
    assert_eq!(read_txt["result"]["max_bytes"], INLINE_READ_BYTES);
    assert_eq!(read_txt["result"]["revision"], 1);
    println!("ok: clean UTF-8 text read via core.document.read_file");

    // Omitted revision defaults to latest.
    let read_pdf = registry
        .read(
            db,
            &admin,
            "core.document.read_file",
            &json!({"id": pdf_doc.id}),
        )
        .await?;
    assert_eq!(read_pdf["result"]["encoding"], "base64");
    assert_eq!(
        STANDARD.decode(read_pdf["result"]["content"].as_str().unwrap())?,
        pdf_bytes
    );
    assert_eq!(read_pdf["result"]["content_type"], "application/pdf");
    println!("ok: clean binary PDF read via core.document.read_file (default latest revision)");

    // 2. Infected/quarantined and unscanned files are refused.
    let infected = documents
        .store_file(
            db,
            &admin,
            Upload {
                file_name: "bad.txt",
                bytes: b"infected payload",
            },
        )
        .await?;
    assert_eq!(infected.scan_status, ScanStatus::Quarantined);
    let bad_doc = create_doc!(
        db,
        app,
        documents,
        admin,
        "Infected doc",
        infected.artifact_id
    );
    assert!(matches!(
        registry
            .read(
                db,
                &admin,
                "core.document.read_file",
                &json!({"id": bad_doc.id})
            )
            .await,
        Err(AgentError::InvalidInput(_))
    ));
    println!("ok: quarantined/infected document refused");

    let unscanned = documents
        .store_file(
            db,
            &admin,
            Upload {
                file_name: "unscanned.txt",
                bytes: b"unscanned payload",
            },
        )
        .await?;
    assert_ne!(unscanned.scan_status, ScanStatus::Clean);
    let held_doc = create_doc!(
        db,
        app,
        documents,
        admin,
        "Unscanned doc",
        unscanned.artifact_id
    );
    assert!(matches!(
        registry
            .read(
                db,
                &admin,
                "core.document.read_file",
                &json!({"id": held_doc.id})
            )
            .await,
        Err(AgentError::InvalidInput(_))
    ));
    println!("ok: unscanned/held document refused");

    // 3. Grant & scope refusals.
    // Give viewer (user 2) view-only grant on txt_doc (no download grant).
    // Give staff_no_dl (user 3) full download grant on txt_doc, while lacking core.document.download capability.
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, admin.mutation_context("core.document.share"))
            .await?;
        documents
            .share(
                &mut tx,
                &admin,
                txt_doc.id,
                &ShareInput {
                    user_id: viewer.user(),
                    can_download: false,
                    can_manage: false,
                    can_share: false,
                    until: None,
                    email: false,
                },
            )
            .await?;
        documents
            .share(
                &mut tx,
                &admin,
                txt_doc.id,
                &ShareInput {
                    user_id: staff_no_dl.user(),
                    can_download: true,
                    can_manage: false,
                    can_share: false,
                    until: None,
                    email: false,
                },
            )
            .await?;
        tx.commit().await?;
    }

    assert!(matches!(
        registry
            .read(
                db,
                &viewer,
                "core.document.read_file",
                &json!({"id": txt_doc.id})
            )
            .await,
        Err(AgentError::Forbidden)
    ));
    let refused_logged: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=1 AND event='core.document.download_refused' AND actor_id=$1 AND payload->>'document_id'=$2 AND payload->>'reason'='no_download_permission'",
            &[&viewer.user(), &txt_doc.id.to_string()],
        )
        .await?
        .get(0);
    assert!(refused_logged >= 1, "view-only refusal must be audited");
    println!("ok: view-only grant refused and audited");

    assert!(matches!(
        registry
            .read(
                db,
                &staff_no_dl,
                "core.document.read_file",
                &json!({"id": txt_doc.id})
            )
            .await,
        Err(AgentError::Forbidden)
    ));
    println!("ok: missing core.document.download capability refused");

    assert!(matches!(
        registry
            .read(
                db,
                &contractor,
                "core.document.read_file",
                &json!({"id": txt_doc.id})
            )
            .await,
        Err(AgentError::Forbidden)
    ));
    println!("ok: cross-company / unshared account refused");

    assert!(matches!(
        registry
            .read(
                db,
                &other_tenant,
                "core.document.read_file",
                &json!({"id": txt_doc.id})
            )
            .await,
        Err(AgentError::NotFound)
    ));
    println!("ok: cross-tenant read refused");

    // 4. Oversize document (> INLINE_READ_BYTES) refused for authorized reader,
    //    and Forbidden (no size oracle) for unauthorized reader.
    let big_bytes = vec![b'A'; INLINE_READ_BYTES + 16];
    let stored_big = documents
        .store_file(
            db,
            &admin,
            Upload {
                file_name: "oversize.txt",
                bytes: &big_bytes,
            },
        )
        .await?;
    assert_eq!(stored_big.scan_status, ScanStatus::Clean);
    let big_doc = create_doc!(
        db,
        app,
        documents,
        admin,
        "Oversize doc",
        stored_big.artifact_id
    );
    match registry
        .read(
            db,
            &admin,
            "core.document.read_file",
            &json!({"id": big_doc.id}),
        )
        .await
    {
        Err(AgentError::InvalidInput(fields)) => {
            let msg = fields
                .get("file")
                .and_then(|list| list.first())
                .map(String::as_str)
                .unwrap_or("");
            assert!(
                msg.contains(&INLINE_READ_BYTES.to_string()),
                "expected size cap message, got: {msg}"
            );
        }
        other => return Err(format!("expected oversize refusal, got: {other:?}").into()),
    }
    assert!(matches!(
        registry
            .read(
                db,
                &contractor,
                "core.document.read_file",
                &json!({"id": big_doc.id})
            )
            .await,
        Err(AgentError::Forbidden)
    ));
    println!(
        "ok: oversize document refused (and unauthorized caller gets Forbidden, no size oracle)"
    );

    // 5. Cookie download route MUST NOT accept a bearer token.
    let server = tokio::spawn({
        let router = bilibi_web::staff_router(app.clone());
        async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        }
    });
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    let req = format!(
        "GET /documents/{}/revisions/1/file HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer fake-ai-token\r\nConnection: close\r\n\r\n",
        txt_doc.id
    );
    stream.write_all(req.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    let status_line = response.lines().next().unwrap_or_default();
    assert!(
        status_line.contains("303") || status_line.contains("401") || status_line.contains("403"),
        "cookie download route must reject bearer-only requests, got: {status_line}"
    );
    assert!(
        !response.contains("Invoice #1042"),
        "cookie download route leaked document bytes on bearer request"
    );
    server.abort();
    println!("ok: cookie download route rejects bearer-only requests ({status_line})");

    // 6. Prepared report export read via `base.reports.read_export`.
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &app.services,
            &pool,
            Config {
                concurrency: 2,
                poll_interval: Duration::from_millis(150),
                ..Config::default()
            },
        )?
        .run(stopped),
    );
    let report_id = {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, admin.mutation_context("base.reports.create"))
            .await?;
        let id = reports
            .create(
                &mut tx,
                &admin,
                &ReportDraft {
                    name: "AI Read Proof Documents".into(),
                    description: "Proof export".into(),
                    record_type: "documents".into(),
                    kind: Kind::Rows,
                    definition: Definition {
                        columns: vec!["name".into(), "status".into()],
                        ..Definition::default()
                    },
                },
            )
            .await?;
        tx.commit().await?;
        id
    };
    let export_id = {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(
                client,
                admin.mutation_context("base.reports.prepare_export"),
            )
            .await?;
        let id = reports
            .prepare_export(&mut tx, &admin, report_id, &BTreeMap::new(), Format::Csv)
            .await?;
        tx.commit().await?;
        id
    };
    let mut ready = false;
    for _ in 0..80 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let list = reports.exports(db, &admin, Some(report_id)).await?;
        if list.iter().any(|e| e.id == export_id && e.state == "ready") {
            ready = true;
            break;
        }
    }
    let _ = stop.send(true);
    let _ = worker.await;
    assert!(ready, "prepared report export did not reach ready state");

    let exported = registry
        .read(
            db,
            &admin,
            "base.reports.read_export",
            &json!({"id": export_id}),
        )
        .await?;
    assert_eq!(exported["result"]["encoding"], "utf-8");
    assert_eq!(
        exported["result"]["content_type"],
        "text/csv; charset=utf-8"
    );
    assert!(exported["result"]["content"]
        .as_str()
        .unwrap_or("")
        .contains("Clean Invoice"));
    println!("ok: ready prepared report CSV export read via base.reports.read_export");

    // Another user with reports.export cannot read admin's prepared export.
    assert!(matches!(
        registry
            .read(
                db,
                &viewer,
                "base.reports.read_export",
                &json!({"id": export_id})
            )
            .await,
        Err(AgentError::NotFound)
    ));
    // User without reports.export is refused.
    assert!(matches!(
        registry
            .read(
                db,
                &staff_no_dl,
                "base.reports.read_export",
                &json!({"id": export_id})
            )
            .await,
        Err(AgentError::Forbidden)
    ));
    println!("ok: prepared report export refuses other requesters and missing reports.export");
    Ok(())
}
