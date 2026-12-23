//! Real owner and Records calls on an explicitly disposable migrated database.
//! This installs the walkthrough fixture. Never use a shared database.
use bilibi_database::page_write::{self, Event, Permit};
use bilibi_database::Db;
use bilibi_database::MutationBoundary;
use bilibi_product::{PriceInput, ProductInput, Products};
use bilibi_records::{Records, Reference};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{PageRequest, PageService};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
inventory::submit! {
    bilibi_module_registry::Contribution::new(bilibi_authz::VOCABULARY, "core/product.walkthrough", bilibi_module_registry::Provenance { module: "core/product", source: file!(), line: line!() }, &bilibi_authz::VocabularyContribution {
        domains: &[], verbs: &[], capabilities: &[],
        roles: &[bilibi_authz::RoleDefinition { code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false, capabilities: &[bilibi_product::VIEW, bilibi_product::MANAGE, bilibi_product::PRICES_MANAGE] }],
        system_principals: &[],
    })
}

type Error = Box<dyn std::error::Error>;

async fn products_html(
    app: &bilibi_web::App,
    db: &mut Db,
    scope: &Scope,
    query: &HashMap<String, String>,
) -> Result<String, Error> {
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("core/product.pages")?;
    let path = HashMap::new();
    let body = pages
        .as_ref()
        .0
        .render(PageRequest {
            operation: "list",
            scope: Some(scope),
            path: &path,
            query,
            body: &[],
            framed: false,
            db,
        })
        .await?;
    Ok(body.html)
}

async fn product_html(
    app: &bilibi_web::App,
    db: &mut Db,
    scope: &Scope,
    id: i64,
) -> Result<String, Error> {
    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("core/product.pages")?;
    let path = HashMap::from([("id".to_owned(), id.to_string())]);
    let query = HashMap::new();
    let body = pages
        .as_ref()
        .0
        .render(PageRequest {
            operation: "record",
            scope: Some(scope),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
            db,
        })
        .await?;
    Ok(body.html)
}

async fn uncontracted_write(
    db: &mut Db,
    boundary: &MutationBoundary,
    scope: &Scope,
    name: &str,
) -> Result<(), Error> {
    let failed = page_write::during(
        Event {
            service: "core/product.pages",
            name: name.to_owned(),
            permit: Permit::Contracts(vec![]),
        },
        async {
            let client = db.get_mut().await?;
            boundary
                .begin(client, scope.mutation_context("product.walkthrough"))
                .await
        },
    )
    .await;
    if failed.is_ok() {
        return Err("page write without a contract was allowed".into());
    }
    Ok(())
}

