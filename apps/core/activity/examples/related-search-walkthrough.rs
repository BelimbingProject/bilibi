//! Proof for Part of #1275: related-record name matching that honours the
//! related record's visibility, merge redirects, normalization, title trigrams,
//! live renames, soft deletion, person erasure, and per-reader subline
//! resolution without any stored name copy.
//!
//! ```sh
//! BILIBI_RELATED_SEARCH=disposable cargo run -p bilibi-activity --example related-search-walkthrough --locked
//! ```
use bilibi_agent_api::Registry;
use bilibi_database::Db;
use bilibi_search::{Hit, Search};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::collections::BTreeSet;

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

async fn find_activities(
    db: &mut Db,
    search: &Search,
    scope: &Scope,
    query: &str,
) -> Result<(Vec<Hit>, u64), Failure> {
    let found = search
        .find(db, scope, query, Some("activities"), 1, 50)
        .await?;
    if found.broad {
        return Err(format!("search unexpectedly broad for query {query:?}").into());
    }
    let count = found.total(Some("activities"));
    Ok((found.hits, count))
}

async fn suggest_activities(
    db: &mut Db,
    search: &Search,
    scope: &Scope,
    query: &str,
) -> Result<Vec<Hit>, Failure> {
    let found = search.suggest(db, scope, query).await?;
    if found.broad {
        return Err(format!("suggest unexpectedly broad for query {query:?}").into());
    }
    Ok(found
        .hits
        .into_iter()
        .filter(|hit| hit.kind.id == "activities")
        .collect())
}

