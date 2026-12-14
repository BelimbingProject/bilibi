//! Proof for #654: names and codes that PostgreSQL's text-search parser keeps
//! as one token with their dots, dashes or slashes are found by their own
//! text, in Base Search and in `core.company.list`, in a disposable database.
//! Also proves the title fallback ranks and trims hits in that same search,
//! and (issue #1226) that matching ignores accents and punctuation, finds a
//! company by phone and email, and finds an activity by its subject.
//!
//! ```sh
//! BILIBI_SEARCH_PUNCTUATION=disposable cargo run -p bilibi-company --example search-punctuation --locked
//! ```
use bilibi_activity::{Common, Draft, EventInput, Reference, Shape};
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

/// (name, code) of each company the walkthrough adds.
const COMPANIES: [(&str, &str); 5] = [
    ("Amazon.com Sdn Bhd", "pw_one"),
    ("Purchase Desk", "PO-2024-001"),
    ("abc-123", "pw_three"),
    ("acme/west", "pw_four"),
    ("Plainword Holdings", "pw_five"),
];

async fn everyday_matching(
    db: &mut Db,
    search: &Search,
    manager: &Scope,
    client: &tokio_postgres::Client,
    app: &bilibi_web::App,
) -> Result<(), Failure> {
    client.batch_execute(
        "INSERT INTO companies (id,tenant_id,name,code,status,phone,email) VALUES
         (3000030,1,'B.B. Plastics (M) Sdn Bhd','eve_bbp','active','+60 3-7722 1900','accounts@tansons.example');
         INSERT INTO companies (id,tenant_id,name,code,status,phone) VALUES
         (3000031,1,'Thames Müller Ltd','eve_tm','active','+44 20 7946 0958'),
         (3000032,1,'Short Number Co','eve_short','active','12');
         INSERT INTO persons (id,tenant_id,name,code,kind) VALUES
         (3000030,1,'Jürgen Müller','eve_jm','human');
         INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'core.activity.manage') ON CONFLICT DO NOTHING;
         INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'core.activity.view') ON CONFLICT DO NOTHING;",
    )
    .await?;
    client
        .execute(
            "INSERT INTO core_activities (id,tenant_id,company_id,subject,status,priority,assignee_user_id,created_by) OVERRIDING SYSTEM VALUE VALUES
         (3000030,1,1,'Quotation follow-up for Tansons','not_started','medium',$1,$1)",
            &[&manager.user()],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_activity_tags(tenant_id,activity_id,code) VALUES (1,3000030,'task')",
            &[],
        )
        .await?;
    let found = async |db: &mut Db, text: &'static str, kind: &'static str| {
        let scope = manager.clone();
        {
            let result = search.find(db, &scope, text, Some(kind), 1, 50).await?;
            Ok::<_, Failure>(result.hits)
        }
    };
    for (text, kind, title) in [
        ("bb plastics", "companies", "B.B. Plastics (M) Sdn Bhd"),
        ("muller", "persons", "Jürgen Müller"),
        ("müller", "persons", "Jürgen Müller"),
        ("03-7722 1900", "companies", "B.B. Plastics (M) Sdn Bhd"),
        (
            "accounts@tansons.example",
            "companies",
            "B.B. Plastics (M) Sdn Bhd",
        ),
        ("quotation", "activities", "Quotation follow-up for Tansons"),
        ("020 7946 0958", "companies", "Thames Müller Ltd"),
        ("thames muller", "companies", "Thames Müller Ltd"),
    ] {
        let hits = found(db, text, kind).await?;
        println!(
            "  {kind} {text:?}: {:?}",
            hits.iter().map(|hit| &hit.title).collect::<Vec<_>>()
        );
        prove(
            &format!("search finds {title:?} by {text:?}"),
            hits.iter().any(|hit| hit.title == title),
        )?;
    }
    let hits = found(db, "bb plastics", "companies").await?;
    prove(
        "a company's subline shows its phone, not a code",
        hits.first()
            .is_some_and(|hit| hit.detail.iter().any(|detail| detail.contains("7722"))),
    )?;
    prove(
        "a typed modifier apostrophe searches without an error",
        found(db, "O\u{2bc}brien", "companies").await?.is_empty(),
    )?;
    prove(
        "U+0149 (apostrophe-producing letter) searches without an error",
        found(db, "\u{149}", "companies").await?.is_empty()
            && found(db, "foo\u{149}bar", "companies").await?.is_empty(),
    )?;
    client
        .execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'core.document.view') ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO base_picklist_values(tenant_id,list,code,label,position) VALUES(1,'core.document.category','purchase_order','Purchase order',70) ON CONFLICT (tenant_id,list,code) DO NOTHING",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_documents (id,tenant_id,company_id,name,publish_date,source,external_url,category,status,sync_id,revision,last_revision_at,created_by) OVERRIDING SYSTEM VALUE VALUES
             (3000030,1,1,'Purchase order brief','2026-12-09','external','https://example.test/po.pdf','purchase_order','active','EXT-SYNC-99',1,now(),$1)",
            &[&manager.user()],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_document_access (tenant_id,document_id,user_id,can_view,granted_by) VALUES (1,3000030,$1,true,$1)",
            &[&manager.user()],
        )
        .await?;
    let doc_hits = found(db, "purchase order brief", "documents").await?;
    prove(
        "a document's subline shows its category label and publish date, not sync_id or raw code",
        doc_hits
            .first()
            .is_some_and(|hit| hit.detail == ["Purchase order", "9 Dec 2026"]),
    )?;
    let titles: Vec<_> = found(db, "020 7946 0958", "companies")
        .await?
        .into_iter()
        .map(|hit| hit.title)
        .collect();
    prove(
        "a short stored number matches no phone search",
        !titles.contains(&"Short Number Co".to_owned()),
    )?;
    prove(
        "digits beside words do not match phones",
        found(db, "invoice 79460958", "companies").await?.is_empty(),
    )?;

    let filer = login(db, app, "manager@example.test").await?;
    client
        .execute(
            "INSERT INTO principal_capabilities (tenant_id,user_id,capability,is_allowed)
             SELECT $1,$2,key,true FROM unnest(ARRAY['core.activity.view','core.activity.manage','base.search.records.list','admin.company.list','admin.company.view']) key
             ON CONFLICT DO NOTHING",
            &[&filer.tenant(), &filer.user()],
        )
        .await?;
    let activities = app
        .services
        .get::<bilibi_activity::Activities>(bilibi_activity::SERVICE)?;
    {
        let connection = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(
                &mut *connection,
                filer.mutation_context("search.punctuation"),
            )
            .await?;
        activities
            .create(
                &mut tx,
                &filer,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Task.tag()],
                        title: "Send the cheque".into(),
                        related: Some(Reference::new("company", "3000031")),
                        ..Common::default()
                    },
                    due_at: Some("2026-12-09T12:00:00Z".parse()?),
                    ..EventInput::default()
                }),
            )
            .await?;
        tx.commit().await?;
    }
    for (viewer_may_name, expected) in [
        (true, &["Thames Müller Ltd", "9 Dec 2026"][..]),
        (false, &["9 Dec 2026"][..]),
    ] {
        if !viewer_may_name {
            client
                .execute(
                    "UPDATE principal_capabilities SET is_allowed=false
                     WHERE tenant_id=$1 AND user_id=$2 AND capability='admin.company.view'",
                    &[&filer.tenant(), &filer.user()],
                )
                .await?;
        }
        let hits = search
            .find(db, &filer, "cheque", Some("activities"), 1, 20)
            .await?
            .hits;
        println!(
            "  activity sublines: {:?}",
            hits.iter().map(|hit| &hit.detail).collect::<Vec<_>>()
        );
        prove(
            "an activity names its related record only to a reader who may view it",
            hits.first().is_some_and(|hit| hit.detail == expected),
        )?;
        let answered = app
            .services
            .get::<Registry>("base/agent_api.registry")?
            .read(db, &filer, "base.search.records", &json!({"q": "cheque"}))
            .await?;
        prove(
            "the search operation answers the same subline",
            answered["result"]["hits"][0]["detail"] == json!(expected),
        )?;
    }
    Ok(())
}

