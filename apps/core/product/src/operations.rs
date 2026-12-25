use crate::{
    facade::invalid, Checked, PriceInput, ProductInput, Products, MANAGE, PRICES_MANAGE, VIEW,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
};
struct Bound {
    products: Arc<Products>,
    bulk: Arc<bilibi_bulk_data::BulkData>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();
pub(crate) fn bind(
    products: Arc<Products>,
    bulk: Arc<bilibi_bulk_data::BulkData>,
) -> bilibi_module_registry::Result<()> {
    BOUND.set(Bound { products, bulk }).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate product binding".into())
    })
}
fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal.into())
}
fn checked<T>(v: Checked<T>) -> bilibi_agent_api::Result<T> {
    v.map_err(bilibi_agent_api::Error::InvalidInput)
}
fn id(v: &Value, key: &str) -> bilibi_agent_api::Result<i64> {
    v[key].as_i64().filter(|v| *v > 0).ok_or_else(|| {
        bilibi_agent_api::Error::InvalidInput(invalid(key, "Choose a valid record."))
    })
}
fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
fn price_input(scope: &Scope, v: &Value) -> bilibi_agent_api::Result<PriceInput> {
    Ok(PriceInput {
        product: id(v, "product")?,
        selling_company: bilibi_agent_api::work_company_id(scope, v)?,
        currency: text(v, "currency").into(),
        effective_on: text(v, "effective_on").parse().map_err(|_| {
            bilibi_agent_api::Error::InvalidInput(invalid(
                "effective_on",
                "Use a date like 2026-11-04.",
            ))
        })?,
        amount: text(v, "amount").parse().map_err(|_| {
            bilibi_agent_api::Error::InvalidInput(invalid("amount", "Use an amount like 47.60."))
        })?,
    })
}
fn product_input(v: &Value) -> bilibi_agent_api::Result<ProductInput> {
    serde_json::from_value(v.clone()).map_err(|_| {
        bilibi_agent_api::Error::InvalidInput(invalid(
            "input",
            "Enter a product name, goods or service, and base unit.",
        ))
    })
}
fn output(v: Value) -> Output {
    Output::Data(Data::restricted(v, &HashSet::new()))
}
enum Read {
    List,
    Get,
    Price,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "core/product"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let b = bound()?;
            let client = client.sql_client().await?;
            let value = match self {
                Self::List => {
                    let page = input["page"].as_i64().unwrap_or(1).clamp(1, 1_000_000);
                    let size = input["page_size"].as_i64().unwrap_or(25).clamp(1, 100);
                    let (rows, total) = b
                        .products
                        .list(
                            client,
                            scope,
                            &crate::ProductQuery {
                                search: text(input, "search"),
                                status: text(input, "status"),
                                category: text(input, "category"),
                                sort: "",
                                desc: false,
                                limit: size,
                                offset: (page - 1) * size,
                            },
                        )
                        .await?;
                    json!({"products":rows,"total":total,"page":page,"page_size":size})
                }
                Self::Get => b
                    .products
                    .get(client, scope, id(input, "id")?)
                    .await?
                    .to_json(),
                Self::Price => {
                    let company = bilibi_agent_api::work_company_id(scope, input)?;
                    let currency =
                        bilibi_currency::normalize(text(input, "currency")).ok_or_else(|| {
                            bilibi_agent_api::invalid(
                                "currency",
                                "Choose a currency code like MYR or USD.",
                            )
                        })?;
                    let on = text(input, "on").parse().map_err(|_| {
                        bilibi_agent_api::invalid("on", "Use a date like 2026-11-04.")
                    })?;
                    let price = b
                        .products
                        .price(client, scope, id(input, "product")?, company, &currency, on)
                        .await?;
                    json!({"missing":price.is_none(),"price":price.map(|p|p.to_json())})
                }
            };
            Ok(output(value))
        })
    }
}
enum Write {
    Create,
    Update,
    Price,
    ImportUndo,
}
impl WriteHandler for Write {
    fn record_name(&self) -> Option<&'static str> {
        match self {
            Self::Create => Some("Product"),
            Self::Price => Some("Selling price"),
            _ => None,
        }
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        match self {
            Self::Create => Some(bilibi_agent_api::CreatedRecord {
                kind: "product",
                id_pointer: "/id",
            }),
            // A selling price has no Records page. The result id is the price, not the product.
            Self::Price => Some(bilibi_agent_api::CreatedRecord {
                kind: "selling_price",
                id_pointer: "/id",
            }),
            Self::Update | Self::ImportUndo => None,
        }
    }

    fn owner(&self) -> &'static str {
        "core/product"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(match self {
            Self::Create | Self::Update => {
                bilibi_agent_api::ResultPage::record("/products/{id}", "/id")
            }
            Self::Price => bilibi_agent_api::ResultPage::record_input("/products/{id}", "/product"),
            Self::ImportUndo => {
                bilibi_agent_api::ResultPage::record_input("/imports/{id}", "/run_id")
            }
        })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let b = bound()?;
            let p = &b.products;
            // Use the review's own read-only transaction; never take another pool connection.
            let sql = client.transaction().ok_or(Error::Internal)?;
            let value = match self {
                Self::Create => {
                    let after =
                        checked(p.preview_create(sql, scope, &product_input(input)?).await?)?;
                    if !after.code.is_empty()
                        && !client.reserve_explicit_preview_code("core.product.code", &after.code)
                    {
                        return Err(bilibi_agent_api::invalid(
                            "code",
                            "This code is already in use.",
                        ));
                    }
                    json!({"summary":format!("Create product {}",after.name),"after":after})
                }
                Self::Update => {
                    let after = checked(
                        p.preview_update(
                            sql,
                            scope,
                            id(input, "id")?,
                            id(input, "version")?,
                            &input["patch"],
                        )
                        .await?,
                    )?;
                    json!({"summary":format!("Update product {}",after.name),"after":after})
                }
                Self::Price => {
                    let after = checked(
                        p.preview_price(sql, scope, &price_input(scope, input)?)
                            .await?,
                    )?;
                    bilibi_company::preview_writable_company(
                        client,
                        after.selling_company,
                        "selling_company",
                    )?;
                    json!({"summary":format!("Add {} {} per base unit from {}",after.currency,after.amount,after.effective_on),"after":{"product":after.product,"selling_company":after.selling_company,"currency":after.currency,"amount":after.amount.to_string(),"effective_on":after.effective_on.to_string()}})
                }
                Self::ImportUndo => {
                    let run = id(input, "run_id")?;
                    let product_id = id(input, "product_id")?;
                    let version = id(input, "version")?;
                    b.bulk
                        .preview_undo(
                            sql,
                            scope,
                            "core.product.create",
                            run,
                            &product_id.to_string(),
                            version,
                        )
                        .await?;
                    let old = p
                        .preview_import_undo(sql, scope, product_id, version)
                        .await?;
                    json!({"summary":format!("Remove the unchanged product {} created by this import", old.name),"product_id":old.id,"version":old.version})
                }
            };
            Ok(value.into())
        })
    }
    fn lock_before_plan<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a, ()> {
        Box::pin(async move {
            if matches!(self, Self::Price) {
                bilibi_company::lock_company_writes(tx, scope).await?;
            }
            Ok(())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let b = bound()?;
            let p = &b.products;
            let value = match self {
                Self::Create => {
                    checked(p.create(tx, scope, &product_input(input)?).await?)?.to_json()
                }
                Self::Update => checked(
                    p.update(
                        tx,
                        scope,
                        id(input, "id")?,
                        id(input, "version")?,
                        &input["patch"],
                    )
                    .await?,
                )?
                .to_json(),
                Self::Price => {
                    checked(p.add_price(tx, scope, &price_input(scope, input)?).await?)?.to_json()
                }
                Self::ImportUndo => {
                    let run = id(input, "run_id")?;
                    let product_id = id(input, "product_id")?;
                    let version = id(input, "version")?;
                    b.bulk
                        .claim_undo(
                            tx,
                            scope,
                            "core.product.create",
                            run,
                            &product_id.to_string(),
                            version,
                        )
                        .await?;
                    p.undo_import(tx, scope, product_id, version).await?;
                    json!({"product_id": product_id, "removed": true})
                }
            };
            Ok(output(value))
        })
    }
}
fn list_schema() -> Value {
    json!({"type":"object","properties":{"search":{"type":"string","maxLength":200},"status":{"type":"string","enum":["active","retired",""]},"category":{"type":"string","maxLength":120,"description":"Part of a category name, in any case."},"page":{"type":"integer","minimum":1,"maximum":1000000},"page_size":{"type":"integer","minimum":1,"maximum":100}}})
}
fn get_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":1}}})
}
fn create_schema() -> Value {
    json!({"type":"object","required":["name","kind","base_unit"],"properties":{"code":{"type":"string","maxLength":64,"description":crate::CODE_HINT},"name":{"type":"string","maxLength":200},"kind":{"type":"string","enum":["goods","service"]},"base_unit":{"type":"string","maxLength":80},"category":{"type":"string","nullable":true,"maxLength":120}}})
}
fn update_schema() -> Value {
    json!({"type":"object","required":["id","version","patch"],"properties":{"id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1},"patch":{"type":"object","properties":{"name":{"type":"string","maxLength":200},"kind":{"type":"string","enum":["goods","service"]},"base_unit":{"type":"string","maxLength":80},"category":{"type":"string","nullable":true,"maxLength":120},"status":{"type":"string","enum":["active","retired"]}}}}})
}
fn price_schema() -> Value {
    json!({"type":"object","required":["product","currency","effective_on","amount"],"properties":{"product":{"type":"integer","minimum":1},"company_id":{"type":"integer","minimum":1,"description":"Omit to use the current working company."},"currency":{"type":"string","maxLength":3},"effective_on":{"type":"string","format":"date"},"amount":{"type":"string","maxLength":40,"x-bilibi-money":true}}})
}
fn lookup_schema() -> Value {
    json!({"type":"object","required":["product","currency","on"],"properties":{"product":{"type":"integer","minimum":1},"company_id":{"type":"integer","minimum":1,"description":"Omit to use the current working company."},"currency":{"type":"string","maxLength":3},"on":{"type":"string","format":"date"}}})
}
fn import_undo_schema() -> Value {
    json!({"type":"object","required":["run_id","product_id","version"],"properties":{"run_id":bilibi_bulk_data::import_run_id_schema(),"product_id":{"type":"integer","minimum":1},"version":{"type":"integer","minimum":1}}})
}
fn result_schema() -> Value {
    json!({"type":"object","description":"The product, dated selling price, or bounded list. A missing price is null with missing true; amounts are decimal strings."})
}
macro_rules! op {
    ($key:literal,$title:literal,$summary:literal,$cap:expr,$schema:ident,$handler:expr $(, say: [$($say:literal),+])?) => {
        Operation {
            key: $key,
            title: $title,
            summary: $summary,
            keywords: &["product", "selling", "price" $(, $($say),+)?],
            capability: $cap,
            input: $schema,
            output: result_schema,
            handler: $handler,
            channels: Channels::Every,
            step_up: &[],
        }
    };
}
inventory::submit! {Contribution::new(DEFINITIONS,"core/product.agent",Provenance{module:"core/product",source:file!(),line:line!()},&Definitions{
    operations:&[
        op!("core.product.list","List products","Find shared goods and services, including retired products.",VIEW,list_schema,Handler::Read(&Read::List), say: ["what do we sell", "find an item"]),
        op!("core.product.get","Read a product","Shared product facts; earlier references remain readable after retirement.",VIEW,get_schema,Handler::Read(&Read::Get)),
        op!("core.product.price","Find a selling price","Latest price effective on the requested date for exactly this company and currency. Missing is never zero.",VIEW,lookup_schema,Handler::Read(&Read::Price), say: ["how much does it cost"]),
        op!("core.product.create","Create a product","Create shared product identity. Leave code empty to generate one.",MANAGE,create_schema,Handler::SafeWrite(&Write::Create), say: ["add an item to sell", "new service"]),
        op!("core.product.update","Update a product","Change shared facts or retire a product using the version read. Earlier transaction snapshots stay unchanged.",MANAGE,update_schema,Handler::SafeWrite(&Write::Update)),
        op!("core.product.price.add","Add a selling price","Add an amount per base unit from a date for an authorized selling company. Duplicate dates are refused.",PRICES_MANAGE,price_schema,Handler::SafeWrite(&Write::Price), say: ["change a price", "raise prices"]),
        op!("core.product.import.undo","Remove an imported product","Remove an unchanged product created by an import that is currently being undone. Referenced products are left in place.",MANAGE,import_undo_schema,Handler::SafeWrite(&Write::ImportUndo)),
    ],guides:&[],
})}