async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope, Error> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    Ok(app.security.guard(db, &login.token).await?)
}
#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_PRODUCT_WALKTHROUGH").as_deref() != Ok("disposable") {
        return Err("Set BILIBI_PRODUCT_WALKTHROUGH=disposable on a disposable database.".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "https://core-product-build.localhost")?;
    let products = app.services.get::<Products>(bilibi_product::SERVICE)?;
    let records = app.services.get::<Records>(bilibi_records::SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let grants = app
        .services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let manager = login(db, &app, "manager@example.test").await?;
    let viewer = login(db, &app, "viewer@example.test").await?;
    let other = login(db, &app, "manager@other.example.test").await?;
    let empty = products_html(&app, db, &manager, &HashMap::new()).await?;
    if !empty.contains("No products yet")
        || !empty.contains("Create your first product.")
        || empty.contains("No products match")
    {
        return Err("unfiltered products empty state".into());
    }
    let narrowed = products_html(
        &app,
        db,
        &manager,
        &HashMap::from([("search".into(), "no-such-product".into())]),
    )
    .await?;
    if !narrowed.contains("No products match. Create a product or change the filters.")
        || !narrowed.contains("Change the search or filters.")
        || narrowed.contains("No products yet")
    {
        return Err("filtered products empty state".into());
    }
    println!("products empty state branches on the filters");
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let capture = seen.clone();
    bilibi_module_registry::install_log_sink(move |event| {
        capture
            .lock()
            .expect("log sink")
            .push((event.template.to_owned(), event.detail));
    });
    uncontracted_write(db, &boundary, &manager, "create").await?;
    uncontracted_write(db, &boundary, &manager, "<script>").await?;
    let details: Vec<String> = seen
        .lock()
        .expect("log sink")
        .iter()
        .filter(|(template, _)| template.contains("page write without a contract"))
        .map(|(_, detail)| detail.clone())
        .collect();
    if details.len() != 2
        || !details[0].contains("event create on core/product.pages began product.walkthrough")
        || details[1].contains('<')
        || details[1].contains("script")
        || !details[1].contains("event unlisted on core/product.pages began product.walkthrough")
    {
        return Err(format!("page-write logs: {details:?}").into());
    }
    println!("page write without a contract names the event");
    let client = db.get_mut().await?;
    let input = ProductInput {
        code: String::new(),
        name: "Walkthrough annual support".into(),
        kind: "service".into(),
        base_unit: "year".into(),
        category: Some("Support".into()),
    };
    println!(
        "viewer create preview: {:?}",
        products.preview_create(&**client, &viewer, &input).await
    );
    let mut tx = boundary
        .begin(client, manager.mutation_context("product.walkthrough"))
        .await?;
    let product = products
        .create(&mut tx, &manager, &input)
        .await?
        .map_err(|e| format!("create refused: {e:?}"))?;
    tx.commit().await?;
    println!("created: {}", product.to_json());
    let mut tx = boundary
        .begin(client, manager.mutation_context("product.walkthrough"))
        .await?;
    let alpha = products
        .create(
            &mut tx,
            &manager,
            &ProductInput {
                code: "AAA".into(),
                name: "Alpha support".into(),
                kind: "goods".into(),
                base_unit: "item".into(),
                category: None,
            },
        )
        .await?
        .map_err(|e| format!("second create refused: {e:?}"))?;
    tx.commit().await?;
    println!("second created: {}", alpha.to_json());
    db.release();
    let asc = products_html(
        &app,
        db,
        &manager,
        &HashMap::from([
            ("sort_by".to_owned(), "code".to_owned()),
            ("sort_dir".to_owned(), "asc".to_owned()),
        ]),
    )
    .await?;
    let desc = products_html(
        &app,
        db,
        &manager,
        &HashMap::from([
            ("sort_by".to_owned(), "code".to_owned()),
            ("sort_dir".to_owned(), "desc".to_owned()),
        ]),
    )
    .await?;
    let position =
        |html: &str, name: &str| html.find(name).ok_or("row missing from the sorted list");
    if !asc.contains("aria-sort=\"ascending\"")
        || position(&asc, "Alpha support")? > position(&asc, "Walkthrough annual support")?
        || !desc.contains("aria-sort=\"descending\"")
        || position(&desc, "Alpha support")? < position(&desc, "Walkthrough annual support")?
    {
        return Err("the products list does not sort by code in the URL".into());
    }
    println!("products sort by a column from the URL");
    let client = db.get_mut().await?;
    println!(
        "cross-tenant product: {:?}",
        products.get(&**client, &other, product.id).await
    );
    // Nothing to switch on: the first price in a currency marks it used.
    let price = PriceInput {
        product: product.id,
        selling_company: 1,
        currency: "MYR".into(),
        effective_on: "2026-01-01".parse()?,
        amount: "1200.00".parse()?,
    };
    for (currency, amount) in [
        ("MYR", "0.0125"),
        ("MYR", "12.5"),
        ("JPY", "12.1"),
        ("USD", "12.00"),
        ("MYR", "0.01255"),
        ("MYR", "-1.00"),
    ] {
        let attempt = PriceInput {
            currency: currency.into(),
            amount: amount.parse()?,
            ..price.clone()
        };
        println!(
            "price {currency} {amount}: {:?}",
            products
                .preview_price(&**client, &manager, &attempt)
                .await?
        );
    }
    let mut tx = boundary
        .begin(
            client,
            manager.mutation_context("product.price.walkthrough"),
        )
        .await?;
    let saved = products
        .add_price(&mut tx, &manager, &price)
        .await?
        .map_err(|e| format!("price refused: {e:?}"))?;
    tx.commit().await?;
    println!("first price: {}", saved.to_json());
    println!(
        "duplicate: {:?}",
        products.preview_price(&**client, &manager, &price).await?
    );
    println!(
        "unassigned selling company: {:?}",
        products
            .preview_price(
                &**client,
                &manager,
                &PriceInput {
                    selling_company: 2,
                    ..price.clone()
                }
            )
            .await
    );
    let later = PriceInput {
        effective_on: "2026-07-01".parse()?,
        amount: "1350.00".parse()?,
        ..price.clone()
    };
    let mut tx = boundary
        .begin(
            client,
            manager.mutation_context("product.price.walkthrough"),
        )
        .await?;
    products
        .add_price(&mut tx, &manager, &later)
        .await?
        .map_err(|e| format!("later price refused: {e:?}"))?;
    tx.commit().await?;
    for (currency, on) in [
        ("MYR", "2025-12-31"),
        ("MYR", "2026-06-30"),
        ("MYR", "2026-07-01"),
        ("USD", "2026-07-01"),
    ] {
        println!(
            "lookup {currency} {on}: {:?}",
            products
                .price(&**client, &manager, product.id, 1, currency, on.parse()?)
                .await?
                .map(|p| p.to_json())
        );
    }
    // Release our connection before Records opens its own bounded queries.
    db.release();
    let hits = records
        .search(db, &manager, &["product"], "Walkthrough annual")
        .await?;
    println!("active picker: {hits:?}");
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(
            client,
            manager.mutation_context("product.retire.walkthrough"),
        )
        .await?;
    let retired = products
        .update(
            &mut tx,
            &manager,
            product.id,
            product.version,
            &json!({"status":"retired"}),
        )
        .await?
        .map_err(|e| format!("retire refused: {e:?}"))?;
    tx.commit().await?;
    println!("retired: {}", retired.to_json());
    println!(
        "new reference refused: {:?}",
        records
            .check(&**client, &manager, "product", &product.id.to_string())
            .await?
    );
    println!(
        "stale edit: {:?}",
        products
            .preview_update(
                &**client,
                &manager,
                product.id,
                product.version,
                &json!({"name":"Stale"})
            )
            .await?
    );
    println!(
        "retired price append: {:?}",
        products
            .preview_price(
                &**client,
                &manager,
                &PriceInput {
                    effective_on: "2026-08-01".parse()?,
                    ..price
                }
            )
            .await?
    );
    db.release();
    println!(
        "retired picker: {:?}",
        records
            .search(db, &manager, &["product"], "Walkthrough annual")
            .await?
    );
    println!(
        "earlier reference: {:?}",
        records
            .resolve(
                db,
                &manager,
                &[Reference::new("product", product.id.to_string())]
            )
            .await?
    );
    // A person with no desk learns where the company comes from instead of
    // reading a heading about a company nothing on the page chooses.
    db.get()
        .await?
        .execute(
            "DELETE FROM user_desks WHERE tenant_id=1 AND person_id=1",
            &[],
        )
        .await?;
    let no_desk = login(db, &app, "manager@example.test").await?;
    if no_desk.current_company().is_some() {
        return Err("the no-desk session still has a company".into());
    }
    let html = product_html(&app, db, &no_desk, product.id).await?;
    if !html.contains("product-selling-company")
        || !html.contains("Assign a desk in Users to see selling prices.")
        || !html.contains("href=\"/users\"")
    {
        return Err("the selling prices section does not say how to get a company".into());
    }
    println!("the selling prices section says a desk is needed when there is none");
    Ok(())
}