async fn migration_keeps_rows(
    db: &mut Db,
    search: &Search,
    manager: &Scope,
    client: &tokio_postgres::Client,
) -> Result<(), Failure> {
    // A company as an installed site holds it before the upgrade. Applying the
    // migration again is the upgrade: it rebuilds the derived vector and must
    // leave every stored value alone.
    client
        .execute(
            "INSERT INTO companies (id,tenant_id,name,code,status,phone,email) VALUES (3000040,1,'Zoë Ünal','eve_upgrade','active','+60 12-345 6789','zoe@example.test')",
            &[],
        )
        .await?;
    let before: (String, Option<String>, Option<String>) = {
        let row = client
            .query_one(
                "SELECT name,phone,email FROM companies WHERE id=3000040",
                &[],
            )
            .await?;
        (row.get(0), row.get(1), row.get(2))
    };
    client
        .batch_execute(include_str!("../migrations/015-search-normalize.sql"))
        .await?;
    let after: (String, Option<String>, Option<String>) = {
        let row = client
            .query_one(
                "SELECT name,phone,email FROM companies WHERE id=3000040",
                &[],
            )
            .await?;
        (row.get(0), row.get(1), row.get(2))
    };
    prove(
        "the search migration keeps every stored company value",
        before == after,
    )?;
    let hits = search
        .find(db, manager, "zoe unal", Some("companies"), 1, 20)
        .await?;
    prove(
        "the migrated company is found by its unaccented name",
        hits.hits.iter().any(|hit| hit.id == "3000040"),
    )?;
    Ok(())
}

