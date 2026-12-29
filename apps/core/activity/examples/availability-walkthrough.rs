//! A full first page of overlaps must never hide the next busy colleague.
//! Run with scripts/run-walkthroughs.sh activity-availability.
use bilibi_activity::{Activities, FollowUp, Patch, Reference, WriteError, SERVICE};
use bilibi_agent_api::{page, Registry, WriteHandler};
use bilibi_database::Error;
use bilibi_party_ids::OrganisationId;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_AVAILABILITY").as_deref() != Ok("disposable") {
        return Err("Use BILIBI_AVAILABILITY=disposable on a fresh migrated database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = bilibi_web::App::new(&pool, &format!("http://{addr}"))?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    client.batch_execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         VALUES (1,2,'core.activity.view',true),(1,2,'core.activity.manage',true);
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE
         SELECT n,'staff','staff'||n||'@example.test',password_hash,1
           FROM user_identities CROSS JOIN generate_series(101,152) n WHERE id=1;
         INSERT INTO users(id,tenant_id,identity_id,name)
         SELECT n,1,n,'Colleague '||n FROM generate_series(101,152) n;
         INSERT INTO persons(id,tenant_id,code,name,kind)
         SELECT n,1,'diary_'||n,'Planner '||n,'human' FROM unnest(ARRAY[20,101,103]) n;
         UPDATE users SET person_id=CASE WHEN id=2 THEN 20 ELSE id END WHERE tenant_id=1 AND id IN (2,101,103);
         INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,2,1),(1,101,1),(1,103,1);
         INSERT INTO core_activities(id,tenant_id,company_id,subject,status,starts_at,ends_at,assignee_user_id,created_by)
         OVERRIDING SYSTEM VALUE VALUES
         (1,1,1,'First','scheduled','2030-01-01 09:00Z','2030-01-01 10:30Z',101,2),
         (2,1,1,'Second','scheduled','2030-01-01 09:30Z','2030-01-01 10:15Z',101,101),
         (3,1,1,'Confidential','scheduled','2030-01-01 10:15Z','2030-01-01 11:30Z',126,126),
         (4,1,1,'Moving','scheduled','2030-01-01 10:00Z','2030-01-01 11:00Z',2,2),
         (5,1,1,'Adjacent','scheduled','2030-01-01 11:00Z','2030-01-01 12:00Z',127,127),
         (6,1,1,'Earlier','scheduled','2030-01-01 09:00Z','2030-01-01 10:00Z',128,128);
         INSERT INTO core_activity_tags(tenant_id,activity_id,code)
         SELECT 1,n,'meeting' FROM generate_series(1,6) n;
         INSERT INTO core_activity_guests(tenant_id,activity_id,guest_user_id,role)
         SELECT 1,a,n,'invited' FROM generate_series(101,125) n CROSS JOIN generate_series(1,2) a;
         INSERT INTO core_activity_guests(tenant_id,activity_id,guest_user_id,role,response)
         VALUES (1,3,126,'assignee','declined'),(1,3,129,'invited','declined');"
    ).await?;

    let login = app
        .user
        .login(
            &mut db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(&db, &login.token).await?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let key = "core.activity.availability";
    let mut input = json!({"starts_at":"2030-01-01T10:00:00Z","ends_at":"2030-01-01T11:00:00Z",
        "user_ids":(101..=126).chain([126,127,128,129,2]).collect::<Vec<_>>(),"except_id":4});
    let reply = registry.read(&mut db, &scope, key, &input).await?;
    let rows = reply["result"]["accounts"]
        .as_array()
        .ok_or("missing accounts")?;
    assert_eq!(rows.len(), 30);
    assert_eq!(rows.iter().filter(|r| r["busy"] == true).count(), 26);
    assert_eq!(rows[0], json!({"user_id":2,"busy":false}));
    assert_eq!(rows[1], json!({"user_id":101,"busy":true}));
    assert_eq!(rows[26], json!({"user_id":126,"busy":true}));
    for (row, user) in rows[27..].iter().zip(127..=129) {
        assert_eq!(*row, json!({"user_id":user,"busy":false}));
    }
    assert_eq!(reply["result"], json!({"accounts":rows}));

    // A follow-up goes to a colleague who works in the company: by a desk
    // there (101) or by All desks (130), and to nobody else (131).
    client
        .batch_execute("UPDATE users SET all_desks=true WHERE tenant_id=1 AND id=130")
        .await?;
    let follow_up = FollowUp {
        module: "core/activity",
        kind: "person",
        check: |_, _, _| Box::pin(async { Ok(OrganisationId::new(1).expect("company 1")) }),
    };
    for (assignee, allowed) in [(101, true), (130, true), (131, false)] {
        let task = json!({"record_id":20,"expected_revision":1,"assignee_user_id":assignee,"title":"Call back"});
        let preview = follow_up.preview(&**client, &scope, &task).await;
        println!(
            "Follow-up for {assignee}: {}",
            if preview.is_ok() {
                "accepted"
            } else {
                "refused"
            }
        );
        assert_eq!(
            preview.is_ok(),
            allowed,
            "follow-up for {assignee}: {:?}",
            preview.err()
        );
    }

    let mut too_precise = input.clone();
    too_precise["starts_at"] = json!("2030-01-01T10:00:00.000000001Z");
    assert!(registry
        .read(&mut db, &scope, key, &too_precise)
        .await
        .is_err());
    too_precise["starts_at"] = input["starts_at"].clone();
    too_precise["ends_at"] = json!("2030-01-01T11:00:00.000000001Z");
    assert!(registry
        .read(&mut db, &scope, key, &too_precise)
        .await
        .is_err());

    // More activities than a calendar page and more people than a guest list.
    client.batch_execute(
        "INSERT INTO core_activities(id,tenant_id,company_id,subject,status,starts_at,ends_at,assignee_user_id,created_by) OVERRIDING SYSTEM VALUE
         SELECT n+6,1,1,'Busy','scheduled',
                CASE WHEN n=501 THEN '2030-01-01 10:30Z'::timestamptz ELSE '2030-01-01 10:00Z'::timestamptz END,
                '2030-01-01 11:00Z',CASE WHEN n=501 THEN 152 ELSE 151 END,151
           FROM generate_series(1,501) n;
         INSERT INTO core_activity_tags(tenant_id,activity_id,code)
         SELECT 1,n,'meeting' FROM generate_series(7,507) n;"
    ).await?;
    input["user_ids"] = json!((101..=152).collect::<Vec<_>>());
    let reply = registry.read(&mut db, &scope, key, &input).await?;
    assert_eq!(
        reply["result"]["accounts"][51],
        json!({"user_id":152,"busy":true})
    );

    let mut explicit = json!({"starts_at":"2030-01-01T10:00:00Z","ends_at":"2030-01-01T11:00:00Z",
        "user_ids":[101], "company_id":1});
    let reply = registry.read(&mut db, &scope, key, &explicit).await?;
    assert_eq!(
        reply["result"]["accounts"],
        json!([{"user_id":101,"busy":true}])
    );
    explicit["company_id"] = json!(100);
    assert!(registry
        .read(&mut db, &scope, key, &explicit)
        .await
        .is_err());

    // The guest we did not ask about can still limit the whole entry.
    client.batch_execute(
        "INSERT INTO core_activities(id,tenant_id,company_id,subject,status,starts_at,ends_at,
            assignee_user_id,created_by,shared,related_kind,related_id,location,description,internal_notes,join_url,meeting_type)
         OVERRIDING SYSTEM VALUE VALUES
         (508,1,1,'Budget review','scheduled','2030-01-01 10:00Z','2030-01-01 10:30Z',
            101,101,true,'company','1','Room 7','Bring figures','Staff only',
            'https://meet.example.test/j/12345678901?pwd=invite-fixture','invite-fixture');
         INSERT INTO core_activity_tags(tenant_id,activity_id,code) VALUES(1,508,'meeting');
         INSERT INTO core_activity_guests(tenant_id,activity_id,guest_user_id,role) VALUES(1,508,103,'invited');"
    ).await?;
    explicit["company_id"] = json!(1);
    let summary = json!({"title":"Budget review","starts_at":"2030-01-01T10:00:00Z","ends_at":"2030-01-01T10:30:00Z"});
    let busy = json!([{"user_id":101,"busy":true}]);
    let visible = json!([{"user_id":101,"busy":true,"entries":[summary]}]);
    let masked = json!([{"user_id":101,"busy":true,"entries":[{
        "title":"Scheduled activity","starts_at":"2030-01-01T10:00:00Z","ends_at":"2030-01-01T10:30:00Z"
    }]}]);
    for field in ["subject", "starts_at", "ends_at"] {
        client
            .execute(
                "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id)
             VALUES(1,2,'activities',$1)",
                &[&field],
            )
            .await?;
        let reply = registry.read(&mut db, &scope, key, &explicit).await?;
        assert_eq!(reply["result"]["accounts"], busy, "with {field} withheld");
        client
            .execute(
                "DELETE FROM field_restrictions
             WHERE tenant_id=1 AND role_id=2 AND table_id='activities' AND field_id=$1",
                &[&field],
            )
            .await?;
    }
    for (change, expected) in [
        ("", &visible),
        (
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
          VALUES('core.activity.diary_sharing',1,'user',101,to_jsonb('title'::text),false)",
            &visible,
        ),
        (
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted)
          VALUES('core.activity.diary_sharing',1,'user',103,to_jsonb('busy'::text),false)",
            &busy,
        ),
        (
            "UPDATE base_settings SET value=to_jsonb('title'::text)
          WHERE tenant_id=1 AND key='core.activity.diary_sharing' AND scope_id=103",
            &visible,
        ),
        ("UPDATE core_activities SET subject='Passcode: invite-fixture' WHERE tenant_id=1 AND id=508", &masked),
        ("UPDATE core_activities SET subject='Zoom 123 4567 8901' WHERE tenant_id=1 AND id=508", &masked),
        ("UPDATE core_activities SET subject='Project review' WHERE tenant_id=1 AND id=508",
            &json!([{"user_id":101,"busy":true,"entries":[{
                "title":"Project review","starts_at":"2030-01-01T10:00:00Z","ends_at":"2030-01-01T10:30:00Z"
            }]}]),
        ),
        (
            "UPDATE core_activities SET subject='Planning — https://meet.google.com/abc-defg-hij',join_url=NULL
             WHERE tenant_id=1 AND id=508",
            &masked,
        ),
        (
            "UPDATE core_activities SET subject='Planning — meet.google.com/abc-defg-hij'
             WHERE tenant_id=1 AND id=508",
            &json!([{"user_id":101,"busy":true,"entries":[{
                "title":"Planning — meet.google.com/abc-defg-hij","starts_at":"2030-01-01T10:00:00Z","ends_at":"2030-01-01T10:30:00Z"
            }]}]),
        ),
        (
            "UPDATE core_activities SET subject='Reconcile Jan.xlsx/Feb.xlsx' WHERE tenant_id=1 AND id=508",
            &json!([{"user_id":101,"busy":true,"entries":[{
                "title":"Reconcile Jan.xlsx/Feb.xlsx","starts_at":"2030-01-01T10:00:00Z","ends_at":"2030-01-01T10:30:00Z"
            }]}]),
        ),
        (
            "UPDATE core_activities SET subject='Acme.com renewal' WHERE tenant_id=1 AND id=508",
            &json!([{"user_id":101,"busy":true,"entries":[{
                "title":"Acme.com renewal","starts_at":"2030-01-01T10:00:00Z","ends_at":"2030-01-01T10:30:00Z"
            }]}]),
        ),
        (
            "UPDATE core_activities SET subject='Budget review',description='Bring figures'
              WHERE tenant_id=1 AND id=508;
             WITH provider AS (
                 INSERT INTO user_identity_providers (tenant_id,company_id,public_id,configured_by,method)
                 VALUES (1,1,'diary-walkthrough',2,'oidc') RETURNING id
             )
             INSERT INTO user_scim_users (tenant_id,provider_id,resource_id,user_id,person_id,
                    affiliation_id,document,active)
             SELECT 1,id,'diary-guest',103,103,103,jsonb_build_object('userName','diary-guest'),false
               FROM provider",
            &busy,
        ),
        (
            "UPDATE user_scim_users SET active=true WHERE tenant_id=1 AND user_id=103",
            &visible,
        ),
        (
            "UPDATE core_activities SET shared=false WHERE tenant_id=1 AND id=508",
            &busy,
        ),
        (
            "UPDATE core_activities SET shared=true,company_id=2 WHERE tenant_id=1 AND id=508",
            &busy,
        ),
        (
            "UPDATE core_activities SET company_id=1 WHERE tenant_id=1 AND id=508;
          DELETE FROM user_desks WHERE tenant_id=1 AND user_id=101",
            &busy,
        ),
        (
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,101,1)",
            &visible,
        ),
        (
            "UPDATE base_settings SET value=to_jsonb('details'::text)
           WHERE tenant_id=1 AND key='core.activity.diary_sharing' AND scope_id=101",
            &visible,
        ),
        (
            "UPDATE base_settings SET value=to_jsonb('details'::text)
           WHERE tenant_id=1 AND key='core.activity.diary_sharing' AND scope_id=103;
          UPDATE core_activities
             SET join_url='https://meet.example.test/j/12345678901?pwd=invite-fixture',
                 meeting_type='invite-fixture'
           WHERE tenant_id=1 AND id=508",
            &json!([{"user_id":101,"busy":true,"entries":[{
                "title":"Budget review",
                "starts_at":"2030-01-01T10:00:00Z",
                "ends_at":"2030-01-01T10:30:00Z",
                "location":"Room 7",
                "description":"Bring figures"
            }]}]),
        ),
        (
            "UPDATE core_activities
                SET meeting_type='In person',
                    location='https://meet.example.test/j/999',
                    description='Agenda\nPasscode: 482910'
              WHERE tenant_id=1 AND id=508",
            &json!([{"user_id":101,"busy":true,"entries":[{
                "title":"Budget review",
                "starts_at":"2030-01-01T10:00:00Z",
                "ends_at":"2030-01-01T10:30:00Z",
                "meeting_type":"In person"
            }]}]),
        ),
        (
            "UPDATE core_activities
                SET location='Room 7',
                    description='Bring figures'
              WHERE tenant_id=1 AND id=508",
            &json!([{"user_id":101,"busy":true,"entries":[{
                "title":"Budget review",
                "starts_at":"2030-01-01T10:00:00Z",
                "ends_at":"2030-01-01T10:30:00Z",
                "location":"Room 7",
                "meeting_type":"In person",
                "description":"Bring figures"
            }]}]),
        ),
        (
            "UPDATE core_activities SET shared=false WHERE tenant_id=1 AND id=508",
            &busy,
        ),
        (
            "UPDATE core_activities SET shared=true WHERE tenant_id=1 AND id=508",
            &json!([{"user_id":101,"busy":true,"entries":[{
                "title":"Budget review",
                "starts_at":"2030-01-01T10:00:00Z",
                "ends_at":"2030-01-01T10:30:00Z",
                "location":"Room 7",
                "meeting_type":"In person",
                "description":"Bring figures"
            }]}]),
        ),
    ] {
        client.batch_execute(change).await?;
        let reply = registry.read(&mut db, &scope, key, &explicit).await?;
        assert_eq!(&reply["result"]["accounts"], expected, "after {change}");
    }

    // Long descriptions are bounded cleanly, and per-field restrictions withhold only their field.
    let long_description = "Agenda item ".repeat(60);
    client
        .execute(
            "UPDATE core_activities SET description=$1 WHERE tenant_id=1 AND id=508",
            &[&long_description],
        )
        .await?;
    let reply = registry.read(&mut db, &scope, key, &explicit).await?;
    let excerpt = reply["result"]["accounts"][0]["entries"][0]["description"]
        .as_str()
        .ok_or("missing bounded description")?;
    assert!(excerpt.ends_with('…') && excerpt.chars().count() <= 500);
    client
        .execute(
            "UPDATE core_activities SET description='Bring figures' WHERE tenant_id=1 AND id=508",
            &[],
        )
        .await?;

    // A scheduled call with full details exposes direction and respects field restrictions.
    client.batch_execute(
        "INSERT INTO core_activities(id,tenant_id,company_id,subject,status,direction,starts_at,ends_at,
            assignee_user_id,created_by,shared,related_kind,related_id,description)
         OVERRIDING SYSTEM VALUE VALUES
         (509,1,1,'Supplier check-in','scheduled','outbound','2030-01-01 10:15Z','2030-01-01 10:45Z',
            101,101,true,'company','1','Confirm delivery slot');
         INSERT INTO core_activity_tags(tenant_id,activity_id,code) VALUES(1,509,'call');"
    ).await?;
    let reply = registry.read(&mut db, &scope, key, &explicit).await?;
    assert_eq!(
        reply["result"]["accounts"][0]["entries"][1],
        json!({
            "title":"Supplier check-in",
            "starts_at":"2030-01-01T10:15:00Z",
            "ends_at":"2030-01-01T10:45:00Z",
            "direction":"outbound",
            "description":"Confirm delivery slot"
        })
    );
    for (field, json_key, idx) in [
        ("location", "location", 0usize),
        ("meeting_type", "meeting_type", 0usize),
        ("description", "description", 0usize),
        ("direction", "direction", 1usize),
    ] {
        client
            .execute(
                "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id)
                 VALUES(1,2,'activities',$1)",
                &[&field],
            )
            .await?;
        let reply = registry.read(&mut db, &scope, key, &explicit).await?;
        assert!(
            reply["result"]["accounts"][0]["entries"][idx]
                .get(json_key)
                .is_none(),
            "restricted {field}"
        );
        client
            .execute(
                "DELETE FROM field_restrictions
                 WHERE tenant_id=1 AND role_id=2 AND table_id='activities' AND field_id=$1",
                &[&field],
            )
            .await?;
    }
    client
        .execute(
            "DELETE FROM core_activities WHERE tenant_id=1 AND id=509",
            &[],
        )
        .await?;

    // More than 20 visible overlaps bound the returned entries and set more_entries while keeping busy=true.
    client
        .batch_execute(
            "INSERT INTO core_activities(id,tenant_id,company_id,subject,status,starts_at,ends_at,
            assignee_user_id,created_by,shared,related_kind,related_id)
         OVERRIDING SYSTEM VALUE
         SELECT 510+n,1,1,'Slot '||n,'scheduled','2030-01-01 10:00Z','2030-01-01 10:15Z',
                101,101,true,'company','1'
           FROM generate_series(1,22) n;
         INSERT INTO core_activity_tags(tenant_id,activity_id,code)
         SELECT 1,510+n,'meeting' FROM generate_series(1,22) n;",
        )
        .await?;
    let reply = registry.read(&mut db, &scope, key, &explicit).await?;
    let capped = &reply["result"]["accounts"][0];
    assert_eq!(capped["busy"], true);
    assert_eq!(capped["more_entries"], true);
    assert_eq!(capped["entries"].as_array().map(Vec::len), Some(20));
    client
        .execute(
            "DELETE FROM core_activities WHERE tenant_id=1 AND id BETWEEN 511 AND 532",
            &[],
        )
        .await?;

    let activities = app.services.get::<Activities>(SERVICE)?;

    input["except_id"] = json!(3);
    assert!(registry.read(&mut db, &scope, key, &input).await.is_err());
    input["except_id"] = json!(4);
    input["user_ids"] = json!([101, 5]); // Another tenant.
    assert!(registry.read(&mut db, &scope, key, &input).await.is_err());
    client
        .batch_execute(
            "INSERT INTO core_activity_guests(id,tenant_id,activity_id,guest_user_id,role)
         OVERRIDING SYSTEM VALUE VALUES (9001,1,4,101,'invited'),(9002,1,4,102,'invited');
         UPDATE users SET status='deleted',deleted_at=now() WHERE tenant_id=1 AND id=102;",
        )
        .await?;
    db.release();
    let router = bilibi_web::staff_router(app.clone())
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let page = get_page(addr, &login.token, "/activities/4").await?;
    for (guest, expected) in [(9001, true), (9002, false)] {
        let row = guest_row(&page, guest)?;
        assert_eq!(row.contains(">Busy</span>"), expected, "guest {guest}");
        assert!(!row.contains(">Free</span>"), "guest {guest}");
    }
    assert!(page.contains(">1 guest busy<"));
    let row = guest_row(&page, 9001)?;
    assert!(
        row.contains("Budget review")
            && row.contains("Meeting type: In person · Location: Room 7")
            && row.contains("Bring figures")
    );
    assert!(!row.contains("Staff only") && !row.contains("First"));
    assert!(!row.contains("meet.example.test") && !row.contains("invite-fixture"));
    assert!(!page.contains("id=\"activity-retry-availability\""));
    client
        .execute(
            "UPDATE base_settings SET value=to_jsonb('title'::text)
              WHERE tenant_id=1 AND key='core.activity.diary_sharing' AND scope_id=103",
            &[],
        )
        .await?;
    let narrowed = get_page(addr, &login.token, "/activities/4").await?;
    let narrowed_row = guest_row(&narrowed, 9001)?;
    assert!(
        narrowed_row.contains("Budget review")
            && !narrowed_row.contains("Room 7")
            && !narrowed_row.contains("In person")
            && !narrowed_row.contains("Bring figures")
    );

    let original = activities.get(&db, &scope, 4).await?;
    assert_eq!(original.assignee_user_id, 2);
    let patch = Patch {
        assignee: Some(103),
        ..Patch::default()
    };
    let (_, proposed) = activities
        .preview_update(&**db.get().await?, &scope, 4, original.version, &patch)
        .await?;
    assert_eq!(proposed.assignee, Some(103));
    for active in [false, true] {
        client
            .execute(
                "UPDATE user_scim_users SET active=$1 WHERE tenant_id=1 AND user_id=103",
                &[&active],
            )
            .await?;
        let plan = activities
            .preview_update(&**db.get().await?, &scope, 4, original.version, &patch)
            .await;
        if active {
            assert_eq!(plan?.1.assignee, Some(103));
        } else {
            assert!(
                matches!(plan, Err(WriteError::Invalid(errors)) if errors.iter().any(|e| e.field == "assignee"))
            );
        }

        let connection = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(
                &mut *connection,
                scope.mutation_context("activity.availability.reassign"),
            )
            .await?;
        let saved = activities
            .update(&mut tx, &scope, 4, original.version, &patch)
            .await;
        if active {
            saved?;
            tx.commit().await?;
        } else {
            assert!(
                matches!(saved, Err(WriteError::Invalid(errors)) if errors.iter().any(|e| e.field == "assignee"))
            );
            tx.rollback().await?;
        }
        let persisted = activities.get(&db, &scope, 4).await?;
        let expected = if active {
            (103, original.version + 1)
        } else {
            (2, original.version)
        };
        assert_eq!((persisted.assignee_user_id, persisted.version), expected);
    }

    db.release();
    let admin = app
        .user
        .login(&mut db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let admin_scope = app.security.guard(&db, &admin.token).await?;
    let mut lock_client = bilibi_walkthrough_fixture::checking().await?;
    let related_lock = lock_client.transaction().await?;
    let related = Reference::new("company", "1");
    let records = app
        .services
        .get::<bilibi_records::Records>(bilibi_records::SERVICE)?;
    assert!(records
        .check_for_write(&related_lock, &scope, &related)
        .await?
        .is_ok());
    let lock_pid: i32 = related_lock
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);

    let connection = db.get_mut().await?;
    let mut tx = app
        .mutations
        .begin(
            &mut *connection,
            scope.mutation_context("activity.availability.reassign"),
        )
        .await?;
    let assignment_pid: i32 = tx
        .sql()
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    let race_patch = Patch {
        assignee: Some(104),
        related: Some(Some(related)),
        ..Patch::default()
    };
    let version = original.version + 1;
    let (assignment_result, removal) = {
        let assignment = activities.update(&mut tx, &scope, 4, version, &race_patch);
        tokio::pin!(assignment);
        tokio::select! {
            saved = &mut assignment => {
                saved?;
                return Err("Reassignment completed while the related record was locked".into());
            }
            waiting = wait_for_block(&related_lock, assignment_pid, lock_pid) => waiting?,
        }
        let removal_app = app.clone();
        let (send_pid, receive_pid) = tokio::sync::oneshot::channel();
        let mut removal = tokio::spawn(async move {
            let mut removal_db = removal_app.pool.open();
            let removal_pid: i32 = removal_db
                .get_mut()
                .await?
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .get(0);
            let _ = send_pid.send(removal_pid);
            removal_app
                .user
                .remove_membership(&mut removal_db, &admin_scope, 104)
                .await?;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        });
        let removal_pid = tokio::select! {
            pid = receive_pid => pid?,
            result = &mut removal => {
                result?.map_err(|error| error.to_string())?;
                return Err("Membership removal finished before reporting its connection".into());
            }
        };
        let removal = tokio::select! {
            removed = &mut removal => {
                removed?.map_err(|error| error.to_string())?;
                None
            }
            waiting = wait_for_block(&related_lock, removal_pid, assignment_pid) => {
                waiting?;
                Some(removal)
            }
            saved = &mut assignment => {
                saved?;
                return Err("Reassignment completed while the related record was locked".into());
            }
        };
        related_lock.rollback().await?;
        (assignment.await, removal)
    };
    let expected = if let Some(removal) = removal {
        assignment_result?;
        tx.commit().await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), removal)
            .await??
            .map_err(|error| error.to_string())?;
        (104, version + 1)
    } else {
        assert!(matches!(
            assignment_result,
            Err(WriteError::Invalid(errors)) if errors.iter().any(|e| e.field == "assignee")
        ));
        tx.rollback().await?;
        (103, version)
    };
    let assigned = activities.get(&db, &scope, 4).await?;
    assert_eq!((assigned.assignee_user_id, assigned.version), expected);

    input["user_ids"] = json!([101]);
    client.execute("UPDATE principal_capabilities SET is_allowed=false WHERE tenant_id=1 AND user_id=2 AND capability='core.activity.manage'", &[]).await?;
    assert!(registry.read(&mut db, &scope, key, &input).await.is_err());
    client
        .batch_execute(
            "DELETE FROM principal_capabilities
          WHERE tenant_id=1 AND user_id=2 AND capability='core.activity.manage';
         WITH company_role AS (
             INSERT INTO roles(tenant_id,name,code,is_system,grant_all,description)
             VALUES (1,'Company activity manager','company-activity-manager',false,false,'')
             RETURNING id
         ), capability AS (
             INSERT INTO role_capabilities(tenant_id,role_id,capability)
             SELECT 1,id,'core.activity.manage' FROM company_role
         )
         INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id)
         SELECT 1,2,id,1 FROM company_role;",
        )
        .await?;
    explicit["company_id"] = json!(1);
    for request in [&explicit, &input] {
        assert!(matches!(
            registry.read(&mut db, &scope, key, request).await,
            Err(bilibi_agent_api::Error::Forbidden)
        ));
    }
    db.release();
    let page = get_page(addr, &login.token, "/activities/4").await?;
    for guest in [9001, 9002] {
        let row = guest_row(&page, guest)?;
        assert!(!row.contains(">Busy</span>"), "guest {guest}");
        assert!(!row.contains(">Free</span>"), "guest {guest}");
    }
    assert!(!page.contains("id=\"activity-busy-guests\""));
    assert!(!page.contains("id=\"activity-retry-availability\""));
    client
        .batch_execute(
            "UPDATE role_capabilities c SET capability='core.activity.view'
           FROM roles r
          WHERE c.tenant_id=1 AND c.role_id=r.id AND r.tenant_id=c.tenant_id
            AND r.code='company-activity-manager' AND c.capability='core.activity.manage';
         UPDATE principal_capabilities SET capability='core.activity.manage'
          WHERE tenant_id=1 AND user_id=2 AND capability='core.activity.view';",
        )
        .await?;
    let scope = app.security.guard(&db, &login.token).await?;
    let connection = db.get().await?;
    bilibi_authz::authorize_company_proof(&**connection, &scope, 1, bilibi_activity::VIEW).await?;
    let bounds = (
        "2030-01-01T10:00:00Z".parse()?,
        "2030-01-01T11:00:00Z".parse()?,
    );
    for except in [None, Some(4)] {
        assert!(matches!(
            activities
                .availability_on(&**connection, &scope, bounds, &[101], except, Some(1))
                .await,
            Err(Error::Forbidden)
        ));
    }
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         VALUES (1,2,'core.activity.view',false)",
            &[],
        )
        .await?;
    db.release();
    let page = get_page(addr, &login.token, "/settings/calendar-feed").await?;
    assert!(page.contains("id=\"diary-sharing\""));
    assert!(!page.contains("id=\"feed-own\""));
    assert!(!page.contains("BrowserTimeZone"));
    assert!(page.contains(r#"value="title" checked"#));
    assert!(!page.contains(r#"value="busy" checked"#));
    assert!(!page.contains(r#"value="details" checked"#));
    let pages = app.services.get::<page::PageContracts>(page::SERVICE)?;
    let call = page::Call {
        scope: &scope,
        credential: &login.token,
        service: "core/activity.pages",
        event: "save_diary",
        contract: "core.activity.set_diary_sharing",
    };
    for invalid_input in [json!({}), json!({"level":""})] {
        assert!(
            pages.submit(&mut db, &call, invalid_input).await.is_err(),
            "empty or missing diary choice must be refused"
        );
    }
    let reply = pages
        .submit(&mut db, &call, json!({"level":"details"}))
        .await?;
    assert_eq!(reply["result"], json!({"level":"details"}));
    db.release();
    let details_saved = get_page(addr, &login.token, "/settings/calendar-feed").await?;
    assert!(details_saved.contains(r#"value="details" checked"#));
    assert!(!details_saved.contains(r#"value="title" checked"#));
    assert!(!details_saved.contains(r#"value="busy" checked"#));
    let reply = pages
        .submit(&mut db, &call, json!({"level":"busy"}))
        .await?;
    assert_eq!(reply["result"], json!({"level":"busy"}));
    db.release();
    let saved = get_page(addr, &login.token, "/settings/calendar-feed").await?;
    assert!(saved.contains(r#"value="busy" checked"#));
    assert!(!saved.contains(r#"value="title" checked"#));
    assert!(!saved.contains(r#"value="details" checked"#));
    server.abort();
    println!("PASS: availability, privacy, adjacency, exclusions, scale and revoked access");
    Ok(())
}

async fn wait_for_block(
    observer: &tokio_postgres::Transaction<'_>,
    waiting: i32,
    blocker: i32,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Duration;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let blocked: bool = observer
                .query_one("SELECT $2=ANY(pg_blocking_pids($1))", &[&waiting, &blocker])
                .await?
                .get(0);
            if blocked {
                return Ok::<(), tokio_postgres::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

async fn get_page(
    addr: std::net::SocketAddr,
    token: &str,
    path: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    let request = format!(
        "GET {path} HTTP/1.0\r\nHost: {addr}\r\nCookie: {}={}\r\n\r\n",
        bilibi_web::STAFF_COOKIE,
        token
    );
    stream.write_all(request.as_bytes()).await?;
    let mut page = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stream.read_to_string(&mut page),
    )
    .await??;
    assert_eq!(page.split_whitespace().nth(1), Some("200"));
    Ok(page)
}

fn guest_row(page: &str, guest: i64) -> Result<&str, Box<dyn std::error::Error>> {
    let id = format!("id=\"activity-guest-{guest}\"");
    let (_, row) = page.split_once(&id).ok_or("missing guest row")?;
    let (row, _) = row.split_once("</dd>").ok_or("missing guest row end")?;
    Ok(row)
}
