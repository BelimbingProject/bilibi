//! A full first page of overlaps must never hide the next busy colleague.
//! Run with scripts/run-walkthroughs.sh activity-availability.
use bilibi_agent_api::Registry;
use serde_json::json;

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
    let app = bilibi_web::App::new(&pool, "https://availability.localhost")?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    client.batch_execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         VALUES (1,2,'core.activity.view',true),(1,2,'core.activity.manage',true);
         INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE
         SELECT n,'staff','staff'||n||'@example.test',password_hash,1
           FROM user_identities CROSS JOIN generate_series(101,152) n WHERE id=1;
         INSERT INTO users(id,tenant_id,identity_id,name)
         SELECT n,1,n,'Colleague '||n FROM generate_series(101,152) n;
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

    input["except_id"] = json!(3);
    assert!(registry.read(&mut db, &scope, key, &input).await.is_err());
    input["except_id"] = json!(4);
    input["user_ids"] = json!([101, 5]); // Another tenant.
    assert!(registry.read(&mut db, &scope, key, &input).await.is_err());
    input["user_ids"] = json!([101]);
    client.execute("UPDATE principal_capabilities SET is_allowed=false WHERE tenant_id=1 AND user_id=2 AND capability='core.activity.manage'", &[]).await?;
    assert!(registry.read(&mut db, &scope, key, &input).await.is_err());
    println!("PASS: availability, privacy, adjacency, exclusions, scale and revoked access");
    Ok(())
}
