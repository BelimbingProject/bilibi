//! Manual running-service walkthrough of data-subject requests (ADR 05):
//! access and erasure through every mounted store, with the queue running.
//! Explicit disposable DB only; prints real outcomes and durable state for
//! inspection. Invitation and action regressions also check the exported and persisted
//! state, failing the executable on a contract violation; no test harness.
use bilibi_artifacts::{Artifacts, Reference};
use bilibi_authz::grants::Grants;
use bilibi_base::media::{AttachmentSubject, Media, Rules, Upload};
use bilibi_core::person as person_files;
use bilibi_database::Db;
use bilibi_database::MutationBoundary;
use bilibi_database_pool::{pool_with, PoolLimits};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_personal_data::{Identifier, People, Stores, Subject};
use bilibi_privacy::{
    ConfirmedRecord, HoldTarget, NewRequest, Privacy, RequestKind, RequestView, SERVICE,
};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tokio_postgres::Client;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[path = "support/authenticator.rs"]
mod authenticator;
use authenticator::{code, enroll};

#[path = "support/audit_actions.rs"]
mod audit_actions;
#[path = "support/case_files.rs"]
mod case_files;
#[path = "support/erasure.rs"]
mod erasure_approval;
#[path = "support/invitations.rs"]
mod invitations;
#[path = "support/job_reads.rs"]
mod job_reads;

