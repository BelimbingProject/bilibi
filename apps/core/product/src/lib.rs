//! Shared product identity and dated selling prices. Contract: README.md; ADR 22.
mod facade;
mod history;
mod operations;
mod records;
mod web;
use bilibi_authz::{CapabilityDefinition as C, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Method, PageWrites, Pending, Route, PAGE_WRITES, ROUTES,
    },
    Contribution, Layer, Module, Provenance, Service,
};
pub use facade::{
    Checked, FieldErrors, Price, PriceInput, Product, ProductInput, ProductQuery, Products,
};
pub use jiff::civil::Date;
pub use rust_decimal::Decimal;
use std::sync::Arc;
pub const SERVICE: &str = "core/product.products";
pub const VIEW: &str = "products.view";
pub const MANAGE: &str = "products.manage";
pub const PRICES_MANAGE: &str = "products.prices.manage";
pub(crate) const PAGES: &str = "core/product.pages";
/// What a product code may hold, shown under the Code box and in the agent
/// contract; `facade::code_allowed` is the rule.
pub(crate) const CODE_HINT: &str =
    "Letters, digits, '-', '_', '.' or '/' with no spaces (blank generates one).";
macro_rules! provenance {
    () => {
        Provenance {
            module: "core/product",
            source: file!(),
            line: line!(),
        }
    };
}
inventory::submit! {Module{
    id:"core/product",layer:Layer::Core,
    dependencies:&["base/table_columns", "base/agent_api","base/authz","base/bulk_data","base/database","base/datetime","base/locale","base/grid","base/menu","base/module_registry","base/records","base/search","base/tenancy","base/ui","core/company","core/currency"],
    migrations:&[
        ("core-product-001-product",include_str!("../migrations/001-product.sql")),
        ("core-product-002-search",include_str!("../migrations/002-search.sql")),
    ],
    services:&[
        Service{id:SERVICE,factory:|s|{let products=Arc::new(Products{currencies:s.get(bilibi_currency::SERVICE)?,records:s.get(bilibi_records::SERVICE)?});operations::bind(products.clone(),s.get(bilibi_bulk_data::SERVICE)?)?;Ok(products)}},
        Service{id:PAGES,factory:|s|Ok(Arc::new(bilibi_ui::page::PageService::<bilibi_tenancy::Scope,bilibi_database::Error>(Arc::new(web::Pages{products:s.get(SERVICE)?,parties:s.get("base/tenancy.parties")?,contracts:s.get(bilibi_agent_api::page::SERVICE)?,panels:bilibi_authz::record_panels("core/product","product-panel")?,views:s.get("base/grid.page_views")?,display:s.get("base/datetime.display")?,locales:s.get("base/locale.locales")?}))))},
    ],
}}
inventory::submit! {Contribution::new(VOCABULARY,"core/product",provenance!(),&VocabularyContribution{
    domains:&["products"],verbs:&["view","manage"],capabilities:&[C::tenant(VIEW),C::tenant(MANAGE),C::company(PRICES_MANAGE)],
    roles:&[RoleDefinition{code:"tenant_owner",name:"Tenant Owner",description:"Contributed system role; reconciled explicitly",grant_all:false,capabilities:&[VIEW,MANAGE,PRICES_MANAGE]},
        RoleDefinition::extension(bilibi_company::SALES_ROLE, &[VIEW]),
        RoleDefinition::job("product_maintainer", "Product maintainer", "Maintains shared product details.", &[VIEW, MANAGE]),
        RoleDefinition::job("pricing_lead", "Pricing lead", "Sets selling prices for products.", &[VIEW, PRICES_MANAGE]),
    ],system_principals:&[],
})}
inventory::submit! { Contribution::new(bilibi_authz::ORDINARY_JOBS, "core/product", provenance!(),
    &bilibi_authz::OrdinaryJobs(&[bilibi_company::SALES_ROLE, "product_maintainer", "pricing_lead"]),
) }
macro_rules! route{($id:literal,$path:literal,$operation:literal,$scope:expr)=>{inventory::submit!{Contribution::new(ROUTES,$id,provenance!(),&Route{company_scope:$scope,method:Method::Get,path:$path,service:PAGES,operation:$operation,access:Access::Capability(VIEW),framed:true})}};}
route!(
    "core/product.list",
    "/products",
    "list",
    CompanyScope::Tenant
);
route!(
    "core/product.record",
    "/products/{id}",
    "record",
    CompanyScope::Company
);
inventory::submit! {Contribution::new(PAGE_WRITES,PAGES,provenance!(),&PageWrites{service:PAGES,contracts:&[("grid", "base.grid.view.save"), ("grid", "base.grid.view.delete"), ("create","core.product.create"),("create","core.product.price.add"),("save_field","core.product.update"),("add_price","core.product.price.add")],pending:Pending::None})}
inventory::submit! {Contribution::new(bilibi_bulk_data::IMPORT_UNDO,"core.product.create",provenance!(),&bilibi_bulk_data::ImportUndo{delete:"core.product.import.undo",delete_id:"product_id",delete_version:"version",created_version:"version"})}
bilibi_menu::contribute!(
    "core/product",
    bilibi_menu::MenuItem::page("products", "Products", "/products")
        .under("core")
        .icon("cube")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(65)
);
