use super::{Failure, Person};
use bilibi_database::Db;
use serde_json::{json, Value};
use tokio_postgres::Client;

const PRODUCT: &str = "core.product.create";
const TYPES: &str = "base.bulk_data.types";
const PREVIEW: &str = "base.bulk_data.import.preview";

fn product(types: &Value) -> Option<&Value> {
    types
        .as_array()?
        .iter()
        .find(|entry| entry["key"] == PRODUCT)
}

pub(super) async fn walk(admin: &Person<'_>, db: &mut Db, sql: &Client) -> Result<(), Failure> {
    let tenant = admin.scope.tenant();
    let user = admin.scope.user();
    let bytes =
        b"Code,Name,Kind,Unit,Category\r\nBULK-WALK,Imported Widget,goods,each,Physical\r\n";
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
    let preview = admin.pass(db, PREVIEW, id, &mapping).await?;
    let before = sql
        .query_opt(
            "SELECT id FROM core_products WHERE tenant_id=$1 AND code='BULK-WALK'",
            &[&tenant],
        )
        .await?;
    if preview.preview.create != 1 || before.is_some() {
        return Err("the discovered import did not preview one row without changes".into());
    }
    let run = admin
        .pass(db, "base.bulk_data.import.start", id, &mapping)
        .await?;
    let observed = sql.query_one(
        "SELECT EXISTS(SELECT 1 FROM core_products WHERE tenant_id=$1 AND code='BULK-WALK' AND category IS NULL), EXISTS(SELECT 1 FROM base_audit_mutations WHERE tenant_id=$1 AND trace_id=$2 AND auditable_type='product' AND actor_id=$3)",
        &[&tenant, &run.trace_id, &user],
    ).await?;
    if run.run.create != 1 || !observed.get::<_, bool>(0) || !observed.get::<_, bool>(1) {
        return Err("the discovered import did not create and audit the allowed product".into());
    }
    println!("Discovered Products import: denied without the grant, enforced the Grid restriction, previewed one row and created it with audit.");
    Ok(())
}
