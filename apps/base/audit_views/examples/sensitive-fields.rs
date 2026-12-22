//! Declared sensitive fields (`bilibi_audit::SENSITIVE_FIELDS`), on a
//! disposable, migrated database; no test harness. A payee records a bank
//! account number and an identity number. Those stay visible: the stored
//! evidence, `bilibi_audit`'s reads, and the rendered Data Mutations and record
//! History screens all carry them, through a creation, two edits and a
//! deletion. A company tax ID is declared sensitive by Core. The stored
//! evidence keeps it, neither screen shows it, an erased value still reads as
//! erased, and a reader whose role restricts it still sees it as restricted.
//!
//! ```text
//! BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes DATABASE_URL=... \
//!   cargo run -p bilibi-audit-views --example sensitive-fields
//! ```
use bilibi_audit::{subject_history, MASKED};
use bilibi_database::{Change, Db, Error, MutationBoundary};
use bilibi_personal_data::ERASED;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

const KIND: &str = "walkthrough.payee";
/// Account and identity numbers. Anyone who may open the record sees these.
const SHOWN: [&str; 3] = ["5140-1111", "5140-2222", "ID-900101"];
/// A company tax ID. Audit screens keep this out.
const TAX: [&str; 2] = ["TAX-OLD-1", "TAX-NEW-2"];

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

fn hides_tax(text: &str) -> bool {
    TAX.iter().all(|value| !text.contains(value))
}

fn shows_numbers(text: &str) -> bool {
    SHOWN.iter().all(|value| text.contains(value))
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
        SHOWN
            .iter()
            .chain(TAX.iter())
            .all(|value| stored.contains(value)),
    )?;
    let trail = subject_history(&**client, admin.0, &[KIND.into()], "1", 10).await?;
    db.release();
    let trail_text = trail
        .iter()
        .map(|entry| format!("{entry:?}"))
        .collect::<String>();
    check(
        "the read returns four changes and the account and identity numbers",
        trail.len() == 4 && shows_numbers(&trail_text) && hides_tax(&trail_text),
    )?;
    check(
        "a bank account and an identity number are not sensitive fields",
        trail.iter().all(|entry| entry.masked.is_empty()),
    )?;
    let accounts = |values: &Value| values["accounts"].clone();
    check(
        "an account number reads in full on both sides, and a cleared one only before",
        accounts(&trail[2].old_values) == json!([{"account_number": "5140-1111"}])
            && accounts(&trail[2].new_values) == json!([{"account_number": "5140-2222"}])
            && accounts(&trail[1].old_values) == json!([{"account_number": "5140-2222"}])
            && accounts(&trail[1].new_values) == json!([]),
    )?;
    check(
        "the identity number reads in full on every change",
        trail
            .iter()
            .all(|entry| format!("{}{}", entry.old_values, entry.new_values).contains("ID-900101")),
    )?;

    let html = history(&app, db, admin, KIND, "1").await?;
    check(
        "History shows the account and identity numbers",
        shows_numbers(&html) && hides_tax(&html) && !html.contains(MASKED),
    )?;
    check(
        "History still shows the fields beside the numbers",
        html.contains("PAYEE-1") && html.contains("Example Bank"),
    )?;
    let mut details = String::new();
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
            &format!(
                "Data Mutations shows the {} change with its numbers",
                entry.event
            ),
            hides_tax(&html) && !html.contains(MASKED),
        )?;
        details.push_str(&html);
    }
    check(
        "Data Mutations shows the account and identity numbers",
        shows_numbers(&details),
    )?;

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
        hides_tax(&html) && html.contains(MASKED) && html.contains(ERASED),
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
        hides_tax(&html) && html.contains(ERASED),
    )?;
    let html = history(&app, db, staff, "company", "1").await?;
    check(
        "a reader whose role restricts the tax ID sees it restricted",
        hides_tax(&html) && html.contains("Restricted") && !html.contains(MASKED),
    )?;
    Ok(())
}
