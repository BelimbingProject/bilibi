//! Documents related to a person reach privacy requests (ADR 05, #583), on a
//! disposable database, through `base/privacy` as an operator runs them.
//!
//! Files twelve documents: A related only to person 1, B related to person 1
//! and company 1, C related only to person 1 with its file under legal hold,
//! D related only to company 1, E related to person 1 whose upload failed
//! its malware check (held: its bytes stay a Media file, never an Artifact),
//! F related to person 1 and already being deleted, and G related to person
//! 1 with a privacy hold on its revision, H related only to person 1 with an
//! evidence-pinned revision, and I related to person 1 and company 1 with an
//! evidence-pinned revision, J related only to person 1 whose upload failed
//! its check too, with a legal hold on one AI chat message about it, K related
//! only to person 2, and L like E with a hold on its Media file. An access
//! request for person 1 must export A, B, C, E, G, H, I, J and L with their
//! revisions and their clean files, never D, F or K. An approved erasure must
//! then delete A, E and F (their names and file names gone from the tables and
//! the audit trail, A's Artifact and E's Media bytes gone from disk) and count
//! them deleted, keep B as shared with only its person link removed, keep C
//! under its file's hold and G under its revision's and H/I as evidence with
//! all links, bytes and exact pins intact, and leave D and K alone (#583,
//! #659). A colleague's AI chat about a document only person 1 has is counted
//! before the erasure, exported, then erased with the document; chat about a
//! kept or shared document, a company, another person's document or another
//! tenant's is never touched; a held message keeps J until the hold is
//! released, as does a hold on a conversation named by a message about J,
//! whose name the owed cleanup then replaces
//! (#1129).
//!
//! Six more are filed under contacts merged later: M (only the contact), Q (the
//! same, its upload held) and R (the contact and person 1) are counted,
//! exported and deleted as person 1's, with the chat about M; N (the contact
//! and company 1) only loses the contact's link; O stays while a hold placed on
//! its contact before the merge lasts; and P, whose contact was merged into
//! person 2, is never touched. Exits non-zero when a check fails.
use bilibi_authz::grants::Grants;
use bilibi_database::Db;
use bilibi_database::MutationBoundary;
use bilibi_document::{Documents, Draft, Reference, RevisionInput, Upload, SERVICE as DOCUMENTS};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_privacy::{HoldTarget, NewRequest, Privacy, RequestKind, RequestView, SERVICE};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tokio_postgres::Client;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[expect(
    dead_code,
    reason = "the shared erasure support module serves several walkthroughs, and each uses a different part of it"
)]
#[path = "../../../base/privacy/examples/support/erasure.rs"]
mod erasure_approval;

const STORE: &str = "core/document.documents";

/// Fixture scanner, not a production adapter: a "medical" file fails the
/// check, so its upload is held as a Media file; every other file is clean.
struct Clean;
impl bilibi_media::Scanner for Clean {
    fn name(&self) -> &str {
        "document-privacy"
    }
    fn version(&self) -> String {
        "1.0 (example)".into()
    }
    fn scan<'a>(
        &'a self,
        file: &'a mut (dyn tokio::io::AsyncRead + Send + Unpin),
        _facts: bilibi_media::ScanFacts<'a>,
    ) -> bilibi_media::ScanFuture<'a> {
        Box::pin(async move {
            let mut bytes = Vec::new();
            if tokio::io::AsyncReadExt::read_to_end(file, &mut bytes)
                .await
                .is_err()
            {
                return bilibi_media::Verdict::Unavailable;
            }
            if String::from_utf8_lossy(&bytes).contains("medical") {
                bilibi_media::Verdict::Infected {
                    signature: "fixture".into(),
                }
            } else {
                bilibi_media::Verdict::Clean
            }
        })
    }
}

fn ensure(ok: bool, message: &str) -> Result<()> {
    if ok {
        println!("  ok: {message}");
        Ok(())
    } else {
        Err(format!("contract violated: {message}").into())
    }
}