async fn title_matching(
    db: &mut Db,
    search: &Search,
    manager: &Scope,
    viewer: &Scope,
    client: &tokio_postgres::Client,
) -> Result<(), Failure> {
    client.batch_execute(
        "INSERT INTO companies (id,tenant_id,name,code,status,deleted_at) VALUES
         (3000020,1,'Zephyr','typo_exact','active',NULL),
         (3000021,1,'Zephyr Dental','typo_prefix','active',NULL),
         (3000022,1,'Azephyron','typo_substring','active',NULL),
         (3000023,1,'Zephir','typo_near','active',NULL),
         (3000024,1,'Zephir Deleted','typo_deleted','active',now()),
         (3000025,2,'Zephir Other Tenant','typo_other','active',NULL);
         INSERT INTO persons (id,tenant_id,name,code,kind,email) VALUES
         (3000020,1,'River Allen','typo_email','human','searchsecret@example.test');
         INSERT INTO role_capabilities (tenant_id,role_id,capability)
         SELECT 1,2,key FROM unnest(ARRAY['base.search.records.list','admin.person.list','admin.person.view']) key
         ON CONFLICT DO NOTHING;
         INSERT INTO field_restrictions (tenant_id,role_id,table_id,field_id,mode)
         VALUES (1,2,'persons','email','mask') ON CONFLICT DO NOTHING;",
    ).await?;
    let page = search
        .find(db, manager, "zephyr", Some("companies"), 1, 20)
        .await?;
    let box_ = search.suggest(db, manager, "zephyr").await?;
    let expected = ["Zephyr", "Zephyr Dental", "Azephyron", "Zephir"];
    for result in [&page, &box_] {
        let titles: Vec<_> = result
            .hits
            .iter()
            .filter(|hit| hit.kind.id == "companies")
            .map(|hit| hit.title.as_str())
            .collect();
        prove(
            "company search ranks exact, prefix, substring, typo and trims hidden rows",
            titles == expected,
        )?;
    }
    prove(
        "the count excludes the deleted and other-tenant company",
        page.total(Some("companies")) == 4,
    )?;

    let find_person = async |db: &mut Db, text: &'static str, scope: &'_ Scope| {
        let scope = scope.clone();
        {
            let result = search
                .find(db, &scope, text, Some("persons"), 1, 20)
                .await?;
            Ok::<_, Failure>(result.hits.into_iter().find(|hit| hit.id == "3000020"))
        }
    };
    prove(
        "ordinary prefix finds a contact by email for an administrator",
        find_person(db, "searchsecret", manager).await?.is_some(),
    )?;
    prove(
        "the viewer can find the contact by a close title",
        find_person(db, "river alen", viewer).await?.is_some(),
    )?;
    prove(
        "a masked email does not match the viewer's prefix or a close spelling",
        find_person(db, "searchsecret", viewer).await?.is_none()
            && find_person(db, "searchsecrt", viewer).await?.is_none()
            && find_person(db, "searchsecrt", manager).await?.is_none(),
    )?;

    client
        .execute(
            "INSERT INTO principal_capabilities (tenant_id,user_id,capability,is_allowed)
         VALUES ($1,$2,'admin.company.view',false)",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;
    let denied = search
        .find(db, viewer, "zephyr", Some("companies"), 1, 20)
        .await?;
    prove(
        "a direct record-page denial removes the hits and count on the next search",
        denied.hits.is_empty() && denied.total(Some("companies")) == 0,
    )?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_SEARCH_PUNCTUATION").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_SEARCH_PUNCTUATION=disposable on a freshly migrated disposable DB".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43231")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let manager = login(db, &app, "admin@example.test").await?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let search = app.services.get::<Search>(bilibi_search::SERVICE)?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    for (id, (name, code)) in (3_000_001i64..).zip(COMPANIES) {
        client
            .execute(
                "INSERT INTO companies(id,tenant_id,name,code,status) VALUES ($1,$2,$3,$4,'active')",
                &[&id, &manager.tenant(), &name, &code],
            )
            .await?;
    }

    // The names core.company.list returns for `text`.
    let list = async |db: &mut Db, text: &'static str| {
        let (registry, manager) = (registry.clone(), manager.clone());

        let value = registry
            .read(
                db,
                &manager,
                "core.company.list",
                &json!({"search": text, "page_size": 50}),
            )
            .await?;
        let names: Vec<String> = value["result"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry["name"].as_str().map(str::to_owned))
            .collect();
        Ok::<_, Failure>(names)
    };
    // The company titles Base Search's results page and search box return.
    let found = async |db: &mut Db, text: &'static str| {
        let (search, manager) = (search.clone(), manager.clone());
        {
            let page = search.find(db, &manager, text, None, 1, 50).await?;
            let suggested = search.suggest(db, &manager, text).await?;
            let titles = |hits: &[bilibi_search::Hit]| -> Vec<String> {
                hits.iter()
                    .filter(|hit| hit.kind.id == "companies")
                    .map(|hit| hit.title.clone())
                    .collect()
            };
            Ok::<_, Failure>((titles(&page.hits), titles(&suggested.hits)))
        }
    };

    for (text, expected) in [
        ("Amazon.com", "Amazon.com Sdn Bhd"),
        ("amazon.com sdn bhd", "Amazon.com Sdn Bhd"),
        ("PO-2024-001", "Purchase Desk"),
        ("abc-123", "abc-123"),
        ("ACME/WEST", "acme/west"),
    ] {
        let listed = list(db, text).await?;
        println!("  core.company.list {text:?}: {listed:?}");
        prove(
            &format!("core.company.list finds {expected:?} by {text:?}"),
            listed.iter().any(|name| name == expected),
        )?;
        let (page, box_) = found(db, text).await?;
        println!("  Base Search {text:?}: page {page:?}, box {box_:?}");
        prove(
            &format!("Base Search's page and box find {expected:?} by {text:?}"),
            page.iter().any(|name| name == expected) && box_.iter().any(|name| name == expected),
        )?;
    }

    // Controls: word prefixes still match, every word is still required, and
    // a query with an exclusion keeps its meaning.
    prove(
        "a word prefix still finds a name, in both",
        list(db, "plainw").await? == ["Plainword Holdings"]
            && found(db, "plainw").await?.0 == ["Plainword Holdings"],
    )?;
    prove(
        "the first part of a dotted name still finds it by prefix",
        list(db, "amazon")
            .await?
            .contains(&"Amazon.com Sdn Bhd".to_owned()),
    )?;
    prove(
        "every word must still match",
        list(db, "plainword nomatch").await?.is_empty()
            && found(db, "plainword nomatch").await?.0.is_empty(),
    )?;
    let excluded = found(db, "desk -purchase").await?.0;
    let listed = list(db, "desk -purchase").await?;
    println!("  \"desk -purchase\": Base Search {excluded:?}, list {listed:?}");
    prove(
        "an excluded word still leaves its company out, in both",
        !excluded.contains(&"Purchase Desk".to_owned())
            && !listed.contains(&"Purchase Desk".to_owned())
            && found(db, "desk")
                .await?
                .0
                .contains(&"Purchase Desk".to_owned()),
    )?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    everyday_matching(db, &search, &manager, &client, &app).await?;
    migration_keeps_rows(db, &search, &manager, &client).await?;
    title_matching(db, &search, &manager, &viewer, &client).await?;
    println!("search-punctuation: all checks passed");
    Ok(())
}
