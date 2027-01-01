//! Merged contacts are one person (ADR 05), on a disposable database, through
//! `base/privacy` as an operator runs it.
//!
//! Nora is kept as three contacts: the one that survives, an old one with its
//! own email, file, document and linked account, and one placed under a legal
//! hold; then the other two are merged into the first. An access request
//! recorded on the old contact before the merge must export all three with
//! their files and the account. The erasure approval must name the linked
//! account, which cannot decide it. While the hold on the merged contact
//! lasts, the erasure must keep the whole person; once it is released, the
//! owed cleanup must erase the three contacts, their files and the account.
//! Paul is merged into Nora after the erasure is sent, and an erasure sent
//! before the upgrade names one of two merged contacts: neither may reach
//! further. Paul, his file, and tenant 2, where the same IDs are merged the
//! other way, must never change. Exits non-zero when a check fails.
//!
//! `seed` first, same variables as `requests-walkthrough`. `waiting` stops
//! with the erasure waiting for approval, to look at its pages in a browser.
use bilibi_artifacts::{Artifacts, Reference};
use bilibi_authz::grants::{Direct, Grants};
use bilibi_authz::Reach;
use bilibi_base::media::{AttachmentSubject, Media, Rules, Upload};
use bilibi_base::workflow::Engine;
use bilibi_core::person as person_files;
use bilibi_database::MutationBoundary;
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_privacy::{HoldTarget, NewRequest, Privacy, RequestKind, RequestView, SERVICE};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tokio_postgres::Client;

