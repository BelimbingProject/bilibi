//! Proof for Part of #1275: `core/affiliation` contributes `Company · Role`
//! sublines to contact (`persons`) search hits without `core/person` depending
//! on `core/affiliation` or `core/company`, honouring affiliation and company
//! visibility, current-date bounds, live renames, soft deletion and erasure.
//!
//! ```sh
//! BILIBI_CONTACT_SUBLINES=disposable cargo run -p bilibi-affiliation --example contact-search-sublines-walkthrough --locked
//! ```
use bilibi_agent_api::Registry;
use bilibi_database::Db;
use bilibi_search::Search;
use bilibi_tenancy::Scope;
use serde_json::json;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error>;

fn prove(label: &str, passed: bool) -> Result<(), Failure> {
    if !passed {
        return Err(format!("FAIL: {label}").into());
    }
    println!("PASS: {label}");
    Ok(())
}

async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope, Failure> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}

async fn find_detail(
    db: &mut Db,
    search: &Search,
    scope: &Scope,
    query: &str,
    person_id: i64,
) -> Result<Vec<String>, Failure> {
    let found = search
        .find(db, scope, query, Some("persons"), 1, 20)
        .await?;
    let key = person_id.to_string();
    found
        .hits
        .into_iter()
        .find(|hit| hit.id == key)
        .map(|hit| hit.detail)
        .ok_or_else(|| format!("missing person hit {person_id} for query {query:?}").into())
}

async fn suggest_detail(
    db: &mut Db,
    search: &Search,
    scope: &Scope,
    query: &str,
    person_id: i64,
) -> Result<Vec<String>, Failure> {
    let found = search.suggest(db, scope, query).await?;
    let key = person_id.to_string();
    found
        .hits
        .into_iter()
        .find(|hit| hit.kind.id == "persons" && hit.id == key)
        .map(|hit| hit.detail)
        .ok_or_else(|| format!("missing suggest hit {person_id} for query {query:?}").into())
}

