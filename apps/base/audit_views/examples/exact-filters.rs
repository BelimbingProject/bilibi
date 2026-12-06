//! The Audit lists' exact record and actor filters, on a disposable, migrated
//! database; no test harness. It records a small ledger in which several rows
//! look like "document 4" to a free-text search (the same ID under another
//! kind, IDs containing the digit 4, a subject name containing 4, document 4
//! in the other tenant) and several actors share the number 4 (user 4,
//! employee 4, user 14). Then it checks, through `bilibi_audit` and through the
//! rendered `/audit/mutations` and `/audit/actions` pages, that:
//!
//! - `record_kind` + `record_id` list document 4 of this tenant and nothing else;
//! - `actor_type` + `actor_id` list only that actor's rows, on both lists;
//! - an ID without its kind or type is refused by the read and lists nothing,
//!   with a reason, on the page.
//!
//! ```text
//! BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes DATABASE_URL=... \
//!   cargo run -p bilibi-audit-views --example exact-filters
//! ```
//!
//! Each run appends its rows (evidence is append-only); the checks hold on any
//! run because they compare every listed row with the filter, not a count.
use bilibi_audit::{list_actions, list_mutations, ActionQuery, MutationQuery};
use bilibi_database::Error;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{PageRequest, PageService};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Outcome<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DOCUMENT: &str = "core.document.document";

fn check(label: &str, condition: bool) -> Outcome {
    println!("{label}: {}", if condition { "ok" } else { "FAILED" });
    if condition {
        Ok(())
    } else {
        Err(label.to_owned().into())
    }
}

/// The row IDs a rendered list shows (`<prefix>-<id>` on each row).
fn listed(html: &str, prefix: &str) -> BTreeSet<i64> {
    let marker = format!("id=\"{prefix}-");
    html.match_indices(&marker)
        .filter_map(|(at, _)| {
            let rest = &html[at + marker.len()..];
            let end = rest.find('"')?;
            rest[..end].parse().ok()
        })
        .collect()
}

async fn render(
    service: &PageService<Scope, Error>,
    db: &mut bilibi_database::Db,
    scope: &Scope,
    operation: &'static str,
    query: &[(&str, &str)],
) -> Outcome<String> {
    let query: HashMap<String, String> = query
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let body = service
        .0
        .render(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &Default::default(),
            query: &query,
            body: &[],
            framed: false,
        })
        .await?;
    Ok(body.html)
}

