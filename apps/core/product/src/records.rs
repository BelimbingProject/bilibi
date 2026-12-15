use bilibi_database::Error;
use bilibi_records::{Access, RecordKind, RecordOwner};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use std::collections::{BTreeMap, BTreeSet};
struct ProductRecords;
static RECORDS: ProductRecords = ProductRecords;
impl ProductRecords {
    async fn check(
        &self,
        client: &dyn ProofClient,
        scope: &Scope,
        id: &str,
        select: bool,
    ) -> bilibi_database::Result<Access> {
        match bilibi_authz::authorize_proof(client, scope, crate::VIEW).await {
            Ok(()) => {}
            Err(Error::Forbidden) => return Ok(Access::Forbidden),
            Err(e) => return Err(e),
        }
        let Ok(id) = id.parse::<i64>() else {
            return Ok(Access::NotFound);
        };
        let row = client
            .query_opt(
                "SELECT status FROM core_products WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &id],
            )
            .await?;
        Ok(match row {
            None => Access::NotFound,
            Some(row) if select && row.get::<_, String>(0) != "active" => Access::Forbidden,
            Some(_) => Access::Readable,
        })
    }

    async fn check_many(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        ids: &[String],
        select: bool,
    ) -> bilibi_database::Result<BTreeSet<String>> {
        let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
        for raw in ids {
            if let Ok(id) = raw.parse::<i64>() {
                by_id.entry(id).or_default().push(raw.as_str());
            }
        }
        if by_id.is_empty() {
            return Ok(BTreeSet::new());
        }
        match bilibi_authz::authorize_proof(client, scope, crate::VIEW).await {
            Ok(()) => {}
            Err(Error::Forbidden) => return Ok(BTreeSet::new()),
            Err(e) => return Err(e),
        }
        let wanted: Vec<i64> = by_id.keys().copied().collect();
        let sql = if select {
            "SELECT id FROM core_products WHERE tenant_id=$1 AND id=ANY($2) AND status='active'"
        } else {
            "SELECT id FROM core_products WHERE tenant_id=$1 AND id=ANY($2)"
        };
        let mut readable = BTreeSet::new();
        for row in client.query(sql, &[&scope.tenant(), &wanted]).await? {
            let id: i64 = row.get(0);
            if let Some(raws) = by_id.get(&id) {
                readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
            }
        }
        Ok(readable)
    }
}
impl RecordOwner for ProductRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(self.check(client, scope, id, false))
    }
    fn select<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, Access> {
        Box::pin(self.check(client, scope, id, true))
    }
    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(self.check_many(client, scope, ids, false))
    }
    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(self.check_many(client, scope, ids, true))
    }
}
bilibi_records::declare!(
    "core/product",
    RecordKind::new("product", "products", &RECORDS).page("/products/{id}")
);
use bilibi_grid::{Field, FieldType, GridContribution, Source, TableDecl};
static GRID:GridContribution=GridContribution{
    record_fields:&[],tables:&[TableDecl::new("products","Products",crate::VIEW,
        Source::tenant("SELECT id,code,name,kind,base_unit,category,status,version,search_vector FROM core_products WHERE tenant_id=$1"),"id",&[
            Field::new("id","ID",FieldType::Integer).protected(),Field::new("code","Code",FieldType::String).protected(),Field::new("name","Name",FieldType::String).protected(),Field::choice("kind","Kind",&["goods","service"]).protected(),Field::new("base_unit","Base unit",FieldType::String).protected(),Field::new("category","Category",FieldType::String).protected(),Field::choice("status","Status",&["active","retired"]).protected(),Field::new("version","Version",FieldType::Integer).protected(),Field::new("search_vector","Search terms",FieldType::String).hidden(),
        ]).label_field("name").record_types(&["product"]).list_address("/products")],links:&[],
};
bilibi_grid::contribute!("core/product", "product.grid", &GRID);

static SEARCH: bilibi_search::Searchable =
    bilibi_search::Searchable::new("products", "name", "search_vector", "/products/{id}")
        .title_trigrams()
        .subtitle(&["code", "category"])
        .prefix(&["code"])
        .state("status", &["retired"])
        .normalized();
bilibi_search::contribute!("core/product", "product.search", &SEARCH);