async fn op_activities(
    db: &mut Db,
    registry: &Registry,
    scope: &Scope,
    query: &str,
) -> Result<Vec<(String, Vec<String>)>, Failure> {
    let reply = registry
        .read(
            db,
            scope,
            "base.search.records",
            &json!({"q": query, "kind": "activities"}),
        )
        .await?;
    let hits = reply["result"]["hits"]
        .as_array()
        .ok_or("missing hits array in base.search.records")?;
    Ok(hits
        .iter()
        .map(|hit| {
            let id = hit["id"].as_str().unwrap_or_default().to_owned();
            let detail = hit["detail"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            (id, detail)
        })
        .collect())
}

fn hit_for(hits: &[Hit], activity_id: i64) -> Option<&Hit> {
    let key = activity_id.to_string();
    hits.iter().find(|hit| hit.id == key)
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_RELATED_SEARCH").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_RELATED_SEARCH=disposable on a freshly migrated disposable DB".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43242")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let admin = login(db, &app, "admin@example.test").await?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    let search = app.services.get::<Search>(bilibi_search::SERVICE)?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let client = bilibi_walkthrough_fixture::checking().await?;

    // Grant viewer search, activity, company, person, and document capabilities initially.
    client
        .execute(
            "INSERT INTO principal_capabilities (tenant_id,user_id,capability,is_allowed)
             SELECT $1,$2,key,true FROM unnest(ARRAY[
                 'base.search.records.list',
                 'core.activity.view',
                 'admin.company.list','admin.company.view',
                 'admin.person.list','admin.person.view',
                 'core.document.view'
             ]) key
             ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed = EXCLUDED.is_allowed",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;

    // Seed companies, contacts, documents, activities, guests, redirects, and a second tenant.
    client
        .execute(
            "INSERT INTO companies (id,tenant_id,name,code,status,deleted_at) VALUES
               (5000001,1,'B.B. Plastics Sdn Bhd','rel_bb','active',NULL),
               (5000002,1,'Meridian Precision Sdn Bhd','rel_meridian','active',NULL),
               (5000003,1,'Legacy Merged Co','rel_legacy','active',now()),
               (5000004,1,'Surviving Holdings Bhd','rel_surviving','active',NULL)",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO base_records_redirects (tenant_id,kind,from_id,to_id)
             VALUES (1,'company','5000003','5000004')",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO persons (id,tenant_id,name,code,kind,email,phone,erased_at) VALUES
               (5000001,1,'Jürgen Müller','rel_jurgen','human','jurgen@example.test',NULL,NULL),
               (5000002,1,'Soraia Neves','rel_soraia','human','soraia@example.test',NULL,NULL)",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_documents
               (id,tenant_id,company_id,name,publish_date,source,status,revision,last_revision_at,created_by)
             OVERRIDING SYSTEM VALUE VALUES
               (5000001,1,1,'Open Policy Manual',CURRENT_DATE,'internal','active',1,now(),$1),
               (5000002,1,1,'Secret Acquisition Memo',CURRENT_DATE,'internal','active',1,now(),$1)",
            &[&admin.user()],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_document_access
               (tenant_id,document_id,user_id,can_view,granted_by) VALUES
               (1,5000001,$1,true,$1),
               (1,5000001,$2,true,$1),
               (1,5000002,$1,true,$1)",
            &[&admin.user(), &viewer.user()],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_activities
               (id,tenant_id,company_id,subject,status,related_kind,related_id,shared,assignee_user_id,created_by,starts_at,ends_at)
             OVERRIDING SYSTEM VALUE VALUES
               (5000001,1,1,'Quarterly review','scheduled','company','5000001',false,$2,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5000002,1,1,'Plastics sample check','scheduled','company','5000001',false,$2,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5000003,1,1,'Prepare quotation','scheduled','person','5000001',false,$2,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5000004,1,1,'Merged account follow-up','scheduled','company','5000003',false,$2,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5000005,1,1,'Renewal review','scheduled','company','5000002',false,$2,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5000006,1,1,'Guest briefing','scheduled','company','5000002',false,$1,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5000007,1,1,'Intro call','scheduled','person','5000002',false,$2,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5000008,1,1,'Audit policy','scheduled','core.document.document','5000001',false,$2,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5000009,1,1,'Board prep','scheduled','core.document.document','5000002',false,$2,$1,now()+interval '1 hour',now()+interval '2 hours')",
            &[&admin.user(), &viewer.user()],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_activity_guests
               (tenant_id,activity_id,guest_user_id,role)
             VALUES (1,5000006,$1,'invited')",
            &[&viewer.user()],
        )
        .await?;

    // Cross-tenant fixture row in tenant 2.
    let tenant2_company: Option<i64> = client
        .query_opt("SELECT id FROM companies WHERE tenant_id = 2 LIMIT 1", &[])
        .await?
        .map(|row| row.get(0));
    let tenant2_user: Option<i64> = client
        .query_opt("SELECT id FROM users WHERE tenant_id = 2 LIMIT 1", &[])
        .await?
        .map(|row| row.get(0));
    if let (Some(t2_company), Some(t2_user)) = (tenant2_company, tenant2_user) {
        client
            .execute(
                "INSERT INTO companies (id,tenant_id,name,code,status,deleted_at)
                 VALUES (5000099,2,'Tenant Two Secret Corp','rel_t2','active',NULL)",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO core_activities
                   (id,tenant_id,company_id,subject,status,related_kind,related_id,shared,assignee_user_id,created_by,starts_at,ends_at)
                 OVERRIDING SYSTEM VALUE
                 VALUES (5000099,2,$1,'Tenant two call','scheduled','company','5000099',false,$2,$2,now()+interval '1 hour',now()+interval '2 hours')",
                &[&t2_company, &t2_user],
            )
            .await?;
    }

    // 1. Normalized punctuation matching, mixed query, quoted phrase, trigrams, dedupe, and all three doors.
    let (hits, count) = find_activities(db, &search, &admin, "bb plastics").await?;
    prove(
        "normalized query 'bb plastics' finds activity linked to 'B.B. Plastics Sdn Bhd' with live subline",
        hit_for(&hits, 5000001)
            .is_some_and(|h| h.detail.first().map(String::as_str) == Some("B.B. Plastics Sdn Bhd"))
            && count == 2,
    )?;
    prove(
        "suggest finds activity linked to 'B.B. Plastics Sdn Bhd' with live subline",
        suggest_activities(db, &search, &admin, "bb plastics")
            .await?
            .iter()
            .any(|h| {
                h.id == "5000001"
                    && h.detail.first().map(String::as_str) == Some("B.B. Plastics Sdn Bhd")
            }),
    )?;
    prove(
        "base.search.records finds activity linked to 'B.B. Plastics Sdn Bhd' with live subline",
        op_activities(db, &registry, &admin, "bb plastics")
            .await?
            .iter()
            .any(|(id, detail)| {
                id == "5000001"
                    && detail.first().map(String::as_str) == Some("B.B. Plastics Sdn Bhd")
            }),
    )?;
    let (mixed, _) = find_activities(db, &search, &admin, "bb plastics quarterly").await?;
    prove(
        "mixed query 'bb plastics quarterly' combines related company name and activity subject",
        mixed.len() == 1 && hit_for(&mixed, 5000001).is_some(),
    )?;
    let (phrase_ok, _) = find_activities(db, &search, &admin, "\"B.B. Plastics\"").await?;
    let (phrase_wrong, _) = find_activities(db, &search, &admin, "\"Plastics B.B.\"").await?;
    prove(
        "quoted phrase matches in order on related company name and rejects reversed order",
        hit_for(&phrase_ok, 5000001).is_some() && phrase_wrong.is_empty(),
    )?;
    let (trigram_sub, _) = find_activities(db, &search, &admin, "lastics").await?;
    let (trigram_typo, _) = find_activities(db, &search, &admin, "Plastcs").await?;
    prove(
        "trigram substring and close spelling on related company title find the activity",
        hit_for(&trigram_sub, 5000001).is_some() && hit_for(&trigram_typo, 5000001).is_some(),
    )?;
    let (dedupe, _) = find_activities(db, &search, &admin, "Plastics").await?;
    prove(
        "activity matching both its own subject and its related company appears once and ranks first",
        dedupe.len() == 2 && dedupe[0].id == "5000002" && dedupe[1].id == "5000001",
    )?;

    // 2. Live company rename and soft delete.
    client
        .execute(
            "UPDATE companies SET name = 'Apex Polymers Bhd' WHERE tenant_id = 1 AND id = 5000001",
            &[],
        )
        .await?;
    let (old_co, _) = find_activities(db, &search, &admin, "bb plastics").await?;
    let (new_co, _) = find_activities(db, &search, &admin, "apex polymers").await?;
    prove(
        "renaming a related company immediately stops matching old name and matches new name + subline",
        old_co.is_empty()
            && hit_for(&new_co, 5000001)
                .is_some_and(|h| h.detail.first().map(String::as_str) == Some("Apex Polymers Bhd")),
    )?;
    client
        .execute(
            "UPDATE companies SET deleted_at = now() WHERE tenant_id = 1 AND id = 5000001",
            &[],
        )
        .await?;
    let (deleted_co, _) = find_activities(db, &search, &admin, "apex polymers").await?;
    let (own_after_del, _) = find_activities(db, &search, &admin, "Quarterly review").await?;
    prove(
        "soft-deleting a related company stops matching it and removes it from the subline",
        deleted_co.is_empty()
            && hit_for(&own_after_del, 5000001)
                .is_some_and(|h| !h.detail.iter().any(|d| d.contains("Apex Polymers"))),
    )?;

    // 3. Normalized accents on related Person, live rename, and erasure.
    let (accent_hits, _) = find_activities(db, &search, &admin, "muller").await?;
    prove(
        "unaccented query 'muller' finds activity linked to 'Jürgen Müller' with live subline",
        hit_for(&accent_hits, 5000003)
            .is_some_and(|h| h.detail.first().map(String::as_str) == Some("Jürgen Müller")),
    )?;
    client
        .execute(
            "UPDATE persons SET name = 'Jürgen Lindqvist' WHERE tenant_id = 1 AND id = 5000001",
            &[],
        )
        .await?;
    let (old_person, _) = find_activities(db, &search, &admin, "muller").await?;
    let (new_person, _) = find_activities(db, &search, &admin, "lindqvist").await?;
    prove(
        "renaming a related person updates matching and subline immediately",
        old_person.is_empty()
            && hit_for(&new_person, 5000003)
                .is_some_and(|h| h.detail.first().map(String::as_str) == Some("Jürgen Lindqvist")),
    )?;
    client
        .execute(
            "UPDATE persons SET name = '[erased]', code = 'erased-5000001', email = NULL, phone = NULL, custom_fields = '{}'::jsonb, erased_at = now()
             WHERE tenant_id = 1 AND id = 5000001",
            &[],
        )
        .await?;
    let (erased_person, _) = find_activities(db, &search, &admin, "lindqvist").await?;
    let (own_after_erase, _) = find_activities(db, &search, &admin, "Prepare quotation").await?;
    prove(
        "erasing a related person immediately stops matching old name and never leaks it in subline",
        erased_person.is_empty()
            && hit_for(&own_after_erase, 5000003).is_some_and(|h| {
                !h.detail
                    .iter()
                    .any(|d| d.contains("Lindqvist") || d.contains("Müller"))
            }),
    )?;

    // 4. Merged record redirect (`base_records_redirects`).
    let (merged_survivor, _) = find_activities(db, &search, &admin, "Surviving Holdings").await?;
    let (merged_old, _) = find_activities(db, &search, &admin, "Legacy Merged").await?;
    prove(
        "activity pointing to a merged company matches the surviving company's name and shows survivor in subline",
        merged_old.is_empty()
            && hit_for(&merged_survivor, 5000004).is_some_and(|h| {
                h.detail.first().map(String::as_str) == Some("Surviving Holdings Bhd")
            }),
    )?;

    // 5. Assignee and account guest visibility + zero existence oracle (positive, mixed, and negation).
    let (viewer_ok, _) = find_activities(db, &search, &viewer, "Meridian").await?;
    prove(
        "authorized viewer finds both assigned and guest activities by related company name",
        hit_for(&viewer_ok, 5000005).is_some_and(|h| {
            h.detail.first().map(String::as_str) == Some("Meridian Precision Sdn Bhd")
        }) && hit_for(&viewer_ok, 5000006).is_some_and(|h| {
            h.detail.first().map(String::as_str) == Some("Meridian Precision Sdn Bhd")
        }),
    )?;
    let (neg_visible, _) = find_activities(db, &search, &viewer, "Renewal -Meridian").await?;
    prove(
        "when reader may view Meridian, 'Renewal -Meridian' excludes the activity",
        hit_for(&neg_visible, 5000005).is_none(),
    )?;

    // Deny admin.company.view (keeping admin.company.list allowed).
    client
        .execute(
            "UPDATE principal_capabilities SET is_allowed = false
             WHERE tenant_id = $1 AND user_id = $2 AND capability = 'admin.company.view'",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;
    let (denied_find, denied_count) = find_activities(db, &search, &viewer, "Meridian").await?;
    let denied_suggest = suggest_activities(db, &search, &viewer, "Meridian").await?;
    let denied_op = op_activities(db, &registry, &viewer, "Meridian").await?;
    let (denied_mixed, _) = find_activities(db, &search, &viewer, "Meridian Renewal").await?;
    let (denied_merged, _) = find_activities(db, &search, &viewer, "Surviving Holdings").await?;
    let (denied_neg, _) = find_activities(db, &search, &viewer, "Renewal -Meridian").await?;
    let (denied_own, _) = find_activities(db, &search, &viewer, "Renewal review").await?;
    let (denied_guest_own, _) = find_activities(db, &search, &viewer, "Guest briefing").await?;
    prove(
        "assignee/guest denied admin.company.view gets 0 hits for related company across find, suggest, op, mixed, and merged",
        denied_find.is_empty()
            && denied_count == 0
            && denied_suggest.is_empty()
            && denied_op.is_empty()
            && denied_mixed.is_empty()
            && denied_merged.is_empty(),
    )?;
    prove(
        "assignee denied admin.company.view gets no negation existence oracle on 'Renewal -Meridian'",
        hit_for(&denied_neg, 5000005).is_some(),
    )?;
    prove(
        "assignee and guest denied admin.company.view never see hidden company name in subline",
        hit_for(&denied_own, 5000005)
            .is_some_and(|h| !h.detail.iter().any(|d| d.contains("Meridian")))
            && hit_for(&denied_guest_own, 5000006)
                .is_some_and(|h| !h.detail.iter().any(|d| d.contains("Meridian"))),
    )?;

    // Restore admin.company.view, deny admin.company.list.
    client
        .execute(
            "UPDATE principal_capabilities SET is_allowed = (capability <> 'admin.company.list')
             WHERE tenant_id = $1 AND user_id = $2 AND capability IN ('admin.company.view','admin.company.list')",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;
    let (no_list_find, no_list_count) = find_activities(db, &search, &viewer, "Meridian").await?;
    let (no_list_own, _) = find_activities(db, &search, &viewer, "Renewal review").await?;
    prove(
        "reader denied admin.company.list gets 0 hits for related company and omits it from subline",
        no_list_find.is_empty()
            && no_list_count == 0
            && hit_for(&no_list_own, 5000005)
                .is_some_and(|h| !h.detail.iter().any(|d| d.contains("Meridian"))),
    )?;

    // Restore admin.company.list, deny admin.person.view.
    client
        .execute(
            "UPDATE principal_capabilities SET is_allowed = (capability <> 'admin.person.view')
             WHERE tenant_id = $1 AND user_id = $2 AND capability IN ('admin.company.list','admin.person.view')",
            &[&viewer.tenant(), &viewer.user()],
        )
        .await?;
    let (no_person, _) = find_activities(db, &search, &viewer, "Soraia").await?;
    let (own_person, _) = find_activities(db, &search, &viewer, "Intro call").await?;
    prove(
        "reader denied admin.person.view gets 0 hits for related person and omits it from subline",
        no_person.is_empty()
            && hit_for(&own_person, 5000007)
                .is_some_and(|h| !h.detail.iter().any(|d| d.contains("Soraia"))),
    )?;

    // 6. Per-record visibility (`core/document` + `core_document_access`).
    let (doc_ok, _) = find_activities(db, &search, &viewer, "Policy Manual").await?;
    let (doc_denied, doc_denied_count) =
        find_activities(db, &search, &viewer, "Acquisition Memo").await?;
    let (doc_own, _) = find_activities(db, &search, &viewer, "Board prep").await?;
    let (doc_neg, _) = find_activities(db, &search, &viewer, "Board prep -Acquisition").await?;
    let (doc_admin, _) = find_activities(db, &search, &admin, "Acquisition Memo").await?;
    prove(
        "per-record document visibility: viewer finds activity for shared document, not unshared document",
        hit_for(&doc_ok, 5000008)
            .is_some_and(|h| h.detail.first().map(String::as_str) == Some("Open Policy Manual"))
            && doc_denied.is_empty()
            && doc_denied_count == 0
            && hit_for(&doc_own, 5000009)
                .is_some_and(|h| !h.detail.iter().any(|d| d.contains("Acquisition")))
            && hit_for(&doc_neg, 5000009).is_some()
            && hit_for(&doc_admin, 5000009).is_some_and(|h| {
                h.detail.first().map(String::as_str) == Some("Secret Acquisition Memo")
            }),
    )?;

    // 7. Personal hidden kind (`search.hidden_kinds`): hiding companies keeps matching visible company names on activities.
    let shown: BTreeSet<String> = search
        .preferences(db, &viewer)
        .await?
        .into_iter()
        .map(|pref| pref.kind.id.to_owned())
        .filter(|id| id != "companies")
        .collect();
    search.keep(db, &viewer, &shown).await?;
    let hidden_co_found = search.find(db, &viewer, "Meridian", None, 1, 20).await?;
    prove(
        "hiding companies in search preferences hides company hits while still finding visible activities about Meridian",
        !hidden_co_found.hits.iter().any(|h| h.kind.id == "companies")
            && hidden_co_found.hits.iter().any(|h| {
                h.kind.id == "activities"
                    && h.id == "5000005"
                    && h.detail.first().map(String::as_str) == Some("Meridian Precision Sdn Bhd")
            }),
    )?;

    // 8. Cross-tenant isolation.
    let (cross_tenant, _) = find_activities(db, &search, &admin, "Tenant Two Secret").await?;
    prove(
        "tenant 1 never matches tenant 2 related companies or activities",
        cross_tenant.is_empty(),
    )?;

    // 9. Deterministic ORDER BY key DESC on both LIMIT 200 bounds (target branch + split-query holder arm).
    client
        .execute(
            "INSERT INTO companies (id,tenant_id,name,code,status,deleted_at)
             SELECT 5001000 + g, 1, 'Boundco Group ' || g, 'rel_bound_' || g, 'active', NULL
             FROM generate_series(1, 205) g",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO core_activities
               (id,tenant_id,company_id,subject,status,related_kind,related_id,shared,assignee_user_id,created_by,starts_at,ends_at)
             OVERRIDING SYSTEM VALUE VALUES
               (5001001,1,1,'Early group review','scheduled','company','5001001',false,$1,$1,now()+interval '1 hour',now()+interval '2 hours'),
               (5001205,1,1,'Latest group review','scheduled','company','5001205',false,$1,$1,now()+interval '1 hour',now()+interval '2 hours')",
            &[&admin.user()],
        )
        .await?;
    let (bound_targets, _) = find_activities(db, &search, &admin, "Boundco").await?;
    prove(
        "target LIMIT 200 deterministically keeps newest keys (ORDER BY key DESC): finds 5001205 and excludes 5001001",
        hit_for(&bound_targets, 5001205).is_some() && hit_for(&bound_targets, 5001001).is_none(),
    )?;

    client
        .execute(
            "INSERT INTO core_activities
               (id,tenant_id,company_id,subject,status,related_kind,related_id,shared,assignee_user_id,created_by,starts_at,ends_at)
             OVERRIDING SYSTEM VALUE
             SELECT 5002000 + g, 1, 1, 'Splitcand item ' || g, 'scheduled', 'company', '5000002', false, $1, $1,
                    CASE
                        WHEN g = 1 THEN now() + interval '10 days'
                        WHEN g = 205 THEN now() + interval '9 days'
                        ELSE now() + interval '1 hour'
                    END,
                    now() + interval '11 days'
             FROM generate_series(1, 205) g",
            &[&admin.user()],
        )
        .await?;
    let (bound_split, bound_split_count) =
        find_activities(db, &search, &admin, "Splitcand Meridian").await?;
    prove(
        "split-query holder LIMIT 200 deterministically keeps newest keys (ORDER BY key DESC): finds 5002205, excludes 5002001, and caps at 200",
        hit_for(&bound_split, 5002205).is_some()
            && hit_for(&bound_split, 5002001).is_none()
            && bound_split_count == 200,
    )?;

    // 10. Direct-only fallback on cost gate and savepoint-guarded QUERY_CANCELED (57014).
    client
        .execute(
            "INSERT INTO core_activities
               (id,tenant_id,company_id,subject,status,related_kind,related_id,shared,assignee_user_id,created_by,starts_at,ends_at)
             OVERRIDING SYSTEM VALUE
             VALUES (5000010,1,1,'Surviving direct review','scheduled','company','5000004',false,$1,$1,now()+interval '1 hour',now()+interval '2 hours')",
            &[&admin.user()],
        )
        .await?;
    let before_fallback = search.find(db, &admin, "Surviving", None, 1, 20).await?;
    prove(
        "baseline before fallback returns direct company 5000004, direct activity 5000010, and related-only activity 5000004",
        !before_fallback.broad
            && before_fallback
                .hits
                .iter()
                .any(|h| h.kind.id == "companies" && h.id == "5000004")
            && before_fallback
                .hits
                .iter()
                .any(|h| h.kind.id == "activities" && h.id == "5000010")
            && before_fallback
                .hits
                .iter()
                .any(|h| h.kind.id == "activities" && h.id == "5000004"),
    )?;

    // 10a. Cost-gate fallback: shadow base_records_redirects on this session with a high-COST
    // PL/pgSQL predicate (not inlined) so EXPLAIN on the related-target SQL exceeds
    // MAX_ESTIMATED_COST while direct-only SQL stays cheap.
    {
        let conn = db.get_mut().await?;
        conn.batch_execute(
            "CREATE FUNCTION pg_temp.costly_related() RETURNS boolean
                 LANGUAGE plpgsql VOLATILE COST 100000000 AS $$
             BEGIN
                 RETURN true;
             END;
             $$;
             CREATE TEMP VIEW base_records_redirects AS
                 SELECT tenant_id, kind, from_id, to_id
                 FROM public.base_records_redirects
                 WHERE pg_temp.costly_related();",
        )
        .await?;
    }
    let cost_fallback = search.find(db, &admin, "Surviving", None, 1, 20).await?;
    prove(
        "cost-gate fallback drops related-only hit 5000004 while preserving direct company 5000004 and direct activity 5000010 with subline",
        !cost_fallback.broad
            && cost_fallback
                .hits
                .iter()
                .any(|h| h.kind.id == "companies" && h.id == "5000004")
            && cost_fallback.hits.iter().any(|h| {
                h.kind.id == "activities"
                    && h.id == "5000010"
                    && h.detail.first().map(String::as_str) == Some("Surviving Holdings Bhd")
            })
            && !cost_fallback
                .hits
                .iter()
                .any(|h| h.kind.id == "activities" && h.id == "5000004"),
    )?;

    // 10b. Savepoint-guarded QUERY_CANCELED (57014) fallback: low-COST VOLATILE predicate passes
    // EXPLAIN, enters SAVEPOINT search_related, raises SQLSTATE 57014 (same as statement_timeout)
    // only on the related-target statement, rolls back to the savepoint, and runs direct-only SQL
    // + subline resolution cleanly on the same REPEATABLE READ transaction.
    {
        let conn = db.get_mut().await?;
        conn.batch_execute(
            "DROP VIEW pg_temp.base_records_redirects;
             DROP FUNCTION pg_temp.costly_related();
             CREATE FUNCTION pg_temp.cancel_related() RETURNS boolean
                 LANGUAGE plpgsql VOLATILE AS $$
             BEGIN
                 IF current_query() LIKE '%rel_targets%' THEN
                     RAISE EXCEPTION 'canceling statement due to statement timeout' USING ERRCODE = '57014';
                 END IF;
                 RETURN true;
             END;
             $$;
             CREATE TEMP VIEW base_records_redirects AS
                 SELECT tenant_id, kind, from_id, to_id
                 FROM public.base_records_redirects
                 WHERE pg_temp.cancel_related();",
        )
        .await?;
    }
    let cancel_fallback = search.find(db, &admin, "Surviving", None, 1, 20).await?;
    let cancel_suggest = search.suggest(db, &admin, "Surviving").await?;
    prove(
        "savepoint-guarded QUERY_CANCELED fallback on Search::find preserves direct hits and subline while dropping related-only hit 5000004",
        !cancel_fallback.broad
            && cancel_fallback
                .hits
                .iter()
                .any(|h| h.kind.id == "companies" && h.id == "5000004")
            && cancel_fallback.hits.iter().any(|h| {
                h.kind.id == "activities"
                    && h.id == "5000010"
                    && h.detail.first().map(String::as_str) == Some("Surviving Holdings Bhd")
            })
            && !cancel_fallback
                .hits
                .iter()
                .any(|h| h.kind.id == "activities" && h.id == "5000004"),
    )?;
    prove(
        "savepoint-guarded QUERY_CANCELED fallback on Search::suggest preserves direct hits while dropping related-only hit 5000004",
        !cancel_suggest.broad
            && cancel_suggest
                .hits
                .iter()
                .any(|h| h.kind.id == "companies" && h.id == "5000004")
            && cancel_suggest
                .hits
                .iter()
                .any(|h| h.kind.id == "activities" && h.id == "5000010")
            && !cancel_suggest
                .hits
                .iter()
                .any(|h| h.kind.id == "activities" && h.id == "5000004"),
    )?;

    // 10c. The same cancellation during planning: an IMMUTABLE predicate is folded while
    // EXPLAIN plans the related-target statement, so SQLSTATE 57014 is raised before it runs.
    {
        let conn = db.get_mut().await?;
        conn.batch_execute("ALTER FUNCTION pg_temp.cancel_related() IMMUTABLE")
            .await?;
    }
    let planning_cancel = search.find(db, &admin, "Surviving", None, 1, 20).await?;
    prove(
        "a statement timeout while planning related-target matching also preserves direct hits",
        !planning_cancel.broad
            && planning_cancel
                .hits
                .iter()
                .any(|h| h.kind.id == "activities" && h.id == "5000010")
            && !planning_cancel
                .hits
                .iter()
                .any(|h| h.kind.id == "activities" && h.id == "5000004"),
    )?;

    // Clean up session-local view and confirm normal related-target matching resumes immediately.
    {
        let conn = db.get_mut().await?;
        conn.batch_execute(
            "DROP VIEW pg_temp.base_records_redirects;
             DROP FUNCTION pg_temp.cancel_related();",
        )
        .await?;
    }
    let after_fallback = search.find(db, &admin, "Surviving", None, 1, 20).await?;
    prove(
        "after clearing cancellation, related-only activity 5000004 matches again",
        after_fallback
            .hits
            .iter()
            .any(|h| h.kind.id == "activities" && h.id == "5000004"),
    )?;

    println!("related-search-walkthrough: all checks passed");
    Ok(())
}