#[tokio::main]
async fn main() -> Outcome {
    if std::env::var("BILIBI_DISPOSABLE_AUDIT_FIXTURE").as_deref() != Ok("yes") {
        return Err(
            "Set BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes and point DATABASE_URL at a disposable database."
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "https://audit-exact.localhost")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &login.token).await?;
    let tenant = admin.tenant();
    let other_tenant = if tenant == 1 { 2_i64 } else { 1 };

    // The ledger: (tenant, actor type, actor ID, kind, ID, subject name).
    let mutations = [
        (tenant, "user", 4_i64, DOCUMENT, "4", None),
        (tenant, "agent", 4, DOCUMENT, "4", None),
        (
            tenant,
            "user",
            14,
            DOCUMENT,
            "14",
            Some("Quarterly report 4"),
        ),
        (tenant, "user", 4, DOCUMENT, "40", None),
        (tenant, "user", 4, "base/queue.job", "4", None),
        (tenant, "agent", 4, "core.document.revision", "4", None),
        (other_tenant, "user", 4, DOCUMENT, "4", None),
    ];
    {
        let client = db.get().await?;
        for (n, (tenant, actor_type, actor_id, kind, id, name)) in mutations.iter().enumerate() {
            let age = f64::from(u32::try_from(n)? + 1) * 60.0;
            client
                .execute(
                    "INSERT INTO base_audit_mutations(tenant_id,actor_type,actor_id,auditable_type,auditable_id,subject_name,source,event,old_values,new_values,trace_id,occurred_at) \
                     VALUES($1,$2,$3,$4,$5,$6,'boundary','updated',$7,$8,'exact-filters',now() - make_interval(secs => $9))",
                    &[tenant, actor_type, actor_id, kind, id, name, &json!({"title": "before"}), &json!({"title": "after"}), &age],
                )
                .await?;
        }
        for (n, (actor_type, actor_id)) in
            [("user", 4_i64), ("agent", 4), ("user", 14), ("user", 4)]
                .iter()
                .enumerate()
        {
            let age = f64::from(u32::try_from(n)? + 1) * 60.0;
            client
                .execute(
                    "INSERT INTO base_audit_actions(tenant_id,actor_type,actor_id,event,payload,trace_id,is_retained,occurred_at) \
                     VALUES($1,$2,$3,'domain.exact_filters',$4,'exact-filters',false,now() - make_interval(secs => $5))",
                    &[&tenant, actor_type, actor_id, &json!({"note": "4"}), &age],
                )
                .await?;
        }
    }
    db.release();
    println!("recorded {} mutations and 4 actions", mutations.len());

    let wide = |query: MutationQuery| MutationQuery {
        page_size: 300,
        ..query
    };

    // Free-text search for "4" finds the neighbours too: why the exact filter exists.
    let searched = {
        let client = db.get_mut().await?;
        list_mutations(
            &mut *client,
            &admin,
            &wide(MutationQuery {
                search: "4".into(),
                ..MutationQuery::default()
            }),
        )
        .await?
    };
    check(
        "search \"4\" also lists other records (job 4, document 14, document 40)",
        searched
            .entries
            .iter()
            .any(|e| !(e.auditable_type == DOCUMENT && e.auditable_id == "4")),
    )?;

    // One record, exactly.
    let document = {
        let client = db.get_mut().await?;
        list_mutations(
            &mut *client,
            &admin,
            &wide(MutationQuery {
                auditable_type: DOCUMENT.into(),
                auditable_id: "4".into(),
                ..MutationQuery::default()
            }),
        )
        .await?
    };
    check(
        "record core.document.document 4 lists both of its changes",
        document.entries.len() >= 2,
    )?;
    check(
        "every row listed is document 4 (not 14, 40, job 4 or revision 4)",
        document
            .entries
            .iter()
            .all(|e| e.auditable_type == DOCUMENT && e.auditable_id == "4"),
    )?;
    let other: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type=$2 AND auditable_id='4'",
            &[&other_tenant, &DOCUMENT],
        )
        .await?
        .get(0);
    db.release();
    let ours: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type=$2 AND auditable_id='4' AND occurred_at >= now() - interval '30 days'",
            &[&tenant, &DOCUMENT],
        )
        .await?
        .get(0);
    db.release();
    check(
        "the other tenant's document 4 is not listed",
        other > 0 && i64::try_from(document.total_entries)? == ours,
    )?;

    // One actor, exactly, on Data Mutations.
    let actor = {
        let client = db.get_mut().await?;
        list_mutations(
            &mut *client,
            &admin,
            &wide(MutationQuery {
                actor_type: "user".into(),
                actor_id: Some(4),
                ..MutationQuery::default()
            }),
        )
        .await?
    };
    check(
        "user 4 lists its changes, and only user 4's (not employee 4 or user 14)",
        actor.entries.len() >= 3
            && actor
                .entries
                .iter()
                .all(|e| e.actor_type == "user" && e.actor_id == 4),
    )?;

    // One actor, exactly, on Audit Actions.
    let actions = {
        let client = db.get_mut().await?;
        list_actions(
            &mut *client,
            &admin,
            &ActionQuery {
                actor_type: "user".into(),
                actor_id: Some(4),
                diagnostics: true,
                page_size: 300,
                ..ActionQuery::default()
            },
        )
        .await?
    };
    check(
        "Audit Actions: user 4 lists its actions, and only user 4's",
        actions.entries.len() >= 2
            && actions
                .entries
                .iter()
                .all(|e| e.actor_type == "user" && e.actor_id == 4),
    )?;

    // An ID alone names many records or actors, so the read refuses it.
    for (label, query) in [
        (
            "a record ID without its kind is refused",
            MutationQuery {
                auditable_id: "4".into(),
                ..MutationQuery::default()
            },
        ),
        (
            "an actor ID without its type is refused",
            MutationQuery {
                actor_id: Some(4),
                ..MutationQuery::default()
            },
        ),
    ] {
        let client = db.get_mut().await?;
        let refused = matches!(
            list_mutations(&mut *client, &admin, &query).await,
            Err(Error::Invalid)
        );
        check(label, refused)?;
    }
    {
        let client = db.get_mut().await?;
        let refused = matches!(
            list_actions(
                &mut *client,
                &admin,
                &ActionQuery {
                    actor_type: "ai".into(),
                    actor_id: Some(4),
                    ..ActionQuery::default()
                },
            )
            .await,
            Err(Error::Invalid)
        );
        check(
            "Audit Actions: an actor ID with AI Connect (not an actor type) is refused",
            refused,
        )?;
    }
    db.release();

    // The pages list exactly what the read lists.
    let mutations_page = app
        .services
        .get::<PageService<Scope, Error>>("base/audit_views.mutations")?;
    let html = render(
        &mutations_page,
        db,
        &admin,
        "mutations",
        &[
            ("record_kind", DOCUMENT),
            ("record_id", "4"),
            ("page_size", "300"),
        ],
    )
    .await?;
    let expected: BTreeSet<i64> = document.entries.iter().map(|e| e.id).collect();
    check(
        "/audit/mutations?record_kind=core.document.document&record_id=4 shows document 4's rows only",
        listed(&html, "mutations") == expected,
    )?;
    let html = render(
        &mutations_page,
        db,
        &admin,
        "mutations",
        &[
            ("actor_type", "user"),
            ("actor_id", "4"),
            ("page_size", "300"),
        ],
    )
    .await?;
    let expected: BTreeSet<i64> = actor.entries.iter().map(|e| e.id).collect();
    check(
        "/audit/mutations?actor_type=user&actor_id=4 shows user 4's rows only",
        listed(&html, "mutations") == expected,
    )?;
    let html = render(
        &mutations_page,
        db,
        &admin,
        "mutations",
        &[("record_id", "4")],
    )
    .await?;
    check(
        "/audit/mutations?record_id=4 lists nothing and asks for the kind",
        listed(&html, "mutations").is_empty()
            && html.contains("Enter the record kind to filter by record ID."),
    )?;
    let actions_page = app
        .services
        .get::<PageService<Scope, Error>>("base/audit_views.pages")?;
    let html = render(
        &actions_page,
        db,
        &admin,
        "actions",
        &[
            ("actor_type", "user"),
            ("actor_id", "4"),
            ("diagnostics", "show"),
            ("page_size", "300"),
        ],
    )
    .await?;
    let expected: BTreeSet<i64> = actions.entries.iter().map(|e| e.id).collect();
    check(
        "/audit/actions?actor_type=user&actor_id=4 shows user 4's actions only",
        listed(&html, "actions") == expected,
    )?;
    let html = render(&actions_page, db, &admin, "actions", &[("actor_id", "4")]).await?;
    check(
        "/audit/actions?actor_id=4 lists nothing and asks for the actor type",
        listed(&html, "actions").is_empty()
            && html.contains("Choose an actor type to filter by actor ID."),
    )?;
    Ok(())
}