#[path = "support/authenticator.rs"]
mod authenticator;
#[expect(
    dead_code,
    reason = "the shared erasure support module serves several walkthroughs, and each uses a different part of it"
)]
#[path = "support/erasure.rs"]
mod erasure_approval;
use authenticator::{code, enroll};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn ensure(ok: bool, message: &str) -> Result<()> {
    if ok {
        println!("  ok: {message}");
        Ok(())
    } else {
        Err(format!("contract violated: {message}").into())
    }
}
async fn text(client: &Client, sql: &str, id: i64) -> Result<String> {
    Ok(client.query_one(sql, &[&id]).await?.get(0))
}
/// What the three contacts, the account, the file and the document hold.
async fn state(client: &Client, contacts: [i64; 3], account: i64) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for id in contacts {
        found.push(
            text(
                client,
                "SELECT name||' '||coalesce(email,'-') FROM persons WHERE tenant_id=1 AND id=$1",
                id,
            )
            .await?,
        );
    }
    found.push(
        text(
            client,
            "SELECT name||' '||status FROM users WHERE tenant_id=1 AND id=$1",
            account,
        )
        .await?,
    );
    found.push(
        text(
            client,
            "SELECT state||' removed='||(bytes_removed_at IS NOT NULL) FROM base_media_attachments \
             WHERE tenant_id=1 AND subject_type='core.person' AND subject_id=$1::bigint::text",
            contacts[1],
        )
        .await?,
    );
    found.push(
        text(
            client,
            "SELECT 'document deleted='||(deleted_at IS NOT NULL) FROM base_artifacts \
             WHERE tenant_id=1 AND owner_id='core.person' AND subject=$1::bigint::text",
            contacts[1],
        )
        .await?,
    );
    Ok(found)
}
async fn settle(privacy: &Privacy, client: &Client, scope: &Scope, id: i64) -> Result<RequestView> {
    // Longer than one cold certificate print that times out and retries (#707).
    for _ in 0..240 {
        let request = privacy.request(client, scope, id).await?;
        if !matches!(request.status.as_str(), "running" | "approved") {
            return Ok(request);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(format!("request {id} did not settle").into())
}
async fn verified(
    privacy: &Privacy,
    client: &mut Client,
    scope: &Scope,
    request: &RequestView,
) -> Result<RequestView> {
    Ok(privacy
        .verify(
            client,
            scope,
            request.id,
            request.version,
            "Identity card checked at the counter",
            &[],
        )
        .await?)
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
    let step = std::env::args().nth(1);
    if step.as_deref() == Some("seed") {
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }
    // The file handlers need explicit desks (ADR 19), not an unlinked admin.
    db.get().await?.batch_execute("INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human') ON CONFLICT DO NOTHING; \
        UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
        INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,3,1),(1,4,1),(1,6,1) ON CONFLICT DO NOTHING; \
        SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35574")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let mut scopes = Vec::new();
    for email in ["admin@example.test", "ai@agent.my"] {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        scopes.push(app.security.guard(db, &login.token).await?);
    }
    let [admin, second] = <[Scope; 2]>::try_from(scopes).map_err(|_| "two accounts")?;
    let privacy = app.services.get::<Privacy>(SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let media = app.services.get::<Media>("base/media.store")?;
    let artifacts = app.services.get::<Artifacts>("base/artifacts.store")?;
    let engine = app.services.get::<Engine>(bilibi_workflow::SERVICE)?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    erasure_approval::publish_rules(db, &app, &admin, 1).await?;
    let company = OrganisationId::new(1)?;
    {
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("privacy.walkthrough.configure"),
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
                .put(&mut tx, &admin, Target::Global, key, value)
                .await?;
        }
        tx.commit().await?;
    }

    println!("== Nora is three contacts, Paul is one");
    let mut ids = Vec::new();
    for (code, name, email) in [
        ("nora_tan", "Nora Tan", "nora.tan@example.test"),
        (
            "nora_tan_2",
            "Nora Tan (Penang)",
            "nora.penang@example.test",
        ),
        ("n_tan", "N. Tan", "ntan@example.test"),
        ("paul_lim", "Paul Lim", "paul.lim@example.test"),
    ] {
        ids.push(
            client
                .query_one(
                    "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES(1,$1,$2,'human',$3) RETURNING id",
                    &[&code, &name, &email],
                )
                .await?
                .get::<_, i64>(0),
        );
    }
    let [nora, old, held, paul] = <[i64; 4]>::try_from(ids).map_err(|_| "four contacts")?;
    let contacts = [nora, old, held];
    // Sam's account is linked to the old contact only.
    let account = 3_i64;
    client
        .execute(
            "UPDATE users SET name='Nora Tan',person_id=$1 WHERE tenant_id=1 AND id=$2",
            &[&old, &account],
        )
        .await?;
    for (contact, filename, body) in [
        (old, "nora-permit.txt", "Nora work permit\n"),
        (paul, "paul-permit.txt", "Paul work permit\n"),
    ] {
        let id = contact.to_string();
        let subject = AttachmentSubject {
            kind: person_files::ATTACHMENT_SUBJECT,
            id: &id,
        };
        let file = media
            .upload_attachment(
                db,
                &admin,
                subject,
                Upload {
                    filename: filename.into(),
                    bytes: body.as_bytes().to_vec(),
                },
                Rules::default(),
            )
            .await?;
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("privacy.walkthrough.attach"),
            )
            .await?;
        media
            .submit_attachments(&mut tx, &admin, subject, &[file.public_id.as_str()])
            .await?;
        tx.commit().await?;
    }
    artifacts
        .for_owner(&admin, company, &person_files::FILES)
        .put(
            db,
            Reference {
                subject: old.to_string(),
                kind: "evidence".into(),
            },
            b"Nora tenancy letter",
            "text/plain",
        )
        .await?;

    println!("== a hold and an access request before the merge");
    let hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Person {
                person: PersonId::new(held)?,
            },
            "Tribunal case 12",
        )
        .await?;
    let access = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Access,
                person: PersonId::new(old)?,
                identifiers: vec![],
                company,
            },
        )
        .await?;
    // Tenant 2 merges the same IDs the other way, Paul's included.
    client
        .execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) VALUES\
             (1,'person',$2::bigint::text,$1::bigint::text),(1,'person',$3::bigint::text,$1::bigint::text),\
             (2,'person',$1::bigint::text,$4::bigint::text),(2,'person',$2::bigint::text,$4::bigint::text)",
            &[&nora, &old, &held, &paul],
        )
        .await?;

    let executor = bilibi_base::queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_base::queue::Config::default(),
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let workers = tokio::spawn(executor.run(stopped));

    println!("== the access request reaches all three contacts");
    let access = verified(&privacy, &mut client, &admin, &access).await?;
    let access = privacy
        .approve(&mut client, &admin, access.id, access.version)
        .await?;
    let access = settle(&privacy, &client, &admin, access.id).await?;
    ensure(access.status == "completed", "the access request completed")?;
    let (_, bytes, _) = privacy
        .request_document(db, &admin, access.id, None)
        .await?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let (mut bundle, mut files) = (Value::Null, Vec::new());
    for index in 0..zip.len() {
        use std::io::Read;
        let mut entry = zip.by_index(index)?;
        let mut body = String::new();
        entry.read_to_string(&mut body)?;
        if entry.name()? == "export.json" {
            bundle = serde_json::from_str(&body)?;
        } else {
            files.push(body);
        }
    }
    let records = |store: &str| {
        bundle["stores"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["store"] == store)
            .map(|entry| entry["records"].clone())
            .unwrap_or(Value::Null)
    };
    let people = records("core/person.people");
    ensure(
        people["person"]["email"] == "nora.tan@example.test"
            && people["merged_contacts"][0]["email"] == "nora.penang@example.test"
            && people["merged_contacts"][1]["email"] == "ntan@example.test",
        "the surviving contact and the two merged ones are exported",
    )?;
    ensure(
        files.iter().any(|f| f.contains("Nora work permit"))
            && files.iter().any(|f| f.contains("Nora tenancy letter"))
            && !files.iter().any(|f| f.contains("Paul")),
        "the merged contact's file and document are in the export, Paul's file is not",
    )?;
    ensure(
        records("core/user.accounts")["accounts"][0]["id"] == account,
        "the account linked to the merged contact is exported",
    )?;

    println!("== the erasure approval names the linked account");
    let erasure = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person: PersonId::new(nora)?,
                identifiers: vec![],
                company,
            },
        )
        .await?;
    let erasure = verified(&privacy, &mut client, &admin, &erasure).await?;
    let sent = privacy
        .submit_erasure(&mut client, &admin, erasure.id, erasure.version)
        .await?;
    let round = sent.approval_request.ok_or("no approval round")?;
    let summary: Vec<(String, String)> = engine
        .approval_detail(db, &second, round)
        .await?
        .summary
        .into_iter()
        .take(3)
        .map(|line| (line.label, line.value))
        .collect();
    ensure(
        summary
            == [
                ("Person", "Nora Tan"),
                (
                    "Linked account included in erasure",
                    "Nora Tan (account #3)",
                ),
                (
                    "Merged contacts included in erasure",
                    "N. Tan, Nora Tan (Penang)",
                ),
            ]
            .map(|(label, value)| (label.to_owned(), value.to_owned())),
        &format!("the approver sees the account and the merged contacts: {summary:?}"),
    )?;
    println!("== a merge after sending does not widen the erasure");
    client
        .execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) \
             VALUES(1,'person',$2::bigint::text,$1::bigint::text)",
            &[&nora, &paul],
        )
        .await?;
    let listed: Vec<String> = engine
        .approval_detail(db, &second, round)
        .await?
        .summary
        .into_iter()
        .map(|line| line.value)
        .collect();
    ensure(
        !listed.iter().any(|value| value.contains("Paul")),
        &format!("the approval still lists what was sent: {listed:?}"),
    )?;
    if step.as_deref() == Some("waiting") {
        stop.send(true)?;
        let _ = workers.await;
        println!("erasure {} waits in approval round {round}", sent.id);
        return Ok(());
    }
    let second_key = enroll(db, &app, &second).await?;
    // With the same rights, the account may decide only while it is not hers.
    for key in [
        bilibi_privacy::REQUEST_APPROVE,
        bilibi_privacy::REQUEST_VIEW,
    ] {
        grants
            .set_direct(db, &admin, account, key, Some(Direct::Allow(Reach::All)))
            .await?;
    }
    for (person, may) in [(None, true), (Some(old), false)] {
        client
            .execute(
                "UPDATE users SET person_id=$1 WHERE tenant_id=1 AND id=$2",
                &[&person, &account],
            )
            .await?;
        let login = app
            .user
            .login(
                db,
                "staff@example.test",
                bilibi_walkthrough_fixture::PASSWORD,
            )
            .await?;
        let linked = app.security.guard(db, &login.token).await?;
        let seen = engine.approval_detail(db, &linked, round).await;
        ensure(
            seen.is_ok() == may,
            if may {
                "an unlinked account with the right may decide it"
            } else {
                "the account linked to the merged contact may not"
            },
        )?;
    }

    let mut older_contacts = Vec::new();
    for (code, name) in [("mei_wong", "Mei Wong"), ("m_wong", "M. Wong")] {
        older_contacts.push(
            client
                .query_one(
                    "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,$1,$2,'human') RETURNING id",
                    &[&code, &name],
                )
                .await?
                .get::<_, i64>(0),
        );
    }
    let [named, merged_into_named] =
        <[i64; 2]>::try_from(older_contacts).map_err(|_| "two contacts")?;
    client
        .execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) \
             VALUES(1,'person',$2::bigint::text,$1::bigint::text)",
            &[&named, &merged_into_named],
        )
        .await?;

    println!("== the hold placed before the merge keeps the whole person");
    let before = state(&client, contacts, account).await?;
    erasure_approval::vote(
        db,
        &app,
        &second.clone().presenting_step_up(&code(&second_key, 0)),
        &sent,
        true,
    )
    .await?;
    let kept = settle(&privacy, &client, &admin, sent.id).await?;
    ensure(kept.status == "completed", "the erasure completed")?;
    let after = state(&client, contacts, account).await?;
    ensure(
        after == before,
        &format!("nothing of hers changed: {after:?}"),
    )?;
    let listed = kept
        .stores
        .iter()
        .filter_map(|store| store.result.as_ref())
        .flat_map(|result| result["kept"].as_array().cloned().unwrap_or_default())
        .filter(|entry| entry["reason"] == "legal_hold" && entry["hold"] == hold.id)
        .count();
    ensure(
        listed >= 5,
        "the certificate lists the contacts, the account and the file under that hold",
    )?;
    for (request, person, tenant, allowed) in [
        (sent.id, old, 1_i64, true),
        (sent.id, held, 1, true),
        (sent.id, paul, 1, false),
        (sent.id, old, 2, false),
    ] {
        let answer: bool = client
            .query_one(
                "SELECT base_privacy_erasure_cause($1,$2,$3)",
                &[&tenant, &request, &person],
            )
            .await?
            .get(0);
        ensure(
            answer == allowed,
            &format!("contact {person} in tenant {tenant}: evidence may be cleared = {allowed}"),
        )?;
    }

    println!("== once it is released, the owed cleanup erases the whole person");
    privacy
        .release_hold(&mut client, &admin, hold.id, "Tribunal case closed")
        .await?;
    app.services
        .get::<bilibi_base::schedule::Schedule>("base/schedule.store")?
        .run_now(
            &mut client,
            &admin,
            bilibi_privacy::SWEEP_SCHEDULE,
            jiff::Timestamp::now(),
        )
        .await?
        .map_err(|error| format!("the cleanup was not queued: {error:?}"))?;
    let expected = [
        "[erased] -",
        "[erased] -",
        "[erased] -",
        "[erased] deleted",
        "erased removed=true",
        "document deleted=true",
    ];
    let mut found = Vec::new();
    for _ in 0..120 {
        found = state(&client, contacts, account).await?;
        if found == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    ensure(
        found == expected,
        &format!("all three contacts, the account, the file and the document: {found:?}"),
    )?;
    println!("== an approval from before the upgrade reaches only the named contact");
    let older = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person: PersonId::new(named)?,
                identifiers: vec![],
                company,
            },
        )
        .await?;
    let older = verified(&privacy, &mut client, &admin, &older).await?;
    let older = privacy
        .submit_erasure(&mut client, &admin, older.id, older.version)
        .await?;
    client
        .batch_execute("ALTER TABLE base_privacy_requests DROP COLUMN people")
        .await?;
    client
        .batch_execute(include_str!("../migrations/011-merged-contacts.sql"))
        .await?;
    erasure_approval::vote(
        db,
        &app,
        &second.clone().presenting_step_up(&code(&second_key, 1)),
        &older,
        true,
    )
    .await?;
    let older = settle(&privacy, &client, &admin, older.id).await?;
    ensure(older.status == "completed", "the older erasure completed")?;
    let erased: Vec<i64> = client
        .query(
            "SELECT id::bigint FROM persons WHERE tenant_id=1 AND id=ANY($1) AND erased_at IS NOT NULL",
            &[&vec![named, merged_into_named]],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    ensure(
        erased == [named],
        &format!("only the named contact is erased: {erased:?}"),
    )?;

    for needle in [
        "nora.tan@",
        "nora.penang@",
        "ntan@",
        "Nora Tan",
        "nora-permit",
    ] {
        let left: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type<>'user_identity' \
                 AND strpos(coalesce(old_values::text,'')||coalesce(new_values::text,'')||coalesce(subject_identifier,''),$1)>0",
                &[&needle],
            )
            .await?
            .get(0);
        ensure(left == 0, &format!("no audit value holds {needle:?}"))?;
    }
    let other = text(
        &client,
        "SELECT p.name||' '||p.email||' '||(SELECT string_agg(a.state,',') FROM base_media_attachments a \
         WHERE a.tenant_id=1 AND a.subject_type='core.person' AND a.subject_id=p.id::text) FROM persons p WHERE p.tenant_id=1 AND p.id=$1",
        paul,
    )
    .await?;
    ensure(
        other == "Paul Lim paul.lim@example.test submitted",
        &format!("Paul and his file are untouched: {other}"),
    )?;
    let elsewhere: i64 = client
        .query_one(
            "SELECT count(*) FROM persons WHERE tenant_id=2 AND erased_at IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    ensure(elsewhere == 0, "nobody in tenant 2 was erased")?;

    stop.send(true)?;
    let _ = workers.await;
    println!("merged contacts walkthrough passed");
    Ok(())
}
