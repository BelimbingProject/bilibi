use super::{Failure, Person};
use bilibi_database::Db;
use serde_json::{json, Value};
use tokio_postgres::Client;

const PRODUCT: &str = "core.product.create";
const COMPANY: &str = "core.company.create";
const TYPES: &str = "base.bulk_data.types";
const PREVIEW: &str = "base.bulk_data.import.preview";
const START: &str = "base.bulk_data.import.start";

fn product(types: &Value) -> Option<&Value> {
    types
        .as_array()?
        .iter()
        .find(|entry| entry["key"] == PRODUCT)
}

async fn check_repeated_code(
    admin: &Person<'_>,
    db: &mut Db,
    run: i64,
    mapping: &Value,
) -> Result<(), Failure> {
    let checked = admin.pass(db, PREVIEW, run, mapping).await?;
    let rows = admin
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id": run, "pass": "preview", "outcome": "error"}),
        )
        .await?;
    if checked.preview.create != 1 || checked.preview.error != 1 || rows[0]["row"] != 2 {
        return Err("The import check should accept the first code and refuse row 2.".into());
    }
    Ok(())
}

pub(super) async fn walk(admin: &Person<'_>, db: &mut Db, sql: &Client) -> Result<(), Failure> {
    let tenant = admin.scope.tenant();
    let user = admin.scope.user();
    let bytes =
        b"Code,Name,Kind,Unit,Category\r\nBULK-WALK,Imported Widget,goods,each,Physical\r\nBULK-WALK,Second Widget,goods,each,Physical\r\n";
    if product(&admin.read(db, TYPES, json!({})).await?).is_some()
        || admin
            .upload(db, PRODUCT, "products.csv", bytes)
            .await
            .is_ok()
    {
        return Err("someone without the product write grant could access the import".into());
    }
    sql.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'products.manage',true)",
        &[&tenant, &user],
    ).await?;
    sql.execute(
        "INSERT INTO field_restrictions(tenant_id,role_id,table_id,field_id) SELECT tenant_id,id,'products','category' FROM roles WHERE tenant_id=$1 AND code='manager'",
        &[&tenant],
    ).await?;
    let types = admin.read(db, TYPES, json!({})).await?;
    let fields = product(&types)
        .and_then(|entry| entry["fields"].as_array())
        .ok_or("the permitted product import was not discovered")?;
    if fields.iter().any(|field| field["name"] == "category") {
        return Err("the restricted category was offered".into());
    }
    let id = admin.upload(db, PRODUCT, "products.csv", bytes).await?;
    let mut mapping = json!({"fields": [
        {"field": "code", "column": "Code"},
        {"field": "name", "column": "Name"},
        {"field": "kind", "column": "Kind"},
        {"field": "base_unit", "column": "Unit"},
        {"field": "category", "column": "Category"}
    ]});
    if admin.pass(db, PREVIEW, id, &mapping).await.is_ok() {
        return Err("the import accepted a restricted mapping".into());
    }
    mapping["fields"].as_array_mut().unwrap().pop();
    check_repeated_code(admin, db, id, &mapping).await?;
    let before = sql
        .query_opt(
            "SELECT id FROM core_products WHERE tenant_id=$1 AND code='BULK-WALK'",
            &[&tenant],
        )
        .await?;
    if before.is_some() {
        return Err("The Product check created a record.".into());
    }
    let run = admin.pass(db, START, id, &mapping).await?;
    let observed = sql.query_one(
        "SELECT EXISTS(SELECT 1 FROM core_products WHERE tenant_id=$1 AND code='BULK-WALK' AND name='Imported Widget' AND category IS NULL), EXISTS(SELECT 1 FROM base_audit_mutations WHERE tenant_id=$1 AND trace_id=$2 AND auditable_type='product' AND actor_id=$3)",
        &[&tenant, &run.trace_id, &user],
    ).await?;
    if run.run.create != 1
        || run.run.error != 1
        || !observed.get::<_, bool>(0)
        || !observed.get::<_, bool>(1)
    {
        return Err("the discovered import did not create and audit the allowed product".into());
    }
    let id = admin
        .upload(
            db,
            COMPANY,
            "companies.csv",
            b"Code,Name\r\nBULK-COMPANY,First Discovered Company\r\nBULK-COMPANY,Another Discovered Company\r\n",
        )
        .await?;
    let mapping = json!({"fields": [
        {"field": "code", "column": "Code"},
        {"field": "name", "column": "Name"}
    ]});
    check_repeated_code(admin, db, id, &mapping).await?;
    let before = sql
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code='BULK-COMPANY'",
            &[&tenant],
        )
        .await?;
    if before.is_some() {
        return Err("The Company check created a record.".into());
    }
    let run = admin.pass(db, START, id, &mapping).await?;
    let saved: String = sql
        .query_one(
            "SELECT name FROM companies WHERE tenant_id=$1 AND code='BULK-COMPANY'",
            &[&tenant],
        )
        .await?
        .get(0);
    if run.run.create != 1 || run.run.error != 1 || saved != "First Discovered Company" {
        return Err(
            "Company import should create the first company and refuse its repeated code".into(),
        );
    }
    println!("Discovered CSV imports refused repeated codes for Products and Companies during both check and import.");
    Ok(())
}