async fn op_detail(
    db: &mut Db,
    registry: &Registry,
    scope: &Scope,
    query: &str,
    person_id: i64,
) -> Result<Vec<String>, Failure> {
    let reply = registry
        .read(
            db,
            scope,
            "base.search.records",
            &json!({"q": query, "kind": "persons"}),
        )
        .await?;
    let key = person_id.to_string();
    let hit = reply["result"]["hits"]
        .as_array()
        .and_then(|hits| hits.iter().find(|hit| hit["id"] == key))
        .ok_or_else(|| format!("missing operation hit {person_id} for query {query:?}"))?;
    Ok(hit["detail"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect())
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_CONTACT_SUBLINES").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_CONTACT_SUBLINES=disposable on a freshly migrated disposable DB".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43241")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let admin = login(db, &app, "admin@example.test").await?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    let search = app.services.get::<Search>(bilibi_search::SERVICE)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let client = bilibi_walkthrough_fixture::checking().await?;

    // Ensure viewer can search records and read contacts, affiliations and companies initially.
    client
        .execute(
            "INSERT INTO principal_capabilities (tenant_id,user_id,capability,is_allowed)
             SELECT $1,$2,key,true FROM unnest(ARRAY[
                 'base.search.records.list',
                 'admin.person.list','admin.person.view',
                 'admin.affiliation.list','admin.affiliation.view',
                 'admin.company.list','admin.company.view'
             ]) key
             ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed = EXCLUDED.is_allowed",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;

    // Seed companies, contacts and affiliations covering every subline case.
    client
        .batch_execute(
            "INSERT INTO companies (id,tenant_id,name,code,status,deleted_at) VALUES
               (4000001,1,'Meridian Precision Sdn Bhd','sub_meridian','active',NULL),
               (4000002,1,'Archive Holdings Bhd','sub_archive','archived',NULL),
               (4000003,1,'Deleted Corp','sub_deleted','active',now()),
               (4000004,1,'Harbour Logistics Pte Ltd','sub_harbour','active',NULL);
             INSERT INTO persons (id,tenant_id,name,code,kind,email,phone,erased_at) VALUES
               (4000001,1,'Kestrel Tan','sub_kestrel','human','kestrel@personal.test','+60 12-100 0001',NULL),
               (4000002,1,'Linden Koh','sub_linden','human','linden@personal.test',NULL,NULL),
               (4000003,1,'Maren Lim','sub_maren','human','maren@personal.test','+60 12-100 0003',NULL),
               (4000004,1,'Nolan Yap','sub_nolan','human','nolan@personal.test',NULL,NULL),
               (4000005,1,'Opal Chia','sub_opal','human','opal@personal.test',NULL,NULL),
               (4000006,1,'Priya Nair','sub_priya','human','priya@personal.test',NULL,NULL),
               (4000007,1,'Quentin Ong','sub_quentin','human','quentin@personal.test',NULL,NULL),
               (4000008,1,'[erased]','erased-4000008','human',NULL,NULL,now());
             INSERT INTO person_affiliations (id,tenant_id,person_id,organisation_id,title,effective_from,effective_to,unlinked_at) OVERRIDING SYSTEM VALUE VALUES
               (4000001,1,4000001,4000001,'Operations Director',CURRENT_DATE - 30,NULL,NULL),
               (4000002,1,4000002,4000001,NULL,CURRENT_DATE - 10,NULL,NULL),
               (4000003,1,4000004,4000001,'Former Buyer',DATE '2020-01-01',CURRENT_DATE - 1,NULL),
               (4000004,1,4000005,4000001,'Incoming Lead',CURRENT_DATE + 10,NULL,NULL),
               (4000005,1,4000006,4000001,'Unlinked Role',CURRENT_DATE - 20,NULL,now()),
               (4000006,1,4000007,4000002,'Old Archived Role',CURRENT_DATE - 60,NULL,NULL),
               (4000007,1,4000007,4000004,'Current Lead',CURRENT_DATE - 5,NULL,NULL),
               (4000008,1,4000007,4000003,'Deleted Company Role',CURRENT_DATE,NULL,NULL),
               (4000009,1,4000008,4000001,NULL,CURRENT_DATE - 30,NULL,NULL);",
        )
        .await?;

    // 1. Current affiliation with company + role -> Company · Role across find, suggest, and base.search.records.
    let expected = vec![
        "Meridian Precision Sdn Bhd".to_owned(),
        "Operations Director".to_owned(),
    ];
    prove(
        "contact with current affiliation shows Company · Role in find",
        find_detail(db, &search, &admin, "Kestrel Tan", 4000001).await? == expected,
    )?;
    prove(
        "contact with current affiliation shows Company · Role in suggest",
        suggest_detail(db, &search, &admin, "Kestrel Tan", 4000001).await? == expected,
    )?;
    prove(
        "contact with current affiliation shows Company · Role in base.search.records",
        op_detail(db, &registry, &admin, "Kestrel Tan", 4000001).await? == expected,
    )?;

    // 2. Current affiliation with company only (no role) -> Company cleanly.
    prove(
        "contact with current affiliation and no role shows Company alone",
        find_detail(db, &search, &admin, "Linden Koh", 4000002).await?
            == vec!["Meridian Precision Sdn Bhd".to_owned()],
    )?;

    // 3. No affiliation / ended / upcoming / unlinked -> never stale company or role; falls back to email/phone.
    prove(
        "contact with no affiliation falls back to email and phone",
        find_detail(db, &search, &admin, "Maren Lim", 4000003).await?
            == vec![
                "maren@personal.test".to_owned(),
                "+60 12-100 0003".to_owned(),
            ],
    )?;
    prove(
        "contact with ended affiliation does not show stale company or role",
        find_detail(db, &search, &admin, "Nolan Yap", 4000004).await?
            == vec!["nolan@personal.test".to_owned()],
    )?;
    prove(
        "contact with upcoming affiliation does not show future company or role",
        find_detail(db, &search, &admin, "Opal Chia", 4000005).await?
            == vec!["opal@personal.test".to_owned()],
    )?;
    prove(
        "contact with unlinked affiliation does not show unlinked company or role",
        find_detail(db, &search, &admin, "Priya Nair", 4000006).await?
            == vec!["priya@personal.test".to_owned()],
    )?;

    // 4. Multiple current affiliations: prefers active live company over archived and ignores soft-deleted company.
    prove(
        "contact with multiple current affiliations picks the live active company over archived/deleted",
        find_detail(db, &search, &admin, "Quentin Ong", 4000007).await?
            == vec![
                "Harbour Logistics Pte Ltd".to_owned(),
                "Current Lead".to_owned(),
            ],
    )?;

    // 5. Erased contact never leaks company or role.
    prove(
        "erased contact shows empty subline and never leaks company",
        find_detail(db, &search, &admin, "erased-4000008", 4000008)
            .await?
            .is_empty(),
    )?;

    // 6. Live company rename reflects immediately (no stored copy).
    client
        .execute(
            "UPDATE companies SET name = 'Meridian Dynamics Sdn Bhd' WHERE tenant_id = 1 AND id = 4000001",
            &[],
        )
        .await?;
    prove(
        "renamed company appears immediately on contact search subline",
        find_detail(db, &search, &admin, "Kestrel Tan", 4000001).await?
            == vec![
                "Meridian Dynamics Sdn Bhd".to_owned(),
                "Operations Director".to_owned(),
            ],
    )?;

    // 7. Viewer with full grants initially sees Company · Role.
    prove(
        "authorized viewer sees Company · Role",
        find_detail(db, &search, &viewer, "Kestrel Tan", 4000001).await?
            == vec![
                "Meridian Dynamics Sdn Bhd".to_owned(),
                "Operations Director".to_owned(),
            ],
    )?;

    // 8. Deny admin.company.view -> company name is never leaked; role alone shows when present, fallback when absent.
    client
        .execute(
            "UPDATE principal_capabilities SET is_allowed = false
             WHERE tenant_id = $1 AND user_id = $2 AND capability = 'admin.company.view'",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;
    prove(
        "reader denied admin.company.view sees role only, never company name",
        find_detail(db, &search, &viewer, "Kestrel Tan", 4000001).await?
            == vec!["Operations Director".to_owned()],
    )?;
    prove(
        "base.search.records omits company name when reader is denied admin.company.view",
        op_detail(db, &registry, &viewer, "Kestrel Tan", 4000001).await?
            == vec!["Operations Director".to_owned()],
    )?;
    prove(
        "reader denied admin.company.view falls back to email when role is absent",
        find_detail(db, &search, &viewer, "Linden Koh", 4000002).await?
            == vec!["linden@personal.test".to_owned()],
    )?;

    // 9. Restore admin.company.view, deny admin.company.list -> company name still never leaked.
    client
        .execute(
            "UPDATE principal_capabilities SET is_allowed = (capability <> 'admin.company.list')
             WHERE tenant_id = $1 AND user_id = $2 AND capability IN ('admin.company.view','admin.company.list')",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;
    prove(
        "reader denied admin.company.list sees role only, never company name",
        find_detail(db, &search, &viewer, "Kestrel Tan", 4000001).await?
            == vec!["Operations Director".to_owned()],
    )?;

    // 10. Restore company capabilities, deny admin.affiliation.view -> neither company nor role leaks.
    client
        .execute(
            "UPDATE principal_capabilities SET is_allowed = (capability <> 'admin.affiliation.view')
             WHERE tenant_id = $1 AND user_id = $2 AND capability IN ('admin.company.list','admin.affiliation.view')",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;
    prove(
        "reader denied admin.affiliation.view sees neither company nor role",
        find_detail(db, &search, &viewer, "Kestrel Tan", 4000001).await?
            == vec![
                "kestrel@personal.test".to_owned(),
                "+60 12-100 0001".to_owned(),
            ],
    )?;

    // 11. Restore admin.affiliation.view, deny admin.affiliation.list -> neither company nor role leaks.
    client
        .execute(
            "UPDATE principal_capabilities SET is_allowed = (capability <> 'admin.affiliation.list')
             WHERE tenant_id = $1 AND user_id = $2 AND capability IN ('admin.affiliation.view','admin.affiliation.list')",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;
    prove(
        "reader denied admin.affiliation.list sees neither company nor role",
        find_detail(db, &search, &viewer, "Kestrel Tan", 4000001).await?
            == vec![
                "kestrel@personal.test".to_owned(),
                "+60 12-100 0001".to_owned(),
            ],
    )?;

    println!("contact-search-sublines-walkthrough: all checks passed");
    Ok(())
}
