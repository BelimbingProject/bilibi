//! Declared sensitive fields (`bilibi_audit::SENSITIVE_FIELDS`), on a
//! disposable, migrated database; no test harness. This example declares two
//! fields of its own kind `walkthrough.payee`, one of them a list, and records a
//! creation, two edits and a deletion through the audited mutation boundary.
//! It then checks that the stored evidence keeps the values while neither
//! `bilibi_audit`'s reads nor the rendered Data Mutations and record History
//! screens carry one, that each change still shows as a change, that an erased
//! value still reads as erased, and that a
//! reader whose role restricts the company tax ID still sees it as restricted.
//!
//! ```text
//! BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes DATABASE_URL=... \
//!   cargo run -p bilibi-audit-views --example sensitive-fields
//! ```
use bilibi_audit::{subject_history, SensitiveFields, MASKED, SENSITIVE_FIELDS};
use bilibi_database::{Change, Db, Error, MutationBoundary};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_personal_data::ERASED;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

const KIND: &str = "walkthrough.payee";
/// Every value below that no screen may carry.
const VALUES: [&str; 5] = [
    "5140-1111",
    "5140-2222",
    "ID-900101",
    "TAX-OLD-1",
    "TAX-NEW-2",
];

inventory::submit! { Contribution::new(SENSITIVE_FIELDS, KIND, Provenance { module: "base/audit_views", source: file!(), line: line!() }, &SensitiveFields {
    kind: KIND, fields: &["identity_number", "accounts"],
}) }
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Outcome<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn check(label: &str, condition: bool) -> Outcome {
    println!("{label}: {}", if condition { "ok" } else { "FAILED" });
    if condition {
        Ok(())
    } else {
        Err(label.to_owned().into())
    }
}

fn clean(text: &str) -> bool {
    VALUES.iter().all(|value| !text.contains(value))
}

/// Mounts a page and answers one event, as a browser does.
async fn live(
    app: &bilibi_web::App,
    db: &mut Db,
    (scope, token): (&Scope, &str),
    (service, operation): (&'static str, &'static str),
    path: &[(&str, &str)],
    event: Value,
) -> Outcome<String> {
    let path: HashMap<String, String> = path
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let pages = app.services.get::<PageService<Scope, Error>>(service)?;
    let mut state = pages
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &path,
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("the page is not live")?;
    Ok(state
        .update(LiveRequest {
            db,
            scope,
            credential: token,
            input: LiveInput::Event(&event),
        })
        .await?
        .html)
}