/// The authenticator code for `key` (base32) at `offset` 30-second steps.
fn code(key: &str, offset: i64) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for c in key.chars().filter(|c| c.is_ascii_alphanumeric()) {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(c.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = buffer << 5 | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.push((buffer >> bits) as u8);
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let step = (now / 30 + offset) as u64;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[at] & 0x7f,
        digest[at + 1],
        digest[at + 2],
        digest[at + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
}
async fn enroll(db: &mut Db, app: &bilibi_web::App, scope: &Scope) -> Result<String> {
    let enrollment = app
        .user
        .begin_two_factor(db, scope, bilibi_walkthrough_fixture::PASSWORD)
        .await
        .map_err(|e| format!("begin two-factor: {e:?}"))?;
    app.user
        .confirm_two_factor(db, scope, &code(&enrollment.key, -1))
        .await
        .map_err(|e| format!("confirm two-factor: {e:?}"))?;
    Ok(enrollment.key)
}
async fn settle(privacy: &Privacy, client: &Client, scope: &Scope, id: i64) -> Result<RequestView> {
    for _ in 0..120 {
        let request = privacy.request(client, scope, id).await?;
        if request.status != "running" {
            return Ok(request);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(privacy.request(client, scope, id).await?)
}
/// Reproduces the lock-wait ordering: the first statement snapshot misses a
/// pin that commits while it waits, but the protection query after the lock
/// sees it. Run once for a person-owned pin and once for a company-owned pin.
async fn prove_pin_commits_while_erasure_waits(
    db: &bilibi_database::Db,
    client: &mut Client,
    boundary: &MutationBoundary,
    documents: &Documents,
    scope: &Scope,
    document_id: i64,
    owner: &Reference,
) -> Result<()> {
    let mut pin_tx = boundary
        .begin(
            client,
            scope.mutation_context("core.document.protect_revision"),
        )
        .await?;
    documents
        .protect_revision(
            &mut pin_tx,
            scope,
            document_id,
            1,
            owner,
            "Concurrent privacy walkthrough evidence",
        )
        .await?;

    let mut erase_client = bilibi_walkthrough_fixture::checking().await?;
    let application = format!("document-erasure-race-{document_id}");
    let wait = tokio::spawn(async move {
        let tx = erase_client.transaction().await?;
        tx.query_one(
            "SELECT set_config('application_name',$1,true)",
            &[&application],
        )
        .await?;
        let first = tx
            .query_one(
                "SELECT d.id,EXISTS (SELECT 1 FROM core_document_revision_protections p WHERE p.tenant_id=d.tenant_id AND p.document_id=d.id) FROM core_documents d WHERE d.tenant_id=1 AND d.id=$1 FOR UPDATE OF d",
                &[&document_id],
            )
            .await?;
        let snapshot_saw_pin: bool = first.get(1);
        let fresh_saw_pin: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM core_document_revision_protections WHERE tenant_id=1 AND document_id=$1)",
                &[&document_id],
            )
            .await?
            .get(0);
        tx.commit().await?;
        Ok::<(bool, bool), tokio_postgres::Error>((snapshot_saw_pin, fresh_saw_pin))
    });

    let mut observed_wait = false;
    for _ in 0..100 {
        let monitor = db.get().await?;
        observed_wait = monitor
            .query_opt(
                "SELECT 1 FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock'",
                &[&format!("document-erasure-race-{document_id}")],
            )
            .await?
            .is_some();
        if observed_wait {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ensure(observed_wait, "erasure waits on the document row lock")?;
    pin_tx.commit().await?;
    let (snapshot_saw_pin, fresh_saw_pin) = wait.await??;
    ensure(
        !snapshot_saw_pin,
        "the locking statement retains its earlier snapshot",
    )?;
    ensure(
        fresh_saw_pin,
        "the fresh protection query sees the committed pin",
    )?;
    Ok(())
}
/// Rows of the document tables, the document audit trail and document
/// notices holding `needle`.
async fn holding(client: &Client, needle: &str) -> Result<i64> {
    Ok(client.query_one(
        "SELECT (SELECT count(*) FROM core_documents d WHERE d.tenant_id=1 AND d::text LIKE $1)
              + (SELECT count(*) FROM core_document_revisions r WHERE r.tenant_id=1 AND r::text LIKE $1)
              + (SELECT count(*) FROM core_document_files f WHERE f.tenant_id=1 AND f::text LIKE $1)
              + (SELECT count(*) FROM base_audit_mutations m WHERE m.tenant_id=1 AND m.auditable_type LIKE 'core.document.%' AND (coalesce(m.old_values::text,'') || coalesce(m.new_values::text,'')) LIKE $1)
              + (SELECT count(*) FROM notifications n WHERE n.type LIKE 'core.document.%' AND n::text LIKE $1)",
        &[&format!("%{needle}%")],
    ).await?.get(0))
}
/// A connection and conversation of `user`, for [`chat`].
async fn chatting(client: &Client, tenant: i64, user: i64) -> Result<(i64, String)> {
    let conversation = format!("{:032x}", 0xc0_0000 + tenant);
    let connection = client
        .query_one(
            "INSERT INTO core_agent_connections(tenant_id,user_id,agent_id,expires_at) VALUES($1,$2,'walkthrough-app',now()+interval '1 day') RETURNING id",
            &[&tenant, &user],
        )
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO core_agent_chat_conversations(id,tenant_id,user_id,title) VALUES($1,$2,$3,'Walkthrough chat')",
            &[&conversation, &tenant, &user],
        )
        .await?;
    Ok((connection, conversation))
}
/// Files one chat message about `about` and answers its number.
async fn chat(
    client: &Client,
    tenant: i64,
    user: i64,
    thread: &(i64, String),
    about: (&str, i64),
    body: &str,
) -> Result<i64> {
    Ok(client
        .query_one(
            "INSERT INTO core_agent_chat_messages(id,conversation_id,tenant_id,user_id,direction,connection_id,body,status,about_kind,about_id) \
             VALUES(md5($5),$1,$2,$3,'staff',$4,$5,'read',$6,$7::bigint::text) RETURNING seq",
            &[&thread.1, &tenant, &user, &thread.0, &body, &about.0, &about.1],
        )
        .await?
        .get(0))
}
/// The name of conversation `seq`.
async fn chat_title(client: &Client, seq: i64) -> Result<String> {
    Ok(client
        .query_one(
            "SELECT title FROM core_agent_chat_conversations WHERE seq=$1",
            &[&seq],
        )
        .await?
        .get(0))
}
/// The bodies of every chat message, in order.
async fn chat_bodies(client: &Client) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT body FROM core_agent_chat_messages ORDER BY seq",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}
/// Whether a file under `dir` holds `needle`.
fn on_disk(dir: &std::path::Path, needle: &[u8]) -> Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            if on_disk(&path, needle)? {
                return Ok(true);
            }
        } else if std::fs::read(&path)?
            .windows(needle.len())
            .any(|w| w == needle)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_PRIVACY_DEMO").as_deref() != Ok("yes") {
        return Err("explicit disposable DB opt-in required".into());
    }
    let root = std::env::var("BILIBI_PRIVACY_DEMO_ROOT")?;
    std::fs::create_dir_all(&root)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    if std::env::args().nth(1).as_deref() == Some("seed") {
        // The seeds open a unit of their own: this one's connection goes back first.
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }
    // Background work, the export's file and consent writes need real desks
    // (ADR 19); tenant 2's manager gets one in its company 100.
    db.get().await?.batch_execute("INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human') ON CONFLICT DO NOTHING; \
        UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
        INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,6,1) ON CONFLICT DO NOTHING; \
        INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(5,2,'other_manager','Other Manager','human') ON CONFLICT DO NOTHING; \
        UPDATE users SET person_id=5 WHERE tenant_id=2 AND id=5; \
        INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,100) ON CONFLICT DO NOTHING; \
        SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35577")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        Ok(app.security.guard(db, &login.token).await?)
    }
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let admin = login(db, &app, "admin@example.test").await?;
    let second = login(db, &app, "ai@agent.my").await?;
    let privacy = app.services.get::<Privacy>(SERVICE)?;
    let documents = app.services.get::<Documents>(DOCUMENTS)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let second_key = enroll(db, &app, &second).await?;
    erasure_approval::publish_rules(db, &app, &admin, 1).await?;
    {
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("walkthrough.document.configure"),
            )
            .await?;
        let chromium =
            std::env::var("BILIBI_PRIVACY_DEMO_CHROMIUM").unwrap_or_else(|_| "chromium".into());
        for (key, value) in [
            ("media.disks", json!({"local": root})),
            ("media.attachment_disk", json!("local")),
            ("artifacts.storage_root", json!(root)),
            ("pdf.chromium.binary", json!(chromium)),
        ] {
            settings
                .put(&mut tx, &admin, Target::Global, key, value.clone())
                .await
                .map_err(|e| format!("{key}={value}: {e:?}"))?;
        }
        tx.commit().await?;
    }
    app.services
        .get::<bilibi_media::Media>("base/media.store")?
        .bind_scanner(std::sync::Arc::new(Clean))?;
    let executor = bilibi_base::queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_base::queue::Config::default(),
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let workers = tokio::spawn(executor.run(stopped));

    println!(
        "== twelve documents: A-G plus H (person-only evidence pin), I (shared evidence pin), J (held chat), K (another person's) and L (held upload under a hold)"
    );
    println!(
        "== six more filed under contacts merged later: M-O and Q, R into person 1, P into person 2"
    );
    let person = Reference::new("person", "1");
    let company = Reference::new("company", "1");
    let contact = |code: &'static str, name: &'static str| {
        let client = &client;
        async move {
            Ok::<i64, Box<dyn std::error::Error>>(client
                .query_one(
                    "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,$1,$2,'human') RETURNING id",
                    &[&code, &name],
                )
                .await?
                .get(0))
        }
    };
    let old = contact("ada_old", "Ada, old contact").await?;
    let held_old = contact("ada_held", "Ada, held contact").await?;
    let kim_old = contact("kim_old", "Kim, old contact").await?;
    let under = |id: i64| Reference::new("person", id.to_string());
    let mut filed = Vec::new();
    for (name, file, related) in [
        (
            "Ada passport scan",
            "ada-passport.txt",
            vec![person.clone()],
        ),
        (
            "Ada supplier contract",
            "ada-contract.txt",
            vec![person.clone(), company.clone()],
        ),
        (
            "Ada disputed invoice",
            "ada-dispute.txt",
            vec![person.clone()],
        ),
        (
            "Company price list",
            "price-list.txt",
            vec![company.clone()],
        ),
        ("Ada medical note", "ada-medical.txt", vec![person.clone()]),
        ("Ada old payslip", "ada-payslip.txt", vec![person.clone()]),
        ("Ada bank letter", "ada-bank.txt", vec![person.clone()]),
        (
            "Ada signed agreement",
            "ada-signed.txt",
            vec![person.clone()],
        ),
        (
            "Ada shared signed agreement",
            "ada-shared-signed.txt",
            vec![person.clone(), company.clone()],
        ),
        (
            "Ada medical referral",
            "ada-referral.txt",
            vec![person.clone()],
        ),
        (
            "Kim passport scan",
            "kim-passport.txt",
            vec![Reference::new("person", "2")],
        ),
        ("Ada medical scan", "ada-scan.txt", vec![person.clone()]),
        ("Ada old licence", "ada-licence.txt", vec![under(old)]),
        (
            "Ada old supplier form",
            "ada-form.txt",
            vec![under(old), company.clone()],
        ),
        ("Ada old letter", "ada-letter.txt", vec![under(held_old)]),
        ("Kim old licence", "kim-licence.txt", vec![under(kim_old)]),
        ("Ada medical card", "ada-card.txt", vec![under(old)]),
        (
            "Ada club form",
            "ada-club.txt",
            vec![person.clone(), under(old)],
        ),
    ] {
        let stored = documents
            .store_file(
                db,
                &admin,
                Upload {
                    bytes: format!("{name}\n").as_bytes(),
                    file_name: file,
                },
            )
            .await?;
        let mut tx = boundary
            .begin(&mut client, admin.mutation_context("core.document.create"))
            .await?;
        let document = documents
            .create(
                &mut tx,
                &admin,
                &Draft {
                    name: Some(name.into()),
                    artifact_id: Some(stored.artifact_id.clone()),
                    related,
                    ..Draft::default()
                },
            )
            .await?;
        tx.commit().await?;
        filed.push((document.id, stored.artifact_id));
    }
    let [(a, a_file), (b, _), (c, c_file), (d, _), (e, e_file), (f, _), (g, _), (h, h_file), (i, i_file), (j, j_file), (k, _), (l, l_file), (m, m_file), (n, _), (o, _), (p, _), (q, _), (r, _)] =
        <[_; 18]>::try_from(filed).map_err(|_| "eighteen documents")?;
    // Held while still a contact of its own, then merged like the others. The
    // same IDs merged in tenant 2 say nothing about tenant 1.
    let contact_hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Person {
                person: PersonId::new(held_old)?,
            },
            "Contact held before the merge",
        )
        .await?;
    client
        .execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) VALUES(1,'person',$1::bigint::text,'1'),(1,'person',$2::bigint::text,'1'),(1,'person',$3::bigint::text,'2'),(2,'person','2','1')",
            &[&old, &held_old, &kim_old],
        )
        .await?;
    println!("== concurrent pin and erasure lock ordering");
    prove_pin_commits_while_erasure_waits(
        db,
        &mut client,
        &boundary,
        &documents,
        &admin,
        h,
        &person,
    )
    .await?;
    println!("  ok: person-owned pin committed while erasure waited; fresh check sees it");
    prove_pin_commits_while_erasure_waits(
        db,
        &mut client,
        &boundary,
        &documents,
        &admin,
        i,
        &company,
    )
    .await?;
    println!("  ok: shared company-owned pin committed while erasure waited; fresh check sees it");
    let e_subject = e_file
        .strip_prefix("upload:")
        .ok_or("E's upload is held, not an Artifact")?
        .to_owned();
    // F's delete was confirmed and its job has not finished yet.
    client
        .execute(
            "UPDATE core_documents SET deleting_at=now() WHERE tenant_id=1 AND id=$1",
            &[&f],
        )
        .await?;
    // A follower of A is told of a new revision: the notice must not carry
    // A's name or the change log, which no erasure reaches.
    for sql in [
        "INSERT INTO core_document_access(tenant_id,document_id,user_id,can_view,granted_by) VALUES(1,$1,$2,true,$3)",
        "INSERT INTO core_document_marks(tenant_id,user_id,document_id,following) SELECT 1,$2,$1,true WHERE $3::bigint IS NOT NULL",
    ] {
        client.execute(sql, &[&a, &second.user(), &admin.user()]).await?;
    }
    {
        let renewed = documents
            .store_file(
                db,
                &admin,
                Upload {
                    bytes: b"Ada passport scan, renewed\n",
                    file_name: "ada-passport-renewed.txt",
                },
            )
            .await?;
        let version = documents.get(db, &admin, a).await?.version;
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("core.document.add_revision"),
            )
            .await?;
        documents
            .add_revision(
                &mut tx,
                &admin,
                a,
                version,
                &RevisionInput {
                    artifact_id: Some(renewed.artifact_id),
                    change_log: "Ada renewed passport".into(),
                    ..RevisionInput::default()
                },
            )
            .await?;
        tx.commit().await?;
    }
    let notices: i64 = client
        .query_one(
            "SELECT count(*) FROM notifications WHERE tenant_id=1 AND user_id=$1 AND type='core.document.revision'",
            &[&second.user()],
        )
        .await?
        .get(0);
    ensure(notices == 1, "A's follower is told of its new revision")?;
    client.execute(
        "UPDATE base_artifacts SET retain_until=now()+interval '1 day',legal_hold_at=now(),expires_at=NULL WHERE public_id=$1",
        &[&c_file],
    ).await?;

    println!("== a colleague's AI chat about those records");
    // A document merged into A reads as A, so chat about it is about A.
    let merged = a + 7_000_000;
    client
        .execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) VALUES(1,'core.document.document',$1::bigint::text,$2::bigint::text)",
            &[&merged, &a],
        )
        .await?;
    const DOCUMENT: &str = "core.document.document";
    let thread = chatting(&client, 1, second.user()).await?;
    let mut held_chat = 0;
    for (kind, id, body) in [
        (DOCUMENT, a, "chat: passport"),
        (DOCUMENT, merged, "chat: merged into passport"),
        (DOCUMENT, b, "chat: shared contract"),
        (DOCUMENT, c, "chat: held invoice"),
        (DOCUMENT, j, "chat: referral"),
        (DOCUMENT, j, "chat: referral, held"),
        (DOCUMENT, k, "chat: Kim's passport"),
        (DOCUMENT, l, "chat: held upload"),
        ("company", 1, "chat: company"),
        (DOCUMENT, m, "chat: old licence"),
        (DOCUMENT, n, "chat: old supplier form"),
        (DOCUMENT, o, "chat: old letter"),
        (DOCUMENT, p, "chat: Kim's old licence"),
    ] {
        held_chat = match chat(&client, 1, second.user(), &thread, (kind, id), body).await? {
            seq if body.ends_with(", held") => seq,
            _ => held_chat,
        };
    }
    // A conversation named by its first message, which is about J.
    let titled = format!("{:032x}", 0xd0_0001);
    client
        .execute(
            "INSERT INTO core_agent_chat_conversations(id,tenant_id,user_id,title) VALUES($1,1,$2,'chat: referral title')",
            &[&titled, &second.user()],
        )
        .await?;
    let source = chat(
        &client,
        1,
        second.user(),
        &(thread.0, titled.clone()),
        (DOCUMENT, j),
        "chat: referral title",
    )
    .await?;
    let conversation: i64 = client
        .query_one(
            "UPDATE core_agent_chat_conversations c SET title_derived=true, created_at=m.created_at FROM core_agent_chat_messages m WHERE c.id=$1 AND m.seq=$2 RETURNING c.seq",
            &[&titled, &source],
        )
        .await?
        .get(0);
    let elsewhere = chatting(&client, 2, 5).await?;
    chat(&client, 2, 5, &elsewhere, (DOCUMENT, a), "chat: tenant 2").await?;
    let message_hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "core/agent.chat_message".into(),
                id: held_chat,
            },
            "Chat evidence for a dispute",
        )
        .await?;
    let title_hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "core/agent.chat_conversation".into(),
                id: conversation,
            },
            "Conversation name is evidence too",
        )
        .await?;

    println!("== access request: person 1");
    let access = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Access,
                person: PersonId::new(1)?,
                identifiers: Vec::new(),
                company: OrganisationId::new(1)?,
            },
        )
        .await?;
    let mut located = None;
    for (store, _, found) in privacy.locate(db, &admin, access.id).await? {
        if store == STORE {
            located = Some(
                found
                    .kinds
                    .iter()
                    .map(|k| (k.kind.clone(), k.by_person))
                    .collect::<Vec<_>>(),
            );
        }
    }
    ensure(
        located
            == Some(vec![
                (DOCUMENT.to_owned(), 15),
                ("core/agent.chat_message".to_owned(), 9),
            ]),
        "locate counts the fifteen documents related to person 1 or a contact merged into them, F too, and the nine messages about the ones only person 1 has",
    )?;
    let access = privacy
        .verify(
            &mut client,
            &admin,
            access.id,
            access.version,
            "Passport checked at counter",
            &[],
        )
        .await?;
    let access = privacy
        .approve(&mut client, &admin, access.id, access.version)
        .await?;
    let access = settle(&privacy, &client, &admin, access.id).await?;
    ensure(access.status == "completed", "the access request completed")?;
    let (_, bytes, _) = privacy
        .request_document(db, &admin, access.id, None)
        .await?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let bundle: Value = {
        use std::io::Read;
        let mut text = String::new();
        zip.by_name("export.json")?.read_to_string(&mut text)?;
        serde_json::from_str(&text)?
    };
    let records = bundle["stores"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["store"] == STORE)
        .map(|s| s["records"].clone())
        .ok_or("export has no documents store")?;
    let exported: Vec<i64> = records["documents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["id"].as_i64())
        .collect();
    println!("  exported documents: {exported:?}");
    ensure(
        exported == vec![a, b, c, e, g, h, i, j, l, m, n, o, q, r],
        "A, B, C, E, G, H, I, J, L and the merged contacts' M, N, O, Q and R are exported; D, F (deleting), K and P are not",
    )?;
    let chats: Vec<&str> = records["ai_chat_messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["body"].as_str())
        .collect();
    ensure(
        chats
            == [
                "chat: passport",
                "chat: merged into passport",
                "chat: held invoice",
                "chat: referral",
                "chat: referral, held",
                "chat: held upload",
                "chat: old licence",
                "chat: old letter",
                "chat: referral title",
            ],
        &format!("chat about the documents only person 1 has is exported, no other: {chats:?}"),
    )?;
    ensure(
        records["documents"][0]["revisions"][0]["file_name"] == "ada-passport.txt",
        "each document is exported with its revisions",
    )?;
    let mut files = Vec::new();
    for index in 0..zip.len() {
        use std::io::Read;
        let mut entry = zip.by_index(index)?;
        if entry.name()?.contains("document-") {
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            files.push(text);
        }
    }
    println!("  exported files: {files:?}");
    ensure(
        files.len() == 11
            && [
                "Ada passport scan",
                "Ada supplier contract",
                "Ada disputed invoice",
                "Ada bank letter",
                "Ada signed agreement",
                "Ada shared signed agreement",
                "Ada old licence",
                "Ada old supplier form",
                "Ada old letter",
                "Ada club form",
            ]
            .iter()
            .all(|name| files.iter().any(|f| f.contains(name))),
        "the eleven clean files (two of A) are in the export, read through the owner",
    )?;

    let g_revision: i64 = client
        .query_one(
            "SELECT id FROM core_document_revisions WHERE tenant_id=1 AND document_id=$1",
            &[&g],
        )
        .await?
        .get(0);
    privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "core.document.revision".into(),
                id: g_revision,
            },
            "Bank dispute pending",
        )
        .await?;

    ensure(
        !chat_bodies(&client).await?.iter().any(|b| b == "[erased]"),
        "nothing is erased by an export",
    )?;
    let l_attachment: i64 = client
        .query_one(
            "SELECT id FROM base_media_attachments WHERE tenant_id=1 AND subject_type='core.document.upload' AND subject_id=$1",
            &[&l_file.strip_prefix("upload:").ok_or("L's upload is held, not an Artifact")?],
        )
        .await?
        .get(0);
    privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "base/media/attachment".into(),
                id: l_attachment,
            },
            "Scan needed for a claim",
        )
        .await?;

    println!("== erasure request: person 1");
    let erasure = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person: PersonId::new(1)?,
                identifiers: Vec::new(),
                company: OrganisationId::new(1)?,
            },
        )
        .await?;
    let erasure = privacy
        .verify(
            &mut client,
            &admin,
            erasure.id,
            erasure.version,
            "Signed request, ID checked",
            &[],
        )
        .await?;
    let decided = erasure_approval::decide(
        db,
        &app,
        &privacy,
        &admin,
        &second.clone().presenting_step_up(&code(&second_key, 0)),
        &erasure,
        true,
    )
    .await?;
    let erased = settle(&privacy, &client, &admin, decided.id).await?;
    for store in erased.stores.iter().filter(|s| s.store == STORE) {
        println!(
            "  store {} result={}",
            store.store,
            serde_json::to_string(&store.result)?
        );
    }
    ensure(erased.status == "completed", "the erasure completed")?;
    let deleted: i64 = erased
        .stores
        .iter()
        .filter(|s| s.store == STORE)
        .flat_map(|s| {
            s.result
                .as_ref()
                .and_then(|r| r["actions"].as_array().cloned())
                .unwrap_or_default()
        })
        .filter(|a| a["kind"] == "core.document.document" && a["action"] == "deleted")
        .filter_map(|a| a["count"].as_i64())
        .sum();
    ensure(
        deleted == 6,
        "the certificate counts A, E, F, M, Q and R deleted",
    )?;
    let left: i64 = client
        .query_one(
            "SELECT count(*) FROM core_documents WHERE tenant_id=1 AND id = ANY($1)",
            &[&vec![a, e, f, m, q, r]],
        )
        .await?
        .get(0);
    ensure(
        left == 0,
        "A, E, F, M, Q and R are removed when the erasure finishes",
    )?;
    let deleted: bool = client
        .query_one(
            "SELECT bool_and(deleted_at IS NOT NULL) FROM base_artifacts WHERE public_id=ANY($1)",
            &[&vec![a_file, m_file]],
        )
        .await?
        .get(0);
    ensure(deleted, "A's and M's files are deleted")?;
    let held_file = client
        .query_opt(
            "SELECT state, bytes_removed_at IS NOT NULL FROM base_media_attachments WHERE tenant_id=1 AND subject_type='core.document.upload' AND subject_id=$1",
            &[&e_subject],
        )
        .await?
        .map(|row| (row.get::<_, String>(0), row.get::<_, bool>(1)));
    ensure(
        held_file == Some(("erased".into(), true)),
        "E's held upload is an erased Media file whose bytes are removed",
    )?;
    let j_bytes_removed: bool = client
        .query_one(
            "SELECT bytes_removed_at IS NOT NULL FROM base_media_attachments WHERE tenant_id=1 AND subject_type='core.document.upload' AND subject_id=$1",
            &[&j_file.strip_prefix("upload:").ok_or("J's upload is held, not an Artifact")?],
        )
        .await?
        .get(0);
    ensure(
        j_bytes_removed,
        "J's erased upload loses its bytes while a held message keeps J",
    )?;
    let media_names: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type LIKE 'base/media/%' AND (coalesce(old_values::text,'') || coalesce(new_values::text,'')) LIKE '%ada-medical.txt%'",
            &[],
        )
        .await?
        .get(0);
    ensure(media_names == 0, "no Media audit value holds E's file name")?;
    for needle in [
        "Ada passport scan",
        "Ada medical note",
        "Ada old licence",
        "Ada medical card",
        "Ada club form",
    ] {
        ensure(
            !on_disk(std::path::Path::new(&root), needle.as_bytes())?,
            &format!("no stored file holds {needle:?}"),
        )?;
    }
    for needle in [
        "Ada passport scan",
        "ada-passport.txt",
        "Ada medical note",
        "ada-medical.txt",
        "Ada old payslip",
        "ada-payslip.txt",
        "Ada renewed passport",
        "Ada old licence",
        "ada-licence.txt",
        "Ada medical card",
        "ada-card.txt",
        "Ada club form",
    ] {
        ensure(
            holding(&client, needle).await? == 0,
            &format!("no document row or document audit value holds {needle:?}"),
        )?;
    }
    let links = |id: i64| {
        let client = &client;
        async move {
            Ok::<Vec<String>, Box<dyn std::error::Error>>(client
                .query("SELECT record_kind FROM core_document_links WHERE tenant_id=1 AND document_id=$1 ORDER BY record_kind", &[&id])
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect())
        }
    };
    ensure(
        links(b).await? == vec!["company".to_owned()],
        "B keeps its company link and loses the person link",
    )?;
    ensure(
        documents.get(db, &admin, b).await?.name == "Ada supplier contract",
        "B is kept as shared",
    )?;
    ensure(
        links(n).await? == vec!["company".to_owned()]
            && documents.get(db, &admin, n).await?.name == "Ada old supplier form",
        "N is kept as shared and loses the merged contact's link",
    )?;
    ensure(
        documents.get(db, &admin, o).await?.name == "Ada old letter"
            && links(o).await? == vec!["person".to_owned()],
        "O is kept under the hold its contact had before the merge",
    )?;
    ensure(
        documents.get(db, &admin, p).await?.name == "Kim old licence",
        "P, filed under a contact merged into person 2, is untouched",
    )?;
    ensure(
        documents
            .get(db, &admin, c)
            .await
            .is_ok_and(|d| d.name == "Ada disputed invoice")
            && links(c).await? == vec!["person".to_owned()],
        "C is kept under its file's legal hold",
    )?;
    ensure(
        documents.get(db, &admin, d).await?.name == "Company price list",
        "D is untouched",
    )?;
    ensure(
        documents
            .get(db, &admin, g)
            .await
            .is_ok_and(|d| d.name == "Ada bank letter")
            && links(g).await? == vec!["person".to_owned()],
        "G is kept under its revision's privacy hold",
    )?;
    for (id, expected_name, expected_links, artifact) in [
        (h, "Ada signed agreement", vec!["person".to_owned()], h_file),
        (
            i,
            "Ada shared signed agreement",
            vec!["company".to_owned(), "person".to_owned()],
            i_file,
        ),
    ] {
        ensure(
            documents.get(db, &admin, id).await?.name == expected_name,
            "protected document terms remain unchanged",
        )?;
        ensure(
            links(id).await? == expected_links,
            "protected document links remain intact",
        )?;
        let pin = client
            .query_one(
                "SELECT p.revision,r.id FROM core_document_revision_protections p JOIN core_document_revisions r ON r.tenant_id=p.tenant_id AND r.document_id=p.document_id AND r.revision=p.revision WHERE p.tenant_id=1 AND p.document_id=$1",
                &[&id],
            )
            .await?;
        let (revision, revision_id): (i32, i64) = (pin.get(0), pin.get(1));
        ensure(
            revision == 1 && revision_id > 0,
            "protected exact revision remains resolvable",
        )?;
        let retained: bool = client
            .query_one(
                "SELECT deleted_at IS NULL FROM base_artifacts WHERE public_id=$1",
                &[&artifact],
            )
            .await?
            .get(0);
        ensure(retained, "protected document file bytes remain available")?;
    }

    println!("== AI chat after the erasure");
    let mut expected = vec![
        "[erased]",
        "[erased]",
        "chat: shared contract",
        "chat: held invoice",
        "[erased]",
        "chat: referral, held",
        "chat: Kim's passport",
        "chat: held upload",
        "chat: company",
        "[erased]",
        "chat: old supplier form",
        "chat: old letter",
        "chat: Kim's old licence",
        "[erased]",
        "chat: tenant 2",
    ];
    let bodies = chat_bodies(&client).await?;
    ensure(
        bodies == expected,
        &format!("only unheld chat about erased documents is erased: {bodies:?}"),
    )?;
    ensure(
        documents.get(db, &admin, j).await?.name == "Ada medical referral",
        "J is kept with its held message",
    )?;
    ensure(
        documents.get(db, &admin, l).await?.name == "Ada medical scan",
        "L is kept under its upload's hold, and so is the chat about it",
    )?;
    ensure(
        documents.get(db, &admin, k).await?.name == "Kim passport scan",
        "K is untouched",
    )?;
    ensure(
        chat_title(&client, conversation).await? == "chat: referral title",
        "the held conversation name stays",
    )?;
    privacy
        .release_hold(&mut client, &admin, message_hold.id, "Dispute closed")
        .await?;
    privacy
        .release_hold(&mut client, &admin, title_hold.id, "Dispute closed")
        .await?;
    privacy
        .release_hold(&mut client, &admin, contact_hold.id, "Dispute closed")
        .await?;
    let swept = app
        .services
        .get::<bilibi_base::schedule::Schedule>("base/schedule.store")?
        .run_now(
            &mut client,
            &admin,
            bilibi_privacy::SWEEP_SCHEDULE,
            jiff::Timestamp::now(),
        )
        .await?;
    ensure(swept.is_ok(), "the owed cleanup is queued")?;
    for _ in 0..60 {
        if documents.get(db, &admin, j).await.is_err()
            && documents.get(db, &admin, o).await.is_err()
        {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    ensure(
        documents.get(db, &admin, j).await.is_err() && documents.get(db, &admin, o).await.is_err(),
        "the owed cleanup erases J and O once their holds are released",
    )?;
    expected[5] = "[erased]";
    expected[11] = "[erased]";
    let bodies = chat_bodies(&client).await?;
    ensure(
        bodies == expected,
        &format!("and the messages the holds kept, nothing else: {bodies:?}"),
    )?;
    let name = chat_title(&client, conversation).await?;
    ensure(
        !name.contains("chat: referral title"),
        &format!("the owed cleanup replaces the released conversation name: {name:?}"),
    )?;
    let unlinked: bool = client
        .query_one(
            "SELECT about_kind IS NULL AND about_id IS NULL FROM core_agent_chat_messages WHERE seq=$1",
            &[&source],
        )
        .await?
        .get(0);
    ensure(
        unlinked,
        "the erased message loses its record link with the conversation name",
    )?;

    stop.send(true)?;
    let _ = workers.await;
    println!("document privacy walkthrough passed");
    Ok(())
}