// The same browser-bound write authority as the masking/export walkthroughs.
struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}
impl bilibi_base::agent_api::plans::PlanAuthority for Browser<'_> {
    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> bilibi_tenancy::ProofFuture<'a, bilibi_base::agent_api::plans::PlanIdentity> {
        Box::pin(async move {
            Ok(bilibi_base::agent_api::plans::PlanIdentity {
                scope: self.app.security.sessions.hold(tx, self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}
async fn write(
    db: &mut Db,
    app: &bilibi_web::App,
    token: &str,
    scope: &Scope,
    key: &str,
    input: Value,
) -> Result<Value> {
    use bilibi_base::agent_api::plans::{PlannedOperation, Plans};
    let answer = app
        .services
        .get::<Plans>("base/agent_api.plans")?
        .submit(
            db,
            scope,
            &Browser { app, token },
            &PlannedOperation {
                key: key.into(),
                input,
            },
        )
        .await?;
    Ok(answer["result"].clone())
}

async fn read(
    db: &mut Db,
    app: &bilibi_web::App,
    scope: &Scope,
    key: &str,
    input: Value,
) -> Result<Value> {
    let registry = app
        .services
        .get::<bilibi_base::agent_api::Registry>("base/agent_api.registry")?;
    Ok(registry.read(db, scope, key, &input).await?["result"].clone())
}

fn show<T: std::fmt::Debug, E: std::fmt::Display>(label: &str, result: std::result::Result<T, E>) {
    match result {
        Ok(value) => println!("{label}: ok {value:?}"),
        Err(error) => println!("{label}: refused — {error}"),
    }
}
fn summary(request: &RequestView) {
    println!(
        "request {} {:?} status={} late={} approved_by={:?} export={:?} certificate={:?}",
        request.id,
        request.kind,
        request.status,
        request.late,
        request.approved_by,
        request.export_artifact,
        request.certificate_artifact
    );
    for store in &request.stores {
        println!(
            "  store {:<32} {:<8} attempts={} error={:?} result={}",
            store.store,
            store.state,
            store.attempts,
            store.last_error,
            store.result.as_ref().map_or("-".into(), Value::to_string)
        );
    }
}
/// Polls until the request leaves `running`, or the wait ends.
async fn settle(
    privacy: &Privacy,
    client: &Client,
    scope: &Scope,
    id: i64,
    seconds: u64,
) -> Result<RequestView> {
    for _ in 0..seconds {
        let request = privacy.request(client, scope, id).await?;
        if request.status != "running" {
            return Ok(request);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(privacy.request(client, scope, id).await?)
}
async fn rows(client: &Client, label: &str, sql: &str) -> Result<()> {
    for row in client.query(sql, &[]).await? {
        println!("{label}: {}", row.get::<_, String>(0));
    }
    Ok(())
}
/// A read-only search of every text and JSON column in the public schema.
async fn search(client: &Client, needles: &[&str]) -> Result<()> {
    let columns = client
        .query(
            "SELECT c.table_name, c.column_name FROM information_schema.columns c \
             JOIN information_schema.tables t ON t.table_schema=c.table_schema AND t.table_name=c.table_name \
             WHERE c.table_schema='public' AND t.table_type='BASE TABLE' \
             AND c.data_type IN ('text','character varying','jsonb','json') ORDER BY 1,2",
            &[],
        )
        .await?;
    for needle in needles {
        let mut hits = Vec::new();
        for column in &columns {
            let (table, name): (String, String) = (column.get(0), column.get(1));
            let found: i64 = client
                .query_one(
                    &format!("SELECT count(*) FROM \"{table}\" WHERE \"{name}\"::text ILIKE '%' || $1 || '%'"),
                    &[needle],
                )
                .await?
                .get(0);
            if found > 0 {
                hits.push(format!("{table}.{name}={found}"));
            }
        }
        println!(
            "search {needle:?}: {}",
            if hits.is_empty() {
                "none".into()
            } else {
                hits.join(", ")
            }
        );
    }
    Ok(())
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
    let step = std::env::args().nth(1);
    let database_url = std::env::var("DATABASE_URL")?;
    let pool = if step.as_deref() == Some("job-read") {
        pool_with(
            &database_url,
            PoolLimits {
                size: 1,
                wait: Duration::from_secs(1),
                independent: 1,
            },
        )?
    } else {
        bilibi_database_pool::pool(&database_url)?
    };
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    // Production seeds (the request flow) build their own app: run them first,
    // in their own process.
    if step.as_deref() == Some("seed") {
        // The seeds open a unit of their own: this one's connection goes back first.
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }
    // File creation and background work require real desks (ADR 19). The
    // generic fixture deliberately leaves its admin unlinked; this proof
    // gives its two independent handlers explicit disposable identities.
    db.get().await?.batch_execute("INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human') ON CONFLICT DO NOTHING; \
        UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
        INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,6,1) ON CONFLICT DO NOTHING; \
        SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35574")?;
    async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        Ok(app.security.guard(db, &login.token).await?)
    }
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let admin_login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &admin_login.token).await?;
    let privacy = app.services.get::<Privacy>(SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    if step.as_deref() == Some("job-read") {
        return job_reads::run(&pool, &app, db, &admin, &privacy, &boundary).await;
    }
    let second = login(db, &app, "ai@agent.my").await?;
    let other = login(db, &app, "manager@other.example.test").await?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let media = app.services.get::<Media>("base/media.store")?;
    let artifacts = app.services.get::<Artifacts>("base/artifacts.store")?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    // The tenant 2 manager may read requests, so isolation shows as an empty
    // list and a missing request rather than a refusal.
    client
        .batch_execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,5,'privacy.request.view') ON CONFLICT DO NOTHING")
        .await?;
    let admin_key = enroll(db, &app, &admin).await?;
    let second_key = enroll(db, &app, &second).await?;
    println!("authenticator enrolled for accounts 4 and 6");
    println!(
        "erasure approval rules published for company 1: policy {}",
        erasure_approval::publish_rules(db, &app, &admin, 1).await?
    );
    let one = OrganisationId::new(1)?;
    let ada = PersonId::new(1)?;
    let kim = PersonId::new(2)?;
    invitations::prepare(&app, &mut client, &admin, &boundary, &privacy).await?;
    audit_actions::prepare(&mut client, &admin).await?;

    println!("== stage 7 regression: detached, shared and held addresses");
    use bilibi_core::address::{
        AddressInput, AddressKind, AddressService, AttachmentInput, PartyId,
    };
    let addresses = app
        .services
        .get::<AddressService>(bilibi_core::address::SERVICE)?;
    // Contacts merged below, once their addresses are filed: two into Ada, one
    // of them held before that, and one into Kim.
    let mut contacts = Vec::new();
    for (code, name) in [
        ("ada_old", "Ada, old contact"),
        ("ada_held", "Ada, held contact"),
        ("kim_old", "Kim, old contact"),
    ] {
        let id: i64 = client
            .query_one(
                "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,$1,$2,'human') RETURNING id",
                &[&code, &name],
            )
            .await?
            .get(0);
        contacts.push(PersonId::new(id)?);
    }
    let mut address_ids = Vec::new();
    for (label, owner) in [
        ("Detached private street", ada),
        ("Shared office street", ada),
        ("Held private street", ada),
        ("Merged private street", contacts[0]),
        ("Shared merged street", contacts[0]),
        ("Merged held street", contacts[1]),
        ("Merged elsewhere street", contacts[2]),
        ("Twice filed street", ada),
        ("Both filed street", ada),
    ] {
        let attached = addresses
            .create_and_attach(
                db,
                &admin,
                PartyId::Person(owner),
                &AddressInput {
                    line1: Some(label.into()),
                    ..Default::default()
                },
                &AttachmentInput::default(),
            )
            .await?;
        let other = match label {
            "Twice filed street" | "Both filed street" => Some(contacts[0]),
            _ => label.starts_with("Shared").then_some(kim),
        };
        let both_live = label == "Both filed street";
        if let Some(other) = other {
            let input = if both_live {
                AttachmentInput {
                    kinds: vec![AddressKind::Billing],
                    is_primary: true,
                    ..Default::default()
                }
            } else {
                AttachmentInput::default()
            };
            addresses
                .attach(
                    db,
                    &admin,
                    attached.address.id,
                    PartyId::Person(other),
                    &input,
                )
                .await?;
        }
        if !both_live {
            addresses
                .detach(
                    db,
                    &admin,
                    attached.attachment.id,
                    attached.attachment.version,
                )
                .await?;
        }
        address_ids.push(attached.address.id.get());
    }
    let address_hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "address".into(),
                id: address_ids[2],
            },
            "Detached address legal hold",
        )
        .await?;
    println!(
        "detached address IDs {address_ids:?}; hold {}",
        address_hold.id
    );

    let contact_hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Person {
                person: contacts[1],
            },
            "Contact held before the merge",
        )
        .await?;
    println!(
        "contacts {contacts:?} merge into Ada, Ada and Kim; hold {}",
        contact_hold.id
    );
    // The same IDs merged in tenant 2 say nothing about tenant 1.
    client
        .execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) VALUES(1,'person',$1::bigint::text,'1'),(1,'person',$2::bigint::text,'1'),(1,'person',$3::bigint::text,'2'),(2,'person','2','1')",
            &[&contacts[0].get(), &contacts[1].get(), &contacts[2].get()],
        )
        .await?;

    println!("== a colleague's AI chat about those addresses");
    client
        .batch_execute(&format!(
            "WITH app AS (INSERT INTO core_agent_connections(tenant_id,user_id,agent_id,expires_at) \
               VALUES(1,{user},'walkthrough-app',now()+interval '1 day') RETURNING id), \
             thread AS (INSERT INTO core_agent_chat_conversations(id,tenant_id,user_id,title) \
               VALUES(md5('address chat'),1,{user},'Address chat') RETURNING id) \
             INSERT INTO core_agent_chat_messages(id,conversation_id,tenant_id,user_id,direction,connection_id,body,status,about_kind,about_id) \
             SELECT md5(m.body),thread.id,1,{user},'staff',app.id,m.body,'read','address',m.about::text FROM app,thread, \
               (VALUES('address chat: private',{}),('address chat: shared',{}),('address chat: held',{}), \
                ('address chat: merged',{}),('address chat: merged, shared',{}),('address chat: merged, held',{}), \
                ('address chat: merged elsewhere',{}),('address chat: twice filed',{})) AS m(body,about)",
            address_ids[0],
            address_ids[1],
            address_ids[2],
            address_ids[3],
            address_ids[4],
            address_ids[5],
            address_ids[6],
            address_ids[7],
            user = second.user(),
        ))
        .await?;

    println!("== stage 9 regression: real reset action stores no actor identity copy");
    let staff = login(db, &app, "staff@example.test").await?;
    let _ = enroll(db, &app, &staff).await?;
    let reset = app
        .user
        .reset_two_factor_by_email(db, "staff@example.test")
        .await?;
    println!("installation reset result: {reset:?}");
    rows(&client, "reset target evidence", "SELECT new_values::text FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='user_two_factor_reset' AND auditable_id='3' ORDER BY id").await?;

    // A normalized, non-secret document on the existing subject account.
    // Use an inactive resource too: disclosure must not filter it away.
    let (provider, _) = app
        .user
        .save_identity_configuration(
            db,
            &admin,
            1,
            None,
            bilibi_core::user::IdentityConfiguration {
                label: "Privacy SCIM fixture".into(),
                protocol: json!({"issuer":"https://identity.example.test","client_id":"bilibi"}),
                ..Default::default()
            },
            None,
        )
        .await?;
    client.execute("INSERT INTO user_scim_users(tenant_id,provider_id,resource_id,user_id,person_id,affiliation_id,document,active) \
        VALUES(1,$1,'privacy-resource',1,1,1,'{\"schemas\":[\"urn:ietf:params:scim:schemas:core:2.0:User\"],\"id\":\"privacy-resource\",\"externalId\":\"privacy-external\",\"userName\":\"manager@example.test\",\"name\":{\"givenName\":\"Ada\",\"familyName\":\"Manager\"},\"active\":false}',false)", &[&provider]).await?;

    println!("== stores");
    println!("{:?}", privacy.stores().collect::<Vec<_>>());

    println!("== person 1 gets an attachment and a document");
    {
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("privacy.walkthrough.configure"),
            )
            .await?;
        // The certificate prints through Chromium (A4).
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
    let subject = AttachmentSubject {
        kind: person_files::ATTACHMENT_SUBJECT,
        id: "1",
    };
    let attachment = media
        .upload_attachment(
            db,
            &admin,
            subject,
            Upload {
                filename: "passport.txt".into(),
                bytes: b"Ada passport scan\n".to_vec(),
            },
            Rules::default(),
        )
        .await?;
    {
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("privacy.walkthrough.attach"),
            )
            .await?;
        media
            .submit_attachments(&mut tx, &admin, subject, &[attachment.public_id.as_str()])
            .await?;
        tx.commit().await?;
    }
    let document = artifacts
        .for_owner(&admin, one, &person_files::FILES)
        .put(
            db,
            Reference {
                subject: "1".into(),
                kind: "evidence".into(),
            },
            b"Ada contract",
            "text/plain",
        )
        .await?;
    println!(
        "attachment {} submitted; document {}",
        attachment.public_id, document.id
    );

    let people = Stores::installed()?
        .get("core/person.people")
        .ok_or("missing Person store")?
        .1
        .handler;
    let subject = Subject {
        people: People::new(ada, []),
        identifiers: vec![],
        confirmed: vec![],
    };
    for (break_lookup, missing, remaining) in [
        (
            "ALTER TABLE base_media_attachments RENAME TO walkthrough_missing_attachments",
            "base/media/attachment",
            "core.person document",
        ),
        (
            "ALTER TABLE base_artifacts RENAME TO walkthrough_missing_artifacts",
            "core.person document",
            "base/media/attachment",
        ),
    ] {
        let tx = client.transaction().await?;
        tx.batch_execute(break_lookup).await?;
        let located = people.locate(&tx, &admin, &subject).await?;
        assert!(located.kinds.iter().all(|count| count.kind != missing));
        for kind in ["person", remaining] {
            assert!(
                located
                    .kinds
                    .iter()
                    .any(|count| count.kind == kind && count.by_person == 1),
                "locate must retain the {kind} count after an optional query fails: {located:?}",
            );
        }
        tx.query_one("SELECT 1", &[]).await?;
        tx.rollback().await?;
    }

    println!("== case files: attachments on a record about a person (#478)");
    case_files::install(&client, media.clone()).await?;
    client
        .batch_execute("INSERT INTO walkthrough_cases(tenant_id,id,person_id) VALUES(1,101,1),(1,202,2) ON CONFLICT DO NOTHING")
        .await?;
    for (case, filename, text) in [
        ("101", "ada-case-note.txt", "Ada case note\n"),
        ("202", "kim-case-note.txt", "Kim case note\n"),
    ] {
        let subject = AttachmentSubject {
            kind: case_files::CASE,
            id: case,
        };
        let file = media
            .upload_attachment(
                db,
                &admin,
                subject,
                Upload {
                    filename: filename.into(),
                    bytes: text.as_bytes().to_vec(),
                },
                Rules::default(),
            )
            .await?;
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("privacy.walkthrough.case_file"),
            )
            .await?;
        media
            .submit_attachments(&mut tx, &admin, subject, &[file.public_id.as_str()])
            .await?;
        tx.commit().await?;
        println!(
            "case {case} ({}): attachment {} submitted on subject {}",
            if case == "101" { "Ada" } else { "Kim" },
            file.public_id,
            case_files::CASE
        );
    }

    // Queue workers, as the app runs them.
    let executor = bilibi_base::queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_base::queue::Config::default(),
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let workers = tokio::spawn(executor.run(stopped));

    println!("== stage 8 regression: save a Contacts CSV before erasure");
    use bilibi_base::bulk_data::{BulkData, ExportState, Pass};
    let bulk = app
        .services
        .get::<BulkData>(bilibi_base::bulk_data::SERVICE)?;
    let export_input = json!({"record_type":"core/person.contacts","filter":"{}","columns":["name","code","email","phone"]});
    let saved_export = write(
        db,
        &app,
        &admin_login.token,
        &admin,
        "base.bulk_data.export.start",
        export_input.clone(),
    )
    .await?["id"]
        .as_i64()
        .ok_or("export start returned no ID")?;
    for _ in 0..120 {
        if bulk.export(&mut client, &admin, saved_export).await?.state != ExportState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (_, before_csv) = bulk.export_file(db, &admin, saved_export).await?;
    let saved_artifact: String = client
        .query_one(
            "SELECT artifact FROM base_bulk_data_exports WHERE tenant_id=1 AND id=$1",
            &[&saved_export],
        )
        .await?
        .get(0);
    println!(
        "saved export {saved_export}: contains Ada={}, email={}",
        String::from_utf8_lossy(&before_csv).contains("Ada Manager"),
        String::from_utf8_lossy(&before_csv).contains("ada@example.test")
    );

    println!("== issue 571: a Contacts import and a child file hold Ada's data before erasure");
    // One row that is refused (an unknown kind), so nothing is written and
    // the run keeps her email as its source key, with the file whole.
    let ada_import = bulk
        .upload(
            db,
            &admin,
            "core/person.contacts",
            "ada-contacts.csv",
            b"Ref,Full name,Kind,E-mail\r\nada@example.test,Ada Manager,robot,ada@example.test\r\n",
        )
        .await?
        .map_err(|why| format!("contacts upload refused: {why}"))?;
    let fixed_value = "Ada Manager <ada@example.test>";
    let personal_mapping = json!({"fields": [
        {"field": "name", "value": fixed_value}, {"field": "kind", "column": "Kind"},
        {"field": "email", "column": "E-mail"}
    ], "source_key": "Ref", "duplicates": "skip"});
    let saved_mapping = write(db,
        &app,
        &admin_login.token,
        &admin,
        "base.bulk_data.mapping.save",
        json!({"record_type": "core/person.contacts", "name": "Ada fixed value", "mapping": personal_mapping}),
    )
    .await?;
    let saved_mapping_id = saved_mapping["id"]
        .as_i64()
        .ok_or("saved mapping returned no ID")?;
    let version = bulk.run(&**client, &admin, ada_import).await?.version;
    write(
        db,
        &app,
        &admin_login.token,
        &admin,
        "base.bulk_data.import.start",
        json!({"run_id": ada_import, "version": version, "mapping": personal_mapping}),
    )
    .await?;
    for _ in 0..120 {
        if !bulk
            .run(&**client, &admin, ada_import)
            .await?
            .state
            .working()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // A file of the child record type, uploaded and never run: its rows would
    // name contacts, so the same erasure must reach it.
    let child_import = bulk
        .upload(
            db,
            &admin,
            "core/affiliation.affiliations",
            "ada-affiliations.csv",
            b"Email,Role\r\nada@example.test,Director\r\n",
        )
        .await?
        .map_err(|why| format!("affiliations upload refused: {why}"))?;
    let address_import = bulk
        .upload(
            db,
            &admin,
            "core.address.create",
            "ada-addresses.csv",
            b"Address line 1\r\nDetached private street\r\n",
        )
        .await?
        .map_err(|why| format!("address upload refused: {why}"))?;
    let racing_address_import = bulk
        .upload(
            db,
            &admin,
            "core.address.person.create_and_attach",
            "ada-racing-address.csv",
            b"Address line 1\r\nConcurrent private street\r\n",
        )
        .await?
        .map_err(|why| format!("attached address upload refused: {why}"))?;
    let keyed: i64 = client
        .query_one(
            "SELECT count(*) FROM base_bulk_data_rows WHERE tenant_id=1 AND run_id=$1 AND source_key='ada@example.test' AND row_data IS NOT NULL",
            &[&ada_import],
        )
        .await?
        .get(0);
    show(
        "failed rows of the import before erasure",
        bulk.failed_rows(db, &admin, ada_import, Pass::Run)
            .await
            .map(|(_, bytes, _)| String::from_utf8_lossy(&bytes).contains("ada@example.test")),
    );
    println!("import {ada_import}: rows keyed by Ada's email={keyed}; fixed personal value and saved mapping stored; child file {child_import} uploaded");
    if keyed != 1 {
        return Err("the import did not record Ada's row before erasure".into());
    }

    println!("== failed publication leaves durable, unreadable reservations");
    // Fail after Artifacts has synced the bytes, not before reservation or IO.
    // Both callers of erasable_documents must clean these up; another subject
    // is a control that the approved grant must not enumerate or delete.
    client.batch_execute("CREATE FUNCTION walkthrough_fail_publish() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
        IF OLD.ready_at IS NULL AND NEW.ready_at IS NOT NULL THEN RAISE EXCEPTION 'walkthrough publication failure'; END IF; RETURN NEW; END $$; \
        CREATE TRIGGER walkthrough_fail_publish BEFORE UPDATE ON base_artifacts FOR EACH ROW EXECUTE FUNCTION walkthrough_fail_publish();").await?;
    show(
        "CSV publication",
        artifacts
            .for_owner(&admin, one, &bilibi_base::bulk_data::FILES)
            .put(
                db,
                Reference {
                    subject: format!("export:{saved_export}"),
                    kind: "export".into(),
                },
                &before_csv,
                "text/csv",
            )
            .await,
    );
    for subject in ["1", "2"] {
        show(
            &format!("person {subject} document publication"),
            artifacts
                .for_owner(&admin, one, &person_files::FILES)
                .put(
                    db,
                    Reference {
                        subject: subject.into(),
                        kind: "evidence".into(),
                    },
                    b"Private unpublished document",
                    "text/plain",
                )
                .await,
        );
    }
    client.batch_execute("DROP TRIGGER walkthrough_fail_publish ON base_artifacts; DROP FUNCTION walkthrough_fail_publish();").await?;
    let reservations = client.query("SELECT public_id,owner_id,subject,storage_root FROM base_artifacts WHERE tenant_id=1 AND ready_at IS NULL ORDER BY id", &[]).await?;
    for row in &reservations {
        let id: String = row.get("public_id");
        let path = std::path::Path::new(row.get::<_, &str>("storage_root")).join(&id);
        let bytes = std::fs::read(&path)?;
        println!(
            "reservation before erasure: owner={} subject={} durable_bytes={} CSV_original={}",
            row.get::<_, &str>("owner_id"),
            row.get::<_, &str>("subject"),
            bytes.len(),
            bytes == before_csv
        );
    }
    show(
        "subject read excludes unpublished document",
        artifacts
            .subject_documents(&client, &admin, &person_files::FILES, "1")
            .await
            .map(|documents| documents.len()),
    );
    // Published records-grade controls must still be reported, never purged.
    for held in [false, true] {
        let owned = artifacts.for_owner(&admin, one, &person_files::FILES);
        let retained = owned
            .put_retained(
                db,
                Reference {
                    subject: "1".into(),
                    kind: "evidence".into(),
                },
                b"Retained personal document",
                "text/plain",
                bilibi_artifacts::Retention {
                    retain_until: std::time::SystemTime::now() + Duration::from_secs(86400),
                    legal_hold: held,
                    reason: Some("Walkthrough retention control".into()),
                },
            )
            .await?;
        println!("retained document {} legal_hold={held}", retained.id);
    }

    println!("== access request for person 1");
    let access = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Access,
                person: ada,
                identifiers: vec![Identifier::Email("ada@example.test".into())],
                company: one,
            },
        )
        .await?;
    println!("received {} due {}", access.id, access.due_at);
    for (store, label, located) in privacy.locate(db, &admin, access.id).await? {
        if store == "core/portal.invitations"
            && (located.kinds.len() != 1
                || located.kinds[0].by_person != 5
                || located.kinds[0].by_identifier != 1
                || !located.candidates.is_empty())
        {
            return Err(
                "invitation locate lost linked rows or offered another Person's record".into(),
            );
        }
        if store == "core/address.addresses" {
            let counts: Vec<i64> = located.kinds.iter().map(|kind| kind.by_person).collect();
            if counts != [8, 5] {
                return Err(format!(
                    "eight addresses are Ada's or her merged contacts', with five messages about the ones only she has: {counts:?}"
                )
                .into());
            }
        }
        println!("  locate {store} ({label}): {located:?}");
    }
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
    let access = settle(&privacy, &client, &admin, access.id, 120).await?;
    summary(&access);
    match privacy.request_document(db, &admin, access.id, None).await {
        Ok((content_type, bytes, name)) => {
            let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.clone()))?;
            let entries: Vec<String> = (0..zip.len())
                .filter_map(|i| {
                    zip.by_index(i)
                        .ok()
                        .map(|f| format!("{:?} ({} bytes)", f.name(), f.size()))
                })
                .collect();
            println!("export entries: {entries:?}");
            let bundle: Value = {
                use std::io::Read;
                let mut text = String::new();
                zip.by_name("export.json")?.read_to_string(&mut text)?;
                serde_json::from_str(&text).unwrap_or(Value::Null)
            };
            invitations::disclosure(&bundle)?;
            audit_actions::disclosure(&bundle)?;
            for store in bundle["stores"].as_array().into_iter().flatten() {
                if store["store"] == "core/user.accounts" {
                    println!("SCIM access disclosure: {}", store["records"]["accounts"]);
                }
                if store["store"] == "core/address.addresses" {
                    println!("detached address disclosure: {}", store["records"]);
                    let listed = |list: &str, field: &str| -> Vec<String> {
                        store["records"][list]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|entry| entry[field].as_str().map(str::to_owned))
                            .collect()
                    };
                    let chat = listed("ai_chat_messages", "body");
                    if chat
                        != [
                            "address chat: private",
                            "address chat: held",
                            "address chat: merged",
                            "address chat: merged, held",
                            "address chat: twice filed",
                        ]
                    {
                        return Err(format!("address chat disclosure: {chat:?}").into());
                    }
                    let lines = listed("addresses", "line1");
                    if lines
                        != [
                            "Detached private street",
                            "Shared office street",
                            "Held private street",
                            "Merged private street",
                            "Shared merged street",
                            "Merged held street",
                            "Twice filed street",
                            "Both filed street",
                        ]
                    {
                        return Err(format!("address disclosure: {lines:?}").into());
                    }
                    let both = &store["records"]["addresses"][7]["attachments"];
                    if *both
                        != json!([
                            {"kinds": [], "primary": false},
                            {"kinds": ["billing"], "primary": true},
                        ])
                    {
                        return Err(format!("both live attachments: {both}").into());
                    }
                }
                if store["store"] == "wt_cases/cases.files" {
                    println!(
                        "case files disclosure: {} files {}",
                        store["records"], store["files"]
                    );
                }
            }
            let stores: Vec<String> =
                bundle
                    .get("stores")
                    .and_then(Value::as_array)
                    .map_or(vec![], |all| {
                        all.iter()
                            .map(|s| {
                                let records: usize = s["records"].as_object().map_or(0, |kinds| {
                                    kinds
                                        .values()
                                        .filter_map(Value::as_array)
                                        .map(Vec::len)
                                        .sum()
                                });
                                format!(
                                    "{}: {records} records, {} files",
                                    s["store"],
                                    s["files"].as_array().map_or(0, Vec::len)
                                )
                            })
                            .collect()
                    });
            println!("export {name} {content_type} {} bytes", bytes.len());
            for store in stores {
                println!("  {store}");
            }
        }
        Err(error) => println!("export download: refused — {error}"),
    }
    rows(
        &client,
        "audit action",
        "SELECT event||' actor='||actor_id||' '||payload::text FROM base_audit_actions \
         WHERE event='artifacts.read' ORDER BY id DESC LIMIT 2",
    )
    .await?;
    println!(
        "case files of another person, under Ada's grant: {:?}",
        case_files::refused()
    );
    println!("== a reader who sees a field masked needs a reason for the export");
    client
        .batch_execute("INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id,mode) VALUES(1,4,'persons','email','mask')")
        .await?;
    show(
        "download with no reason",
        privacy
            .request_document(db, &admin, access.id, None)
            .await
            .map(|(_, bytes, _)| bytes.len()),
    );
    show(
        "download with a reason",
        privacy
            .request_document(db, &admin, access.id, Some("Ticket 9001"))
            .await
            .map(|(_, bytes, _)| bytes.len()),
    );
    rows(
        &client,
        "audit action",
        "SELECT event||' actor='||actor_id||' '||payload::text FROM base_audit_actions WHERE event='privacy.export.revealed' ORDER BY id",
    )
    .await?;
    client
        .batch_execute("DELETE FROM field_restrictions WHERE tenant_id=1 AND role_id=4 AND table_id='persons' AND field_id='email'")
        .await?;

    println!("== due notices: an open request due tomorrow");
    let portable = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Portability,
                person: ada,
                identifiers: Vec::new(),
                company: one,
            },
        )
        .await?;
    let portable = privacy
        .verify(
            &mut client,
            &admin,
            portable.id,
            portable.version,
            "Identity checked",
            &[],
        )
        .await?;
    let portable = privacy
        .approve(&mut client, &admin, portable.id, portable.version)
        .await?;
    let portable = settle(&privacy, &client, &admin, portable.id, 60).await?;
    let (_, bytes, _) = privacy
        .request_document(db, &admin, portable.id, None)
        .await?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let bundle: Value = serde_json::from_reader(zip.by_name("export.json")?)?;
    invitations::disclosure(&bundle)?;
    audit_actions::disclosure(&bundle)?;
    println!(
        "invitation portability: linked invitation and registration exported without identifiers"
    );

    let open = privacy
        .receive(
            &mut client,
            &second,
            NewRequest {
                kind: RequestKind::Access,
                person: kim,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let open = privacy
        .verify(
            &mut client,
            &admin,
            open.id,
            open.version,
            "Phone call, account details confirmed",
            &[],
        )
        .await?;
    // Stands in for twenty days passing.
    client
        .execute(
            "UPDATE base_privacy_requests SET due_at=clock_timestamp()+interval '1 day' WHERE tenant_id=1 AND id=$1",
            &[&open.id],
        )
        .await?;
    let schedule = app
        .services
        .get::<bilibi_base::schedule::Schedule>("base/schedule.store")?;
    show(
        "run before an operator enables it",
        schedule
            .run_now(
                &mut client,
                &admin,
                bilibi_privacy::DUE_SCHEDULE,
                jiff::Timestamp::now(),
            )
            .await
            .map(|r| r.is_ok()),
    );
    app.services
        .get::<Grants>("base/authz.grants")?
        .set_system(
            db,
            &admin,
            bilibi_base::schedule::PRINCIPAL,
            bilibi_base::schedule::EXECUTE,
            Some(true),
        )
        .await?;
    for run in 1..=2 {
        show(
            &format!("run {run} after enabling"),
            schedule
                .run_now(
                    &mut client,
                    &admin,
                    bilibi_privacy::DUE_SCHEDULE,
                    jiff::Timestamp::now(),
                )
                .await
                .map(|r| r.is_ok()),
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    rows(
        &client,
        "notice",
        "SELECT user_id||' '||title||' '||url FROM notifications WHERE tenant_id=1 AND type='privacy.request' ORDER BY id",
    )
    .await?;
    rows(
        &client,
        "request",
        "SELECT id||' notified='||(due_notified_at IS NOT NULL) FROM base_privacy_requests WHERE tenant_id=1 ORDER BY id",
    )
    .await?;
    rows(
        &client,
        "schedule run",
        "SELECT trigger||' '||status||' '||coalesce(output_excerpt,'') FROM base_schedule_runs ORDER BY id",
    )
    .await?;
    let version = privacy.request(&**client, &admin, open.id).await?.version;
    privacy
        .refuse(
            &mut client,
            &admin,
            open.id,
            version,
            "Withdrawn by the person",
        )
        .await?;

    println!("== tenant 2 sees none of tenant 1's requests");
    show(
        "tenant 2 list",
        privacy
            .requests(&**client, &other, "", false, 0, 50)
            .await
            .map(|r| r.1),
    );
    show(
        "tenant 2 read",
        privacy
            .request(&**client, &other, access.id)
            .await
            .map(|r| r.id),
    );

    // Placed on a contact before it was merged into Ada, this hold keeps all of
    // her (merged-contacts-walkthrough); released, the erasure reaches it all.
    privacy
        .release_hold(&mut client, &admin, contact_hold.id, "Inquiry closed")
        .await?;
    println!("== erasure for person 1, with the affiliation store failing first");
    // Pause a real export at artifact publication, after it has read Contacts.
    // The erasure must not run beside this reader: it gives way and retries,
    // then invalidates both saved copies.
    client.batch_execute("SELECT pg_advisory_lock(18203591); \
        CREATE FUNCTION walkthrough_export_gate() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
        IF NEW.owner_id='base.bulk_data' THEN PERFORM pg_advisory_xact_lock(18203591); END IF; RETURN NEW; END $$; \
        CREATE TRIGGER walkthrough_export_gate BEFORE INSERT ON base_artifacts FOR EACH ROW EXECUTE FUNCTION walkthrough_export_gate();").await?;
    let racing_export = write(
        db,
        &app,
        &admin_login.token,
        &admin,
        "base.bulk_data.export.start",
        export_input.clone(),
    )
    .await?["id"]
        .as_i64()
        .ok_or("racing export returned no ID")?;
    for attempt in 0..120 {
        let blocked: bool = client.query_one("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid=18203591 AND NOT granted)", &[]).await?.get(0);
        if blocked {
            println!("racing export {racing_export} paused after reading Contacts");
            break;
        }
        if attempt == 119 {
            return Err("export did not reach publication gate".into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    client
        .batch_execute(
            "CREATE OR REPLACE FUNCTION walkthrough_fail() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'walkthrough failure'; END $$; \
             DROP TRIGGER IF EXISTS walkthrough_fail ON person_affiliations; \
             CREATE TRIGGER walkthrough_fail BEFORE UPDATE ON person_affiliations FOR EACH ROW EXECUTE FUNCTION walkthrough_fail();",
        )
        .await?;
    let erasure = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person: ada,
                identifiers: vec![Identifier::Email("ada@example.test".into())],
                company: one,
            },
        )
        .await?;
    // An event that names no person but carries Ada's email: a candidate only.
    let event_id: i64 = client
        .query_one(
            "INSERT INTO base_events(tenant_id,publisher,name,version,subject,event_key,payload,trace_id) \
             VALUES(1,'walkthrough','walkthrough.contact_noted',1,'note:1','privacy-walkthrough-1',\
             '{\"from\":\"Ada Manager\",\"reply_to\":\"ADA@example.test\",\"phone\":\"+60 12-345 6789\"}','walkthrough') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    let unrelated: i64 = client
        .query_one(
            "INSERT INTO base_events(tenant_id,publisher,name,version,subject,event_key,payload,trace_id) \
             VALUES(1,'walkthrough','walkthrough.contact_noted',1,'note:2','privacy-walkthrough-2',\
             '{\"reply_to\":\"ada@example.test\",\"about\":\"someone else\"}','walkthrough') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    for (store, _, located) in privacy.locate(db, &admin, erasure.id).await? {
        if !located.candidates.is_empty() {
            println!(
                "  candidates in {store}: {:?}",
                located
                    .candidates
                    .iter()
                    .map(|c| (&c.id, &c.summary))
                    .collect::<Vec<_>>()
            );
        }
    }
    show(
        "confirm a record that is not a candidate",
        privacy
            .verify(
                &mut client,
                &admin,
                erasure.id,
                erasure.version,
                "Signed request, ID checked",
                &[ConfirmedRecord {
                    store: "base/events.payloads".into(),
                    kind: "base/events.event".into(),
                    id: "999999".into(),
                }],
            )
            .await
            .map(|r| r.status),
    );
    // Only the first event is the person's; the second is left alone.
    let erasure = privacy
        .verify(
            &mut client,
            &admin,
            erasure.id,
            erasure.version,
            "Signed request, ID checked",
            &[ConfirmedRecord {
                store: "base/events.payloads".into(),
                kind: "base/events.event".into(),
                id: event_id.to_string(),
            }],
        )
        .await?;
    println!("confirmed event {event_id}; left event {unrelated} unconfirmed");
    let sent = privacy
        .submit_erasure(&mut client, &admin, erasure.id, erasure.version)
        .await?;
    println!(
        "sent for approval: awaiting {} in round {}",
        sent.approval_awaiting,
        sent.approval_request.is_some()
    );
    show(
        "approve the erasure outside its approval case",
        privacy
            .approve(&mut client, &second, erasure.id, sent.version)
            .await
            .map(|r| r.status),
    );
    show(
        "decide it with a code as whoever received and verified it",
        erasure_approval::vote(
            db,
            &app,
            &admin.clone().presenting_step_up(&code(&admin_key, 0)),
            &sent,
            true,
        )
        .await,
    );
    client
        .batch_execute(
            "SELECT pg_advisory_lock(18203592); \
        CREATE FUNCTION walkthrough_address_gate() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
        PERFORM pg_advisory_xact_lock(18203592); RETURN NEW; END $$; \
        CREATE TRIGGER walkthrough_address_gate BEFORE INSERT ON addresses FOR EACH ROW \
        WHEN (NEW.line1='Concurrent private street') EXECUTE FUNCTION walkthrough_address_gate();",
        )
        .await?;
    let version = bulk
        .run(&**client, &admin, racing_address_import)
        .await?
        .version;
    write(
        db,
        &app,
        &admin_login.token,
        &admin,
        "base.bulk_data.import.start",
        json!({"run_id": racing_address_import, "version": version, "mapping": {"fields": [
            {"field": "person_id", "value": ada.get().to_string()},
            {"field": "attachment.kinds", "value": r#"["other"]"#},
            {"field": "address.line1", "column": "Address line 1"}
        ]}}),
    )
    .await?;
    for attempt in 0..120 {
        let blocked: bool = client.query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid=18203592 AND NOT granted)", &[],
        ).await?.get(0);
        if blocked {
            break;
        }
        if attempt == 119 {
            return Err("address import did not reach its insert gate".into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    erasure_approval::vote(
        db,
        &app,
        &second.clone().presenting_step_up(&code(&second_key, 0)),
        &sent,
        true,
    )
    .await?;
    for attempt in 0..120 {
        let retry: bool = client.query_one(
            "SELECT EXISTS(SELECT 1 FROM base_privacy_request_stores WHERE tenant_id=1 AND request_id=$1 AND store='core/address.addresses' AND last_error='conflict')",
            &[&erasure.id],
        ).await?.get(0);
        if retry {
            break;
        }
        if attempt == 119 {
            return Err("address erasure did not give way to the concurrent import".into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    client.batch_execute("SELECT pg_advisory_unlock(18203592); \
        DROP TRIGGER walkthrough_address_gate ON addresses; DROP FUNCTION walkthrough_address_gate();").await?;
    // Issue 572: the erasure asks for its guard for two seconds, then gives
    // way with `conflict` for Queue to retry. It never waits on the export
    // inside its own transaction, where Queue's row for its job is locked.
    for attempt in 0..240 {
        let gave_way: bool = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM base_privacy_request_stores WHERE tenant_id=1 AND request_id=$1 AND store='core/person.people' AND last_error='conflict')",
                &[&erasure.id],
            )
            .await?
            .get(0);
        if gave_way {
            let original: bool = client
                .query_one(
                    "SELECT name='Ada Manager' FROM persons WHERE tenant_id=1 AND id=1",
                    &[],
                )
                .await?
                .get(0);
            let waiting: bool = client.query_one("SELECT EXISTS(SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING(pid) WHERE l.locktype='advisory' AND NOT l.granted AND a.query LIKE '%bulk-export-%')", &[]).await?.get(0);
            println!("erasure gave way to the publishing export and will retry; source still original={original}; a session left waiting on the guard={waiting}");
            if !original || waiting {
                return Err("the erasure did not give way cleanly to the publishing export".into());
            }
            break;
        }
        if attempt == 239 {
            return Err("erasure did not give way to the publishing export".into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    client
        .batch_execute("SELECT pg_advisory_unlock(18203591)")
        .await?;
    // Dropping the trigger waits for the publication transaction to commit.
    client.batch_execute("DROP TRIGGER walkthrough_export_gate ON base_artifacts; DROP FUNCTION walkthrough_export_gate();").await?;
    let erasure = privacy.request(&**client, &admin, erasure.id).await?;
    println!(
        "approved with a code by the second person: {}",
        erasure.status
    );
    println!("== erasure approval: rejected, sent again, recalled");
    let round = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person: kim,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let round = privacy
        .verify(&mut client, &admin, round.id, round.version, "Letter", &[])
        .await?;
    let first = privacy
        .submit_erasure(&mut client, &admin, round.id, round.version)
        .await?;
    show(
        "refuse it while its approval is open",
        privacy
            .refuse(&mut client, &admin, first.id, first.version, "Changed mind")
            .await
            .map(|r| r.status),
    );
    erasure_approval::vote(
        db,
        &app,
        &second.clone().presenting_step_up(&code(&second_key, 1)),
        &first,
        false,
    )
    .await?;
    let back = privacy.request(&**client, &admin, round.id).await?;
    println!(
        "after rejection: status={} awaiting={} version {} -> {}",
        back.status, back.approval_awaiting, first.version, back.version
    );
    let again = privacy
        .submit_erasure(&mut client, &admin, back.id, back.version)
        .await?;
    println!(
        "sent again: awaiting={} new round={}",
        again.approval_awaiting,
        again.approval_request != first.approval_request
    );
    erasure_approval::recall(db, &app, &admin, &again).await?;
    let recalled = privacy.request(&**client, &admin, round.id).await?;
    println!(
        "after recall: status={} awaiting={}",
        recalled.status, recalled.approval_awaiting
    );
    let refused = privacy
        .refuse(
            &mut client,
            &admin,
            recalled.id,
            recalled.version,
            "Requester withdrew",
        )
        .await?;
    println!("refused once no round is open: {}", refused.status);
    tokio::time::sleep(Duration::from_secs(8)).await;
    summary(&privacy.request(&**client, &admin, erasure.id).await?);
    client
        .batch_execute("DROP TRIGGER walkthrough_fail ON person_affiliations; DROP FUNCTION walkthrough_fail();")
        .await?;
    println!("failure removed; waiting for the retry");
    let erasure = settle(&privacy, &client, &admin, erasure.id, 120).await?;
    summary(&erasure);
    certificate(&privacy, db, &admin, erasure.id).await?;

    println!("== state after erasure");
    invitations::erased(&client).await?;
    audit_actions::kept(&client, &erasure).await?;
    for row in &reservations {
        let id: String = row.get("public_id");
        let path = std::path::Path::new(row.get::<_, &str>("storage_root")).join(&id);
        let state = client.query_one("SELECT ready_at IS NOT NULL,deleted_at IS NOT NULL,purged_at IS NOT NULL FROM base_artifacts WHERE public_id=$1", &[&id]).await?;
        println!("reservation after erasure: owner={} subject={} ready={} deleted={} purged={} bytes_present={}", row.get::<_, &str>("owner_id"), row.get::<_, &str>("subject"), state.get::<_, bool>(0), state.get::<_, bool>(1), state.get::<_, bool>(2), path.exists());
    }
    rows(&client, "retained artifact controls", "SELECT row_to_json(a)::text FROM (SELECT legal_hold_at IS NOT NULL AS legal_hold,deleted_at IS NOT NULL AS deleted,purged_at IS NOT NULL AS purged FROM base_artifacts WHERE tenant_id=1 AND owner_id='core.person' AND subject='1' AND retain_until IS NOT NULL ORDER BY id) a").await?;
    show(
        "direct Artifacts read of old Contacts CSV",
        artifacts
            .for_owner(&admin, one, &bilibi_base::bulk_data::FILES)
            .read(db, &saved_artifact)
            .await
            .map(|file| file.bytes.len()),
    );
    for id in [saved_export, racing_export] {
        show(
            &format!("download old Contacts CSV {id}"),
            bulk.export_file(db, &admin, id)
                .await
                .map(|(_, bytes)| bytes.len()),
        );
    }
    rows(&client, "cached export files", "SELECT row_to_json(a)::text FROM (SELECT e.id,e.state,e.erased_for,a.deleted_at IS NOT NULL AS file_deleted FROM base_bulk_data_exports e JOIN base_artifacts a ON a.tenant_id=e.tenant_id AND a.owner_id='base.bulk_data' AND a.subject='export:'||e.id WHERE e.tenant_id=1 ORDER BY e.id,a.id) a").await?;
    // Issue 600: the invalidations are audited under the documented kind,
    // and an export an erasure has cleaned is marked so the next one skips it.
    let misfiled: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='bulk_data_export'",
            &[],
        )
        .await?
        .get(0);
    rows(&client, "exports after erasure", "SELECT row_to_json(e)::text FROM (SELECT id,state,erased_for,cleaned_at IS NOT NULL AS cleaned,(SELECT count(*) FROM base_audit_mutations m WHERE m.tenant_id=1 AND m.auditable_type='base/bulk_data.export' AND m.auditable_id=x.id::text) AS audited FROM base_bulk_data_exports x WHERE tenant_id=1 ORDER BY id) e").await?;
    println!("export changes audited under the old kind: {misfiled}");
    if misfiled != 0 {
        return Err("an export invalidation was audited under the wrong kind".into());
    }

    println!("== issue 571: the imports hold nothing of Ada after erasure");
    for id in [
        ada_import,
        child_import,
        address_import,
        racing_address_import,
    ] {
        let row = client
            .query_one(
                "SELECT r.state, r.erased_for::text, r.cleaned_at IS NOT NULL, r.source_artifact IS NULL, \
                 (SELECT count(*) FROM base_bulk_data_rows w WHERE w.tenant_id=r.tenant_id AND w.run_id=r.id AND (w.source_key IS NOT NULL OR w.message IS NOT NULL OR w.record_version IS NOT NULL OR w.undo_message IS NOT NULL OR w.row_data IS NOT NULL)), \
                 (SELECT count(*) FROM base_artifacts a WHERE a.tenant_id=r.tenant_id AND a.owner_id='base.bulk_data' AND a.subject=r.id::text AND a.deleted_at IS NULL), \
                 r.file_name, r.header='[]'::jsonb, r.mapping IS NULL \
                 FROM base_bulk_data_runs r WHERE r.tenant_id=1 AND r.id=$1",
                &[&id],
            )
            .await?;
        let (cleaned, unlinked, details, files, file_name, header_empty, mapping_empty): (
            bool,
            bool,
            i64,
            i64,
            String,
            bool,
            bool,
        ) = (
            row.get(2),
            row.get(3),
            row.get(4),
            row.get(5),
            row.get(6),
            row.get(7),
            row.get(8),
        );
        println!(
            "import {id}: state={} erased_for={} cleaned={cleaned} file reference dropped={unlinked} rows still holding import or undo details={details} live files={files} file name={file_name} header empty={header_empty} mapping empty={mapping_empty}",
            row.get::<_, String>(0),
            row.get::<_, String>(1)
        );
        if !cleaned
            || !unlinked
            || details != 0
            || files != 0
            || file_name != "[erased]"
            || !header_empty
            || !mapping_empty
        {
            return Err(format!("import {id} still holds data after the erasure").into());
        }
    }
    let racing_address_erased: bool = client.query_one(
        "SELECT EXISTS(SELECT 1 FROM base_bulk_data_rows r \
         JOIN addresses a ON a.tenant_id=r.tenant_id AND a.id::text=r.record_id \
         JOIN address_person_subjects s ON s.tenant_id=a.tenant_id AND s.address_id=a.id \
         WHERE r.tenant_id=1 AND r.run_id=$1 AND r.pass='run' AND r.outcome='create' \
         AND s.person_id=$2 AND a.line1 IS NULL \
         AND NOT EXISTS(SELECT 1 FROM base_audit_mutations m WHERE m.tenant_id=a.tenant_id \
           AND m.auditable_type='address' AND m.auditable_id=a.id::text \
           AND (m.old_values->>'line1'='Concurrent private street' OR m.new_values->>'line1'='Concurrent private street')))",
        &[&racing_address_import, &ada.get()],
    ).await?.get(0);
    if !racing_address_erased {
        return Err(
            "the concurrent import's private address or audit values escaped erasure".into(),
        );
    }
    let failed_rows = bulk.failed_rows(db, &admin, ada_import, Pass::Run).await;
    let refused = failed_rows.is_err();
    show(
        "download the failed rows of the erased import",
        failed_rows.map(|(_, bytes, _)| bytes.len()),
    );
    let erased = bulk.run(&**client, &admin, ada_import).await?.erased;
    println!("import {ada_import} reads as erased: {erased}");
    if !refused || !erased {
        return Err("the erased import still offers its file".into());
    }
    let erased_run = bulk.run(&**client, &admin, ada_import).await?;
    let erased_undo = write(
        db,
        &app,
        &admin_login.token,
        &admin,
        "base.bulk_data.import.undo",
        json!({"run_id":ada_import,"version":erased_run.version}),
    )
    .await;
    let erased_undo_allowed = erased_undo.is_ok();
    show("undo the erased import", erased_undo);
    if erased_undo_allowed {
        return Err("the erased import could be undone".into());
    }
    let import_get = read(
        db,
        &app,
        &admin,
        "base.bulk_data.import.get",
        json!({"run_id": ada_import}),
    )
    .await?;
    let mapping_list = read(
        db,
        &app,
        &admin,
        "base.bulk_data.mapping.list",
        json!({"record_type": "core/person.contacts"}),
    )
    .await?;
    println!("import.get after erasure: {import_get}");
    println!("mapping.list after erasure: {mapping_list}");
    if import_get["file_name"] != json!("[erased]")
        || import_get["columns"] != json!([])
        || !import_get["mapping"].is_null()
        || import_get.to_string().contains(fixed_value)
        || mapping_list.to_string().contains(fixed_value)
        || mapping_list
            .as_array()
            .is_none_or(|saved| !saved.is_empty())
    {
        return Err("import.get or mapping.list still exposes erased import mapping data".into());
    }
    let mapping_deletions: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/bulk_data.mapping' AND auditable_id=$1::bigint::text AND event='deleted'",
            &[&saved_mapping_id],
        )
        .await?
        .get(0);
    println!("saved mapping {saved_mapping_id}: audited deletions={mapping_deletions}");
    if mapping_deletions != 1 {
        return Err(
            "the saved mapping erasure was not recorded once through MutationBoundary".into(),
        );
    }

    let fresh_export = write(
        db,
        &app,
        &admin_login.token,
        &admin,
        "base.bulk_data.export.start",
        export_input,
    )
    .await?["id"]
        .as_i64()
        .ok_or("fresh export returned no ID")?;
    for _ in 0..120 {
        if bulk.export(&mut client, &admin, fresh_export).await?.state != ExportState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (_, fresh_csv) = bulk.export_file(db, &admin, fresh_export).await?;
    let fresh_csv = String::from_utf8(fresh_csv)?;
    println!(
        "fresh export {fresh_export}: erased stub={}, original name={}, original email={}",
        fresh_csv.contains("erased-1"),
        fresh_csv.contains("Ada Manager"),
        fresh_csv.contains("ada@example.test")
    );
    for id in &address_ids {
        let row = client.query_one("SELECT row_to_json(a)::text FROM (SELECT id,line1,line1 IS NULL AS erased FROM addresses WHERE tenant_id=1 AND id=$1) a", &[id]).await?;
        println!(
            "detached address after erasure: {}",
            row.get::<_, String>(0)
        );
    }
    let chat: Vec<String> = client
        .query(
            "SELECT body FROM core_agent_chat_messages WHERE conversation_id=md5('address chat') ORDER BY seq",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    println!("address chat after erasure: {chat:?}");
    if chat
        != [
            "[erased]",
            "address chat: shared",
            "address chat: held",
            "[erased]",
            "address chat: merged, shared",
            "[erased]",
            "address chat: merged elsewhere",
            "[erased]",
        ]
    {
        return Err("erasure must reach only the chat about the private addresses".into());
    }
    let kept: Vec<i64> = client
        .query(
            "SELECT id FROM addresses WHERE tenant_id=1 AND id=ANY($1) AND line1 IS NOT NULL ORDER BY id",
            &[&address_ids],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    if kept != [1, 2, 4, 6].map(|index| address_ids[index]) {
        return Err(format!("only shared, held and Kim's addresses are kept: {kept:?}").into());
    }
    rows(&client, "reset target evidence after actor erasure", "SELECT new_values::text FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='user_two_factor_reset' AND auditable_id='3' ORDER BY id").await?;
    rows(
        &client,
        "person",
        "SELECT row_to_json(p)::text FROM (SELECT id,name,kind,email FROM persons WHERE id=1) p",
    )
    .await?;
    let merged: Vec<String> = client
        .query(
            "SELECT name FROM persons WHERE tenant_id=1 AND id=ANY($1) ORDER BY id",
            &[&contacts.iter().map(|id| id.get()).collect::<Vec<_>>()],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    if merged != ["[erased]", "[erased]", "Kim, old contact"] {
        return Err(format!("Ada's merged contacts go with her, Kim's stays: {merged:?}").into());
    }
    rows(&client, "user", "SELECT row_to_json(x)::text FROM (SELECT u.id,u.name,i.email,u.person_id,u.affiliation_id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.id=1) x").await?;
    rows(&client, "identity email evidence after erasure", "SELECT count(*)::text FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='user_identity' AND auditable_id=(SELECT identity_id::text FROM users WHERE tenant_id=1 AND id=1) AND (old_values::text LIKE '%manager@example.test%' OR new_values::text LIKE '%manager@example.test%')").await?;
    rows(&client, "affiliation", "SELECT row_to_json(a)::text FROM (SELECT id,person_id,organisation_id,title,work_email FROM person_affiliations WHERE id=1) a").await?;
    rows(&client, "attachment", "SELECT row_to_json(a)::text FROM (SELECT public_id,state,media_asset_id,erased_at IS NOT NULL AS erased FROM base_media_attachments WHERE subject_type='core.person' AND subject_id='1') a").await?;
    rows(&client, "document", "SELECT row_to_json(d)::text FROM (SELECT id,subject,deleted_at IS NOT NULL AS deleted FROM base_artifacts WHERE owner_id='core.person' AND subject='1') d").await?;
    rows(&client, "audit person 1", "SELECT event||' '||old_values::text||' -> '||new_values::text FROM base_audit_mutations WHERE auditable_type='person' AND auditable_id='1' ORDER BY id").await?;
    rows(
        &client,
        "erasure ledger",
        "SELECT row_to_json(e)::text FROM base_audit_erasures e ORDER BY id",
    )
    .await?;
    rows(
        &client,
        "events",
        "SELECT id||' '||payload::text FROM base_events WHERE publisher='walkthrough' ORDER BY id",
    )
    .await?;
    rows(&client, "requests of person 1", "SELECT row_to_json(r)::text FROM (SELECT id,kind,status,identifiers,verification,refused_reason,export_artifact,erased_at IS NOT NULL AS erased FROM base_privacy_requests WHERE person_id=1 ORDER BY id) r").await?;
    let files = walk(std::path::Path::new(&root));
    println!("files under the media root containing the scan: {}", files);
    rows(&client, "case attachment", "SELECT row_to_json(a)::text FROM (SELECT subject_id AS case_id,state,erased_at IS NOT NULL AS erased,bytes_removed_at IS NOT NULL AS bytes_removed,EXISTS (SELECT 1 FROM base_media_assets m WHERE m.id=a.media_asset_id) AS asset_row FROM base_media_attachments a WHERE a.subject_type='wt_cases.case' ORDER BY a.id) a").await?;
    println!(
        "files under the media root holding Ada's case note: {}, Kim's: {}",
        holding(std::path::Path::new(&root), b"Ada case note"),
        holding(std::path::Path::new(&root), b"Kim case note")
    );
    println!(
        "case files of another person, under Ada's grants: {:?}",
        case_files::refused()
    );

    println!("== read-only search for erased values");
    search(
        &client,
        &[
            "ada@example.test",
            "Passport checked",
            "Ada Manager",
            "manager@example.test",
            "Operations Manager",
            "Ada passport",
        ],
    )
    .await?;

    println!("== erasure for person 2 with a hold on their record");
    show(
        "hold on a kind no store declares",
        privacy
            .place_hold(
                &mut client,
                &admin,
                HoldTarget::Record {
                    kind: "core/person.person".into(),
                    id: 2,
                },
                "Typo",
            )
            .await
            .map(|h| h.id),
    );
    let hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "person".into(),
                id: 2,
            },
            "Regulator inquiry 7",
        )
        .await?;
    println!("hold {} placed on person:2", hold.id);
    let identity: i64 = client
        .query_one(
            "SELECT identity_id FROM users WHERE tenant_id=1 AND id=7",
            &[],
        )
        .await?
        .get(0);
    let identity_hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "user_identity".into(),
                id: identity,
            },
            "Sign-in identity evidence",
        )
        .await?;
    let held = privacy
        .receive(
            &mut client,
            &second,
            NewRequest {
                kind: RequestKind::Erasure,
                person: kim,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let held = privacy
        .verify(
            &mut client,
            &second,
            held.id,
            held.version,
            "Email from own address",
            &[],
        )
        .await?;
    let held = erasure_approval::decide(
        db,
        &app,
        &privacy,
        &second,
        &admin.clone().presenting_step_up(&code(&admin_key, 1)),
        &held,
        true,
    )
    .await?;
    let held = settle(&privacy, &client, &admin, held.id, 60).await?;
    summary(&held);
    certificate(&privacy, db, &admin, held.id).await?;
    rows(&client, "held identity", "SELECT i.email||' deleted='||(i.deleted_at IS NOT NULL) FROM user_identities i JOIN users u ON u.identity_id=i.id WHERE u.tenant_id=1 AND u.id=7").await?;
    rows(
        &client,
        "person 2",
        "SELECT row_to_json(p)::text FROM (SELECT id,name,email FROM persons WHERE id=2) p",
    )
    .await?;

    println!("== after release, a new erasure acts on person 2");
    privacy
        .release_hold(&mut client, &admin, hold.id, "Inquiry closed")
        .await?;
    privacy
        .release_hold(
            &mut client,
            &admin,
            identity_hold.id,
            "Identity evidence released",
        )
        .await?;
    let again = privacy
        .receive(
            &mut client,
            &second,
            NewRequest {
                kind: RequestKind::Erasure,
                person: kim,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let again = privacy
        .verify(
            &mut client,
            &second,
            again.id,
            again.version,
            "Email from own address",
            &[],
        )
        .await?;
    // A code is accepted once: wait for the authenticator's next step.
    tokio::time::sleep(Duration::from_secs(31)).await;
    let again = erasure_approval::decide(
        db,
        &app,
        &privacy,
        &second,
        &admin.clone().presenting_step_up(&code(&admin_key, 1)),
        &again,
        true,
    )
    .await?;
    summary(&settle(&privacy, &client, &admin, again.id, 90).await?);
    rows(
        &client,
        "person 2",
        "SELECT row_to_json(p)::text FROM (SELECT id,name,email FROM persons WHERE id=2) p",
    )
    .await?;

    println!("== a hold on an attachment's asset keeps it through erasure");
    let lea: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES(1,'lea_assetheld','Lea Assetheld','human','lea-assetheld@example.test') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    let lea_id = lea.to_string();
    // A custom person field with a value of Lea's, written through Core
    // Person so her audit history holds it too: erasure clears both.
    {
        let fields = app
            .services
            .get::<bilibi_base::custom_fields::CustomFields>(bilibi_base::custom_fields::SERVICE)?;
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("walkthrough.custom-field"),
            )
            .await?;
        fields
            .define(
                &mut tx,
                &admin,
                &bilibi_base::custom_fields::NewField {
                    record_type: "person".into(),
                    key: "licence_note".into(),
                    label: "Licence note".into(),
                    kind: "text".into(),
                    ..Default::default()
                },
            )
            .await?
            .map_err(|errors| format!("{errors:?}"))?;
        tx.commit().await?;
        let people = app
            .services
            .get::<bilibi_core::person::PersonService>(bilibi_core::person::SERVICE)?;
        let held = people.read(db, &admin, PersonId::new(lea)?).await?;
        people
            .update(
                db,
                &admin,
                held.id,
                &bilibi_core::person::Update {
                    version: held.version,
                    identity: bilibi_core::person::PersonInput {
                        name: held.name.clone(),
                        kind: held.kind,
                        email: held.email.clone(),
                        phone: None,
                    },
                    custom: [(
                        "licence_note".to_owned(),
                        json!("Licence LX-4471 seen in person"),
                    )]
                    .into_iter()
                    .collect(),
                },
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        println!("Lea holds a custom licence note, written through Core Person");
    }
    let lea_subject = AttachmentSubject {
        kind: person_files::ATTACHMENT_SUBJECT,
        id: &lea_id,
    };
    let scan = media
        .upload_attachment(
            db,
            &admin,
            lea_subject,
            Upload {
                filename: "lea-licence.txt".into(),
                bytes: b"Lea licence scan\n".to_vec(),
            },
            Rules::default(),
        )
        .await?;
    {
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("privacy.walkthrough.attach"),
            )
            .await?;
        media
            .submit_attachments(&mut tx, &admin, lea_subject, &[scan.public_id.as_str()])
            .await?;
        tx.commit().await?;
    }
    let asset: i64 = client
        .query_one(
            "SELECT media_asset_id FROM base_media_attachments WHERE public_id=$1",
            &[&scan.public_id],
        )
        .await?
        .get(0);
    let asset_hold = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "base/media/asset".into(),
                id: asset,
            },
            "Licence under review",
        )
        .await?;
    println!(
        "hold {} on base/media/asset:{asset} only; the attachment and Lea are not held",
        asset_hold.id
    );
    let lea_request = privacy
        .receive(
            &mut client,
            &second,
            NewRequest {
                kind: RequestKind::Erasure,
                person: PersonId::new(lea)?,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let lea_request = privacy
        .verify(
            &mut client,
            &second,
            lea_request.id,
            lea_request.version,
            "Email from own address",
            &[],
        )
        .await?;
    tokio::time::sleep(Duration::from_secs(31)).await;
    let lea_request = erasure_approval::decide(
        db,
        &app,
        &privacy,
        &second,
        &admin.clone().presenting_step_up(&code(&admin_key, 1)),
        &lea_request,
        true,
    )
    .await?;
    summary(&settle(&privacy, &client, &admin, lea_request.id, 90).await?);
    rows(
        &client,
        "Lea's attachment",
        &format!("SELECT row_to_json(a)::text FROM (SELECT a.state,a.erased_at IS NOT NULL AS erased,a.bytes_removed_at IS NOT NULL AS bytes_removed,EXISTS (SELECT 1 FROM base_media_assets m WHERE m.id=a.media_asset_id) AS asset_row FROM base_media_attachments a WHERE a.public_id='{}') a", scan.public_id),
    )
    .await?;
    println!(
        "files still holding Lea's licence bytes: {}",
        holding(std::path::Path::new(&root), b"Lea licence scan")
    );
    rows(
        &client,
        "Lea",
        &format!("SELECT row_to_json(p)::text FROM (SELECT name,code,email,custom_fields,erased_at IS NOT NULL AS erased FROM persons WHERE id={lea}) p"),
    )
    .await?;
    rows(
        &client,
        "Lea's custom values in her audit history (none may still read LX-4471)",
        &format!("SELECT row_to_json(a)::text FROM (SELECT event,old_values->'custom' AS old_custom,new_values->'custom' AS new_custom FROM base_audit_mutations WHERE auditable_type='person' AND auditable_id='{lea}' ORDER BY id) a"),
    )
    .await?;

    println!("== an approver with only another company's desk cannot start a request");
    // Staff work through explicit desks, never an account affiliation. This
    // independent employee has company 2 only and no tenant-wide management.
    client
        .batch_execute(
            "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,'elsewhere_reviewer','Elsewhere Reviewer','human'); \
             WITH n AS (SELECT nextval(pg_get_serial_sequence('users','id'))::bigint AS user_id), source AS (SELECT i.password_hash FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.id=4), i AS (INSERT INTO user_identities(kind,email,password_hash,last_tenant_id) SELECT 'staff','elsewhere@example.test',source.password_hash,1 FROM n CROSS JOIN source RETURNING id) INSERT INTO users(id,tenant_id,identity_id,name,person_id) SELECT n.user_id,1,i.id,'Elsewhere Reviewer',p.id FROM i CROSS JOIN n CROSS JOIN persons p WHERE p.code='elsewhere_reviewer' AND p.tenant_id=1; \
             INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,u.id,2 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=1 AND i.email='elsewhere@example.test'; \
             INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1,u.id,3 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=1 AND i.email='elsewhere@example.test'; \
             INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,3,'privacy.request.view'),(1,3,'privacy.request.approve') ON CONFLICT DO NOTHING;",
        )
        .await?;
    let elsewhere = login(db, &app, "elsewhere@example.test").await?;
    let filed = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Access,
                person: kim,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let filed = privacy
        .verify(&mut client, &admin, filed.id, filed.version, "Letter", &[])
        .await?;
    let portable_pending = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Portability,
                person: kim,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let portable_pending = privacy
        .verify(
            &mut client,
            &admin,
            portable_pending.id,
            portable_pending.version,
            "Letter",
            &[],
        )
        .await?;
    show(
        "approve it as a Company 002 employee",
        privacy
            .approve(&mut client, &elsewhere, filed.id, filed.version)
            .await
            .map(|r| r.status),
    );
    let request = privacy.request(&**client, &admin, filed.id).await?;
    println!(
        "request {} is still {} with {} store jobs started",
        request.id,
        request.status,
        request.stores.len()
    );

    println!("== 502 requests: the list counts and searches in SQL");
    client
        .batch_execute(
            "INSERT INTO base_privacy_requests(tenant_id,kind,person_id,company_id,received_by,due_at,received_at) \
             SELECT 1,'access',3,1,4,clock_timestamp()+interval '30 days',clock_timestamp()-make_interval(mins => g) FROM generate_series(1,502) g",
        )
        .await?;
    let oldest: i64 = client
        .query_one(
            "SELECT min(id) FROM base_privacy_requests WHERE tenant_id=1 AND person_id=3",
            &[],
        )
        .await?
        .get(0);
    let (page, total) = privacy
        .requests(&**client, &admin, "", false, 0, 25)
        .await?;
    println!("first page {} of total {total}", page.len());
    let (found, total) = privacy
        .requests(&**client, &admin, &oldest.to_string(), false, 0, 25)
        .await?;
    println!(
        "search for the oldest ({oldest}): {total} found, ids {:?}",
        found.iter().map(|r| r.id).collect::<Vec<_>>()
    );

    println!("== due notices page past requests no one can be told about");
    client
        .batch_execute(
            "UPDATE base_privacy_requests SET received_by=999999,due_at=clock_timestamp()+interval '1 hour' WHERE tenant_id=1 AND person_id=3; \
             INSERT INTO base_privacy_requests(tenant_id,kind,person_id,company_id,received_by,due_at) \
             VALUES(1,'access',3,1,4,clock_timestamp()+interval '2 days');",
        )
        .await?;
    let last: i64 = client
        .query_one(
            "SELECT max(id) FROM base_privacy_requests WHERE tenant_id=1",
            &[],
        )
        .await?
        .get(0);
    for run in 1..=2 {
        show(
            &format!("due run {run}"),
            schedule
                .run_now(
                    &mut client,
                    &admin,
                    bilibi_privacy::DUE_SCHEDULE,
                    jiff::Timestamp::now(),
                )
                .await
                .map(|r| r.is_ok()),
        );
        tokio::time::sleep(Duration::from_secs(8)).await;
        rows(
            &client,
            "  latest request notified",
            &format!("SELECT (due_notified_at IS NOT NULL)::text FROM base_privacy_requests WHERE id={last}"),
        )
        .await?;
    }
    rows(
        &client,
        "notice",
        &format!("SELECT user_id||' '||title||' | '||body FROM notifications WHERE tenant_id=1 AND type='privacy.request' AND url LIKE '%/{last}'"),
    )
    .await?;

    println!("== erasure approval needs a person, who types the phrase (ADR 05)");
    // Give the viewer an explicit identity and desk along with the admin role
    // and authenticator: independent of the receiving/verifying admin.
    client
        .batch_execute("INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,'privacy_viewer','Lee Viewer','human'); \
            UPDATE users SET person_id=(SELECT id FROM persons WHERE tenant_id=1 AND code='privacy_viewer') WHERE tenant_id=1 AND id=2; \
            INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,2,1); \
            INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,2,4) ON CONFLICT DO NOTHING")
        .await?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    let viewer_key = enroll(db, &app, &viewer).await?;
    // Clear the browser's fresh 2FA window from enrollment, so every decision
    // below stands on the code it presents.
    client
        .execute(
            "UPDATE sessions SET stepped_up_at=NULL,step_up_used_at=NULL,step_up_spent_at=NULL WHERE tenant_id=1 AND user_id=$1",
            &[&viewer.user()],
        )
        .await?;
    let admin_agent = agent(&app, db, &admin, "walkthrough-admin-agent").await?;
    let viewer_agent = agent(&app, db, &viewer, "walkthrough-viewer-agent").await?;
    let by_agent = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person: kim,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let by_agent = privacy
        .verify(
            &mut client,
            &admin,
            by_agent.id,
            by_agent.version,
            "Letter",
            &[],
        )
        .await?;
    let by_agent = privacy
        .submit_erasure(&mut client, &admin, by_agent.id, by_agent.version)
        .await?;
    show(
        "the agent of whoever received and verified it decides",
        erasure_approval::vote(db, &app, &admin_agent, &by_agent, true).await,
    );
    show(
        "a queued job for the independent person decides",
        erasure_approval::vote(db, &app, &viewer.clone().in_job(), &by_agent, true).await,
    );
    // The connection holds Full access and carries both the person's code and
    // the right phrase; only the person themselves can approve.
    let with_code = viewer_agent
        .clone()
        .presenting_step_up(&code(&viewer_key, 0));
    for (label, asker) in [
        ("without their code", &viewer_agent),
        ("with their code", &with_code),
    ] {
        let answer = erasure_approval::vote(db, &app, asker, &by_agent, true).await;
        ensure_refused(
            &format!("the independent person's agent approves {label}"),
            answer,
            "Only a person can approve a permanent deletion",
        )?;
    }
    for (label, typed) in [
        ("without the phrase", ""),
        ("with only the name", "Kim Data"),
        ("with another name", "permanently delete Lee Viewer"),
    ] {
        let answer = erasure_approval::vote_typing(
            db,
            &app,
            &viewer.clone().presenting_step_up(&code(&viewer_key, 0)),
            &by_agent,
            true,
            Some(typed),
        )
        .await;
        ensure_refused(
            &format!("the independent person approves {label}"),
            answer,
            "does not match",
        )?;
    }
    erasure_approval::vote(
        db,
        &app,
        &viewer.clone().presenting_step_up(&code(&viewer_key, 0)),
        &by_agent,
        true,
    )
    .await?;
    let by_agent = privacy.request(&**client, &admin, by_agent.id).await?;
    println!(
        "the independent person approves with the phrase and that same code: {} (approved_by={:?})",
        by_agent.status, by_agent.approved_by
    );
    rows(
        &client,
        "approval audit",
        &format!("SELECT 'actor='||actor_id||' trace='||trace_id FROM base_audit_mutations WHERE auditable_type='base/privacy.request' AND auditable_id='{}' AND new_values->>'status'='approved'", by_agent.id),
    )
    .await?;

    println!("== requests whose details were erased cannot be approved");
    let finished = settle(&privacy, &client, &admin, by_agent.id, 120).await?;
    if finished.status != "completed" {
        return Err("the erasure did not complete".into());
    }
    let engine = app
        .services
        .get::<bilibi_workflow::Engine>(bilibi_workflow::SERVICE)?;
    for pending in [&filed, &portable_pending] {
        let erased = privacy.request(&**client, &admin, pending.id).await?;
        if !erased.erased || erased.status != "verified" || !erased.stores.is_empty() {
            return Err("the pending request was not erased without starting stores".into());
        }
        ensure_refused(
            "approve erased request",
            privacy
                .approve(&mut client, &admin, pending.id, pending.version)
                .await
                .map(|_| ()),
            "The request details were erased",
        )?;
        ensure_refused(
            "approve erased request through Workflow",
            engine
                .transition(
                    db,
                    &admin,
                    "privacy.request",
                    pending.id,
                    "approved",
                    bilibi_workflow::Request::default(),
                )
                .await
                .map(|_| ()),
            "The request details were erased",
        )?;
        let still = privacy.request(&**client, &admin, pending.id).await?;
        if still.status != "verified" || !still.stores.is_empty() {
            return Err("an erased request started after approval was refused".into());
        }
        let refused = privacy
            .refuse(
                &mut client,
                &admin,
                pending.id,
                still.version,
                "Details erased",
            )
            .await?;
        if refused.status != "refused" {
            return Err("the erased request could not be refused".into());
        }
    }

    withheld_and_held(
        &privacy,
        &media,
        &boundary,
        db,
        &mut client,
        &admin,
        one,
        &root,
    )
    .await?;

    stop.send(true)?;
    let _ = workers.await;

    erasure_approval_maintenance(&pool, &app, db, &mut client, &admin, &second, one).await?;
    Ok(())
}

/// Runs Workflow maintenance over an open erasure approval request, proving
/// zero diagnostics (no errors or warnings) and clean reminder delivery.
async fn erasure_approval_maintenance(
    pool: &bilibi_database_pool::Pool,
    app: &bilibi_web::App,
    db: &mut Db,
    client: &mut Client,
    admin: &Scope,
    approver: &Scope,
    one: OrganisationId,
) -> Result<()> {
    println!("== workflow maintenance over an open erasure approval");
    let privacy = app.services.get::<Privacy>(SERVICE)?;
    let perf = app
        .services
        .get::<bilibi_base::perf::Recorder>("base/perf.recorder")?;
    perf.capture_server_logs();
    let (perf_stop, perf_stopped) = tokio::sync::watch::channel(false);
    let perf_pool = pool.clone();
    let perf_writer = tokio::spawn(async move { perf.run(&perf_pool, perf_stopped).await });

    let person_id: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,'sweep_person','Sweep Person','human') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    let person = PersonId::new(person_id)?;
    let request = privacy
        .receive(
            client,
            admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let request = privacy
        .verify(
            client,
            admin,
            request.id,
            request.version,
            "Signed letter",
            &[],
        )
        .await?;
    let sent = privacy
        .submit_erasure(client, admin, request.id, request.version)
        .await?;
    let round = sent
        .approval_request
        .ok_or("erasure approval request missing")?;

    let engine = app
        .services
        .get::<bilibi_workflow::Engine>(bilibi_workflow::SERVICE)?;
    let first_pass = engine.maintain_workflows(db, admin, 100, 30).await?;
    if first_pass.skipped != 0 || first_pass.reconciled == 0 {
        return Err(format!(
            "first maintenance sweep did not reconcile the open erasure cleanly: {first_pass:?}"
        )
        .into());
    }
    let early_reminder: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM base_workflow_approval_notices WHERE tenant_id=1 AND request_id=$1 AND notice_key='reminder:1')",
            &[&round],
        )
        .await?
        .get(0);
    if early_reminder {
        return Err("reminder fired before its reminder threshold elapsed".into());
    }

    let approval_url = format!("/workflow/approvals/{round}");
    let notices_before: i64 = client
        .query_one(
            "SELECT count(*) FROM notifications WHERE tenant_id=1 AND user_id=$1 AND url=$2",
            &[&approver.user(), &approval_url],
        )
        .await?
        .get(0);
    client
        .execute(
            "UPDATE base_workflow_approval_requests SET activated_at = now() - interval '25 hours' WHERE tenant_id=1 AND id=$1",
            &[&round],
        )
        .await?;
    let reminder_pass = engine.maintain_workflows(db, admin, 100, 30).await?;
    if reminder_pass.skipped != 0 || reminder_pass.reconciled == 0 {
        return Err(format!(
            "reminder maintenance sweep did not reconcile cleanly: {reminder_pass:?}"
        )
        .into());
    }
    let reminder_recorded: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM base_workflow_approval_notices WHERE tenant_id=1 AND request_id=$1 AND stage_key='approval' AND seat_key='approver' AND notice_key='reminder:1')",
            &[&round],
        )
        .await?
        .get(0);
    if !reminder_recorded {
        return Err("workflow maintenance did not record the erasure approval reminder".into());
    }
    let notices_after: i64 = client
        .query_one(
            "SELECT count(*) FROM notifications WHERE tenant_id=1 AND user_id=$1 AND url=$2",
            &[&approver.user(), &approval_url],
        )
        .await?
        .get(0);
    if notices_after != notices_before + 1 {
        return Err(format!(
            "expected one reminder notification for approver (before={notices_before}, after={notices_after})"
        )
        .into());
    }
    erasure_approval::recall(db, app, admin, &sent).await?;

    let _ = perf_stop.send(true);
    perf_writer.await??;
    let diagnostics = client
        .query(
            "SELECT severity, source, message, count FROM base_perf_diagnostics ORDER BY severity, source, message",
            &[],
        )
        .await?;
    if !diagnostics.is_empty() {
        let details = diagnostics
            .iter()
            .map(|row| {
                format!(
                    "{} [{}] {} (x{})",
                    row.get::<_, String>(0),
                    row.get::<_, String>(1),
                    row.get::<_, String>(2),
                    row.get::<_, i64>(3),
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!("workflow maintenance recorded diagnostics: {details}").into());
    }
    println!(
        "workflow maintenance over open erasure approval: reconciled={} skipped={} reminder_recorded={} diagnostics=0",
        reminder_pass.reconciled, reminder_pass.skipped, reminder_recorded
    );
    Ok(())
}

/// Media keeps a file that has not cleared its malware check, or whose
/// bytes are gone, out of an export without failing it (#567), and a legal
/// hold keeps drafts and assets from discard, cleanup and deletion (#599).
async fn withheld_and_held(
    privacy: &Privacy,
    media: &Media,
    boundary: &MutationBoundary,
    db: &mut Db,
    client: &mut Client,
    admin: &Scope,
    one: OrganisationId,
    root: &str,
) -> Result<()> {
    println!("== an export lists a file that is not cleared, or gone, instead of failing (#567)");
    let max: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES(1,'max_withheld','Max Withheld','human','max-withheld@example.test') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    let max_id = max.to_string();
    let subject = AttachmentSubject {
        kind: person_files::ATTACHMENT_SUBJECT,
        id: &max_id,
    };
    let mut keys = Vec::new();
    for name in [
        "max-clean.txt",
        "max-pending.txt",
        "max-purged.txt",
        "max-missing.txt",
    ] {
        let file = media
            .upload_attachment(
                db,
                admin,
                subject,
                Upload {
                    filename: name.into(),
                    bytes: format!("Max file {name}\n").into_bytes(),
                },
                Rules::default(),
            )
            .await?;
        let mut tx = boundary
            .begin(client, admin.mutation_context("privacy.walkthrough.attach"))
            .await?;
        media
            .submit_attachments(&mut tx, admin, subject, &[file.public_id.as_str()])
            .await?;
        tx.commit().await?;
        let row = client
            .query_one(
                "SELECT m.id,m.storage_key FROM base_media_attachments a JOIN base_media_assets m ON m.id=a.media_asset_id WHERE a.public_id=$1",
                &[&file.public_id],
            )
            .await?;
        keys.push((row.get::<_, i64>(0), row.get::<_, String>(1)));
    }
    // Stand in for a scan still running, a scanner verdict a manager then
    // purged, and bytes lost from the disk.
    client
        .execute(
            "UPDATE base_media_assets SET scan_state='pending' WHERE id=$1",
            &[&keys[1].0],
        )
        .await?;
    client
        .execute(
            "UPDATE base_media_assets SET scan_state='infected',purge_requested_at=now(),bytes_purged_at=now() WHERE id=$1",
            &[&keys[2].0],
        )
        .await?;
    for (_, key) in &keys[2..] {
        std::fs::remove_file(std::path::Path::new(root).join(key))?;
    }
    let request = privacy
        .receive(
            client,
            admin,
            NewRequest {
                kind: RequestKind::Access,
                person: PersonId::new(max)?,
                identifiers: vec![],
                company: one,
            },
        )
        .await?;
    let request = privacy
        .verify(
            client,
            admin,
            request.id,
            request.version,
            "Seen in person",
            &[],
        )
        .await?;
    let request = privacy
        .approve(client, admin, request.id, request.version)
        .await?;
    let request = settle(privacy, client, admin, request.id, 60).await?;
    summary(&request);
    let (_, bytes, _) = privacy
        .request_document(db, admin, request.id, None)
        .await?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let bundle: Value = serde_json::from_reader(zip.by_name("export.json")?)?;
    let files: Vec<&Value> = bundle["stores"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|store| store["files"].as_array().into_iter().flatten())
        .filter(|file| {
            file["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("max-"))
        })
        .collect();
    for file in &files {
        println!("  export file {file}");
    }
    let entry = |name: &str| files.iter().find(|file| file["name"] == name).copied();
    let clean = entry("max-clean.txt").and_then(|file| file["path"].as_str());
    let clean_bytes = match clean {
        Some(path) => {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut zip.by_name(path)?, &mut text)?;
            text
        }
        None => String::new(),
    };
    let reason = |name: &str| entry(name).and_then(|file| file["withheld"].as_str());
    if request.status != "completed"
        || clean_bytes != "Max file max-clean.txt\n"
        || reason("max-pending.txt") != Some("not_cleared")
        || reason("max-purged.txt") != Some("not_cleared")
        || reason("max-missing.txt") != Some("missing")
        || files
            .iter()
            .filter(|file| file.get("path").is_some())
            .count()
            != 1
    {
        return Err(format!(
            "the export does not withhold Max's files as expected (status {})",
            request.status
        )
        .into());
    }
    println!("export completed: the clean file is in the ZIP; pending and purged are not_cleared, the lost one missing");

    println!(
        "== a legal hold keeps a draft from discard and cleanup, and an asset from deletion (#599)"
    );
    let mut drafts = Vec::new();
    for name in ["max-held-draft.txt", "max-loose-draft.txt"] {
        drafts.push(
            media
                .upload_attachment(
                    db,
                    admin,
                    subject,
                    Upload {
                        filename: name.into(),
                        bytes: format!("Max draft {name}\n").into_bytes(),
                    },
                    Rules::default(),
                )
                .await?,
        );
    }
    let held_row: i64 = client
        .query_one(
            "SELECT id FROM base_media_attachments WHERE public_id=$1",
            &[&drafts[0].public_id],
        )
        .await?
        .get(0);
    let draft_hold = privacy
        .place_hold(
            client,
            admin,
            HoldTarget::Record {
                kind: bilibi_base::media::ATTACHMENT_KIND.into(),
                id: held_row,
            },
            "Draft under review",
        )
        .await?;
    let discarded = media.discard_draft(db, admin, &drafts[0].public_id).await;
    println!("discard the held draft: {discarded:?}");
    if !matches!(discarded, Err(bilibi_base::media::Error::Held)) {
        return Err("a held draft was discarded".into());
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let cleaned = media.cleanup_drafts(db, 1, Duration::from_secs(1)).await?;
    let mut left = Vec::new();
    for draft in &drafts {
        let found: i64 = client
            .query_one(
                "SELECT count(*) FROM base_media_attachments WHERE public_id=$1",
                &[&draft.public_id],
            )
            .await?
            .get(0);
        left.push(found);
    }
    let (held_left, loose_left) = (left[0], left[1]);
    println!("cleanup removed {} draft(s): the held one stays ({held_left}), the loose one goes ({loose_left})", cleaned.removed);
    if held_left != 1 || loose_left != 0 {
        return Err("cleanup did not respect the draft's hold".into());
    }
    privacy
        .release_hold(client, admin, draft_hold.id, "Review done")
        .await?;
    let discarded = media.discard_draft(db, admin, &drafts[0].public_id).await;
    println!("after release, discard: {discarded:?}");
    discarded?;

    let asset = media
        .put_upload(
            db,
            admin,
            "local",
            "walkthrough",
            Upload {
                filename: "max-public.txt".into(),
                bytes: b"Max public note\n".to_vec(),
            },
            None,
        )
        .await?;
    let asset_hold = privacy
        .place_hold(
            client,
            admin,
            HoldTarget::Record {
                kind: bilibi_base::media::ASSET_KIND.into(),
                id: asset.id,
            },
            "Asset under review",
        )
        .await?;
    let deleted = media.delete_asset(db, admin, asset.id).await;
    println!("delete the held asset: {deleted:?}");
    if !matches!(deleted, Err(bilibi_base::media::Error::Held)) {
        return Err("a held asset was deleted".into());
    }
    privacy
        .release_hold(client, admin, asset_hold.id, "Review done")
        .await?;
    let deleted = media.delete_asset(db, admin, asset.id).await;
    println!("after release, delete: {deleted:?}");
    deleted?;
    Ok(())
}
/// Downloads a certificate and prints the readable lines of its PDF text.
async fn certificate(privacy: &Privacy, db: &mut Db, scope: &Scope, id: i64) -> Result<()> {
    match privacy.request_document(db, scope, id, None).await {
        Ok((content_type, bytes, name)) => {
            println!("certificate {name} {content_type} {} bytes", bytes.len());
            // The A4 renderer embeds fonts; read the text back with pdftotext.
            let path = std::env::temp_dir().join(format!("privacy-certificate-{id}.pdf"));
            std::fs::write(&path, &bytes)?;
            match std::process::Command::new("pdftotext")
                .arg(&path)
                .arg("-")
                .output()
            {
                Ok(out) => {
                    for line in String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                    {
                        println!("  | {line}");
                    }
                }
                Err(_) => println!("  (pdftotext not installed: open {})", path.display()),
            }
        }
        Err(error) => println!("certificate: refused — {error}"),
    }
    Ok(())
}
/// A genuine agent connection for `person`: the device grant they approve,
/// redeemed and sealed as the API edge does.
/// Fails the run unless `answer` is a refusal saying `why`.
fn ensure_refused(
    label: &str,
    answer: std::result::Result<(), bilibi_database::Error>,
    why: &str,
) -> Result<()> {
    match answer {
        Err(bilibi_database::Error::Refused(line)) if line.contains(why) => {
            println!("{label}: refused ({line})");
            Ok(())
        }
        other => Err(format!("{label}: expected a refusal, got {other:?}").into()),
    }
}

async fn agent(
    app: &bilibi_web::App,
    db: &mut bilibi_database::Db,
    person: &Scope,
    label: &str,
) -> Result<Scope> {
    use bilibi_core::agent::{AgentAccess, Decision, CLIENT_ID};
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let refused = |step: &'static str| move |error| format!("{label} {step}: {error:?}");
    let start = access
        .start_device(db, CLIENT_ID, label)
        .await
        .map_err(refused("start"))?;
    access
        .decide(db, person, &start.user_code, Decision::Approve)
        .await
        .map_err(refused("approve"))?;
    // The device may poll now rather than after its interval.
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = access
        .exchange(db, CLIENT_ID, &start.device_code)
        .await
        .map_err(refused("redeem"))?;
    let claims = access
        .authenticate(db, &tokens.access_token, None)
        .await
        .map_err(refused("authenticate"))?;
    Ok(access
        .seal(db, &claims, label, None)
        .await
        .map_err(refused("seal"))?)
}
/// Counts files under `root` whose bytes still hold the attachment's text.
fn walk(root: &std::path::Path) -> usize {
    holding(root, b"Ada passpor")
}
/// Counts files under `root` whose bytes contain `needle`.
fn holding(root: &std::path::Path, needle: &[u8]) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                holding(&path, needle)
            } else {
                std::fs::read(&path).map_or(0, |b| {
                    usize::from(b.windows(needle.len()).any(|w| w == needle))
                })
            }
        })
        .sum()
}