async fn history(
    app: &bilibi_web::App,
    db: &mut Db,
    reader: (&Scope, &str),
    kind: &str,
    id: &str,
) -> Outcome<String> {
    live(
        app,
        db,
        reader,
        ("base/audit_views.history", "record"),
        &[
            ("panel", "walkthrough-history"),
            ("kinds", kind),
            ("id", id),
        ],
        json!({"type": "toggle"}),
    )
    .await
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
    let app = bilibi_web::App::new(&pool, "https://audit-sensitive.localhost")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    // Staff's role restricts the company tax ID (walkthrough fixture).
    db.get()
        .await?
        .execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,3,'admin.audit.log.list') ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    db.release();
    let mut scopes = Vec::new();
    for email in ["admin@example.test", "staff@example.test"] {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        scopes.push((app.security.guard(db, &login.token).await?, login.token));
    }
    let admin = (&scopes[0].0, scopes[0].1.as_str());
    let staff = (&scopes[1].0, scopes[1].1.as_str());

    let payee = |account: &str, identity: &str| {
        let accounts = if account.is_empty() {
            json!([])
        } else {
            json!([{"account_number": account}])
        };
        json!({"reference": "PAYEE-1", "bank": "Example Bank",
            "identity_number": identity, "accounts": accounts})
    };
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    for (kind, old, new) in [
        (KIND, Value::Null, payee("5140-1111", "ID-900101")),
        (
            KIND,
            payee("5140-1111", "ID-900101"),
            payee("5140-2222", "ID-900101"),
        ),
        (
            KIND,
            payee("5140-2222", "ID-900101"),
            payee("", "ID-900101"),
        ),
        (KIND, payee("", "ID-900101"), Value::Null),
        (
            "company",
            json!({"tax_id": "TAX-OLD-1"}),
            json!({"tax_id": "TAX-NEW-2"}),
        ),
        (
            "company",
            json!({"tax_id": "TAX-NEW-2"}),
            json!({"tax_id": ERASED}),
        ),
    ] {
        let mut tx = boundary
            .begin(
                db.get_mut().await?,
                admin.0.mutation_context("walkthrough.sensitive-fields"),
            )
            .await?;
        tx.mutate(move |_| {
            Box::pin(async move {
                Ok((
                    (),
                    vec![Change {
                        kind: kind.into(),
                        id: 1,
                        old,
                        new,
                    }],
                ))
            })
        })
        .await?;
        tx.commit().await?;
        db.release();
    }

    let client = db.get_mut().await?;
    let stored: String = client
        .query_one(
            "SELECT string_agg(coalesce(old_values::text,'')||coalesce(new_values::text,''),' ') \
             FROM base_audit_mutations WHERE trace_id IS NOT NULL AND auditable_id='1' AND auditable_type IN ($1,'company')",
            &[&KIND],
        )
        .await?
        .get(0);
    check(
        "the stored evidence keeps every value",
        VALUES.iter().all(|value| stored.contains(value)),
    )?;
    let trail = subject_history(&**client, admin.0, &[KIND.into()], "1", 10).await?;
    db.release();
    check(
        "the read returns four changes and no value",
        trail.len() == 4 && trail.iter().all(|entry| clean(&format!("{entry:?}"))),
    )?;
    let fields = |entry: usize| trail[entry].masked.join(",");
    check(
        "each change names only the sensitive fields it changed",
        fields(0) == "identity_number"
            && fields(1) == "accounts"
            && fields(2) == "accounts"
            && fields(3) == "accounts,identity_number",
    )?;
    let accounts = |values: &Value| values["accounts"].clone();
    check(
        "a replaced value reads masked on both sides, a cleared one only before",
        accounts(&trail[2].old_values) == MASKED
            && accounts(&trail[2].new_values) == MASKED
            && accounts(&trail[1].old_values) == MASKED
            && accounts(&trail[1].new_values) == json!([]),
    )?;

    let html = history(&app, db, admin, KIND, "1").await?;
    check(
        "History shows the changes masked and tagged Sensitive",
        clean(&html) && html.contains(MASKED) && html.contains("Sensitive"),
    )?;
    check(
        "History still shows the fields nobody declared",
        html.contains("PAYEE-1") && html.contains("Example Bank"),
    )?;
    for entry in &trail {
        let html = live(
            &app,
            db,
            admin,
            ("base/audit_views.mutations", "mutations"),
            &[],
            json!({"type": "toggle_details", "id": entry.id.to_string()}),
        )
        .await?;
        check(
            &format!("Data Mutations shows the {} change masked", entry.event),
            clean(&html) && html.contains(MASKED),
        )?;
    }

    let client = db.get_mut().await?;
    let company = subject_history(&**client, admin.0, &["company".into()], "1", 1).await?;
    db.release();
    check(
        "an erased value reads erased, and the one it replaced masked",
        company[0].old_values["tax_id"] == MASKED && company[0].new_values["tax_id"] == ERASED,
    )?;
    let html = history(&app, db, admin, "company", "1").await?;
    check(
        "History masks a company's tax ID for an administrator and shows its erasure",
        clean(&html) && html.contains(MASKED) && html.contains(ERASED),
    )?;
    let html = live(
        &app,
        db,
        admin,
        ("base/audit_views.mutations", "mutations"),
        &[],
        json!({"type": "toggle_details", "id": company[0].id.to_string()}),
    )
    .await?;
    check(
        "Data Mutations shows the erasure",
        clean(&html) && html.contains(ERASED),
    )?;
    let html = history(&app, db, staff, "company", "1").await?;
    check(
        "a reader whose role restricts the tax ID sees it restricted",
        clean(&html) && html.contains("Restricted") && !html.contains(MASKED),
    )?;
    Ok(())
}
