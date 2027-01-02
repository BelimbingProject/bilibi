use crate::{
    page_metadata::{authorize_table_page, metadata, pages, PageMetadata},
    shared_views::{canonical_arrangement, ROLE_AUDIENCE_LABEL},
    Audience, Catalog, PageViews, View, SHARE_VIEWS,
};
use bilibi_agent_api::{
    AudiencePreview, Channels, Definitions, Guide, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_tenancy::{Channel, Scope};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

static BOUND: OnceLock<Arc<PageViews>> = OnceLock::new();
pub(crate) fn bind(views: Arc<PageViews>) -> bilibi_module_registry::Result<()> {
    BOUND
        .set(views)
        .map_err(|_| RegistryError::Service("duplicate grid views binding".into()))
}
fn bound() -> bilibi_agent_api::Result<&'static PageViews> {
    BOUND.get().map(AsRef::as_ref).ok_or(Error::Internal.into())
}
fn audience(input: &Value) -> bilibi_agent_api::Result<Audience> {
    let has_only_me = input.get("only_me").is_some();
    let has_everyone = input.get("everyone").is_some();
    let has_roles = input.get("roles").is_some();
    if input["only_me"].as_bool() == Some(true) && !has_everyone && !has_roles {
        return Ok(Audience::OnlyMe);
    }
    if input["everyone"].as_bool() == Some(true) && !has_only_me && !has_roles {
        return Ok(Audience::Everyone);
    }
    let roles: Vec<i64> =
        serde_json::from_value(input["roles"].clone()).map_err(|_| Error::Invalid)?;
    if has_only_me
        || has_everyone
        || roles.is_empty()
        || roles.len() > crate::shared_views::MAX_ROLES
        || roles.iter().any(|id| *id <= 0)
    {
        return Err(bilibi_agent_api::invalid(
            "audience",
            "choose only_me, everyone, or one to 50 roles",
        ));
    }
    Ok(Audience::Roles(roles))
}
fn params(input: &Value) -> bilibi_agent_api::Result<BTreeMap<String, String>> {
    let params = serde_json::from_str(input["params"].as_str().ok_or(Error::Invalid)?)
        .map_err(|_| Error::Invalid)?;
    Ok(crate::shared_views::clean_params(&params)?)
}
fn view(input: &Value, table: &str) -> bilibi_agent_api::Result<View> {
    let stored: Value = serde_json::from_str(input["view"].as_str().ok_or(Error::Invalid)?)
        .map_err(|_| Error::Invalid)?;
    if !stored.is_object() {
        return Err(Error::Invalid.into());
    }
    Ok(canonical_arrangement(&View::from_json(&stored, table)))
}

fn shared_json(view: &crate::SharedView, can_share: bool) -> Value {
    let audience = match &view.audience {
        Audience::OnlyMe => json!({"only_me": true}),
        Audience::Everyone => json!({"everyone": true}),
        Audience::Roles(roles) if can_share => json!({"roles": roles}),
        Audience::Roles(_) => json!({"name": ROLE_AUDIENCE_LABEL}),
    };
    json!({"id": view.id, "owned": view.owned, "name": view.name,
        "view": view.view.to_json(), "params": view.params, "audience": audience})
}

async fn page_columns(
    client: &tokio_postgres::Client,
    scope: &Scope,
    metadata: &PageMetadata,
) -> bilibi_database::Result<crate::PageColumns> {
    let mut columns = mounted_columns(client, scope, metadata).await?;
    columns.refresh_offers(client, scope).await?;
    Ok(columns)
}

async fn mounted_columns(
    client: &tokio_postgres::Client,
    scope: &Scope,
    metadata: &PageMetadata,
) -> bilibi_database::Result<crate::PageColumns> {
    let views = BOUND.get().cloned().ok_or(Error::Internal)?;
    (metadata.columns)(client, scope, views).await
}

/// The database table a page reads, after its own access checks, without
/// reading the table's offered columns.
async fn page_table(
    client: &tokio_postgres::Client,
    scope: &Scope,
    metadata: &PageMetadata,
) -> bilibi_database::Result<String> {
    let columns = mounted_columns(client, scope, metadata).await?;
    authorize_table_page(client, scope, columns.table()).await?;
    Ok(columns.table().to_owned())
}

async fn authorized_page(
    client: &dyn OperationClient,
    scope: &Scope,
    page: &str,
) -> bilibi_agent_api::Result<Option<(&'static PageMetadata, crate::PageColumns)>> {
    let metadata = metadata(page).map_err(|_| Error::Internal)?;
    authorize_table_page(client, scope, page).await?;
    if let Some(metadata) = metadata {
        bilibi_authz::authorize_proof(client, scope, metadata.capability).await?;
        let columns = page_columns(client.sql_client().await?, scope, metadata).await?;
        if columns.table() != page {
            authorize_table_page(client, scope, columns.table()).await?;
        }
        return Ok(Some((metadata, columns)));
    }
    Ok(None)
}

pub(crate) async fn page_for_reader(
    client: &dyn OperationClient,
    scope: &Scope,
    page: &str,
) -> bilibi_agent_api::Result<(&'static PageMetadata, crate::PageColumns)> {
    authorized_page(client, scope, page)
        .await?
        .ok_or_else(|| bilibi_agent_api::invalid("page", "choose a registered list page"))
}

pub(crate) fn list_path(page: &str) -> Option<&'static str> {
    let meta = metadata(page).ok()??;
    let table = crate::installed().ok()?.table(meta.page);
    table.and_then(crate::Table::list_address).or(meta.path)
}

pub(crate) async fn page_for_commit(
    tx: &tokio_postgres::Transaction<'_>,
    scope: &Scope,
    page: &str,
) -> bilibi_agent_api::Result<(&'static PageMetadata, crate::PageColumns)> {
    let metadata = metadata(page)
        .map_err(|_| Error::Internal)?
        .ok_or_else(|| bilibi_agent_api::invalid("page", "choose a registered list page"))?;
    bilibi_authz::authorize_proof(tx, scope, metadata.capability).await?;
    let columns = page_columns(tokio_postgres::GenericClient::client(tx), scope, metadata).await?;
    authorize_table_page(tx, scope, columns.table()).await?;
    Ok((metadata, columns))
}

async fn save_page(
    client: &dyn OperationClient,
    scope: &Scope,
    page: &str,
) -> bilibi_agent_api::Result<Option<(&'static PageMetadata, crate::PageColumns)>> {
    let metadata = authorized_page(client, scope, page).await?;
    if metadata.is_none() && scope.channel() != Channel::Web {
        return Err(bilibi_agent_api::invalid(
            "page",
            "choose a registered list page",
        ));
    }
    Ok(metadata)
}

enum Read {
    Pages,
    List,
    Get,
    Fields,
}
/// Every registered list page the reader holds the grant for, with the
/// shared views they may open there after the page owner checks access.
async fn readable_pages(
    client: &dyn OperationClient,
    scope: &Scope,
) -> bilibi_agent_api::Result<Value> {
    let sql = client.sql_client().await?;
    let held = bilibi_authz::effective_capabilities(sql, scope).await?;
    let installed = crate::installed().map_err(|_| Error::Internal)?;
    let mut readable = Vec::new();
    for page in pages().map_err(|_| Error::Internal)? {
        if !held.contains(page.capability)
            || installed.table(page.page).is_some_and(|table| {
                table.has_additional_capabilities()
                    && table.required_capabilities().any(|key| !held.contains(key))
            })
        {
            continue;
        }
        match page_table(sql, scope, page).await {
            Ok(table) => {
                if installed.table(&table).is_some_and(|table| {
                    table.has_additional_capabilities()
                        && table.required_capabilities().any(|key| !held.contains(key))
                }) {
                    continue;
                }
                readable.push((*page, table));
            }
            Err(Error::Forbidden | Error::NotFound) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let names: Vec<&str> = readable.iter().map(|(page, _)| page.page).collect();
    let views = bound()?;
    let shared = views.shared_for_pages(client, scope, &names).await?;
    let can_share = held.contains(SHARE_VIEWS);
    let full = if can_share {
        views.full_pages(client, scope, &names).await?
    } else {
        Default::default()
    };
    let rows: Vec<Value> = readable
        .iter()
        .map(|(page, table_name)| {
            let table = installed.table(table_name);
            let record_kinds: Vec<&str> =
                table.map_or_else(|| vec![page.page], |table| table.record_kinds().collect());
            let saved_views: Vec<_> = shared
                .iter()
                .filter(|(on, _)| on == page.page)
                .map(|(_, view)| shared_json(view, can_share))
                .collect();
            let path = page
                .path
                .or_else(|| table.and_then(crate::Table::list_address));
            json!({"page": page.page, "path": path, "label": table.map(|table| table.label()),
                   "record_kinds": record_kinds, "saved_views": saved_views,
                   "can_share": can_share, "can_save": can_share && !full.contains(page.page)})
        })
        .collect();
    Ok(json!({"pages": rows}))
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "base/grid"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            if matches!(self, Self::Pages) {
                return Ok(readable_pages(client, scope).await?.into());
            }
            let page = input["page"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(Error::Invalid)?;
            let (metadata, mut page_columns) = authorized_page(client, scope, page)
                .await?
                .ok_or(Error::NotFound)?;
            if matches!(self, Self::Fields) {
                let spec = metadata.spec.map(|spec| spec());
                let mut filters: Vec<Value> = spec.iter().flat_map(|spec| &spec.filters).map(|(key, filter)| match filter {
                    bilibi_ui::Filter::OneOf { allowed, default } => json!({"key": key, "type":"choice", "choices":allowed, "default":default}),
                    bilibi_ui::Filter::String { default, .. } => json!({"key":key, "type":"string", "default":default}),
                }).collect();
                filters.extend(metadata.extra_filters.iter().map(|(key, description)| json!({"key":key, "type":"string", "description":description})));
                if let Some(details) = metadata.details {
                    filters.extend(details(client.sql_client().await?, scope).await?);
                }
                let catalog = Catalog::for_scope(client.sql_client().await?, scope)
                    .await
                    .map_err(Error::from)?
                    .without_custom_references();
                let search = input["search"].as_str().unwrap_or_default();
                let offset = input["offset"].as_u64().unwrap_or(0).min(4096) as usize;
                let builtins = page_columns.available_builtins(&catalog);
                let mut columns: Vec<Value> = if offset == 0 {
                    builtins
                        .iter()
                        .filter(|(id, label)| bilibi_ui::matches_search(search, &[id, label]))
                        .map(|(id, label)| json!({"spec":id,"label":label,"type":"page"}))
                        .collect()
                } else {
                    Vec::new()
                };
                let exclude: Vec<&str> = builtins.iter().map(|(id, _)| id.as_str()).collect();
                let walked: Vec<Value> = catalog.table(page_columns.table()).map(|root| catalog.suggest_page(root, search, &exclude, offset, 50).into_iter().map(|column| json!({"spec":column.spec,"label":column.label,"type":format!("{:?}", column.ty).to_lowercase()})).collect()).unwrap_or_default();
                let more = walked.len() == 50;
                columns.extend(walked);
                let mut result = json!({"page":page,"columns":columns,"filters":filters,"next_offset":if more { Some(offset + 50) } else { None },"notice":"Page-owned columns appear on the first page. Walked columns are paged in groups of 50 and use your access."});
                if let Some(spec) = spec {
                    result["search_key"] = json!(spec.param_names.search);
                }
                return Ok(result.into());
            }
            let id = match self {
                Self::List => None,
                Self::Pages | Self::Fields => unreachable!(),
                Self::Get => Some(
                    input["id"]
                        .as_i64()
                        .filter(|id| *id > 0)
                        .ok_or(Error::Invalid)?,
                ),
            };
            let rows = bound()?.shared_on(client, scope, page, id).await?;
            let can_share = bilibi_authz::holds_proof(client, scope, SHARE_VIEWS).await?;
            let mut views = rows.iter().map(|row| shared_json(row, can_share));
            match self {
                Self::List => Ok(json!({"views": views.collect::<Vec<_>>()}).into()),
                Self::Get => Ok(views.next().ok_or(Error::NotFound)?.into()),
                Self::Pages | Self::Fields => unreachable!(),
            }
        })
    }
}
fn pages_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn pages_output() -> Value {
    json!({"type":"object","description":"pages: each list page you may open, with its page name (the page input of the other view operations), label, record_kinds, path when registered, saved_views visible to the caller, can_share for sharing permission and can_save for adding a view."})
}
fn list_schema() -> Value {
    json!({"type":"object","required":["page"],"properties":{"page":{"type":"string","maxLength":90}}})
}
fn fields_schema() -> Value {
    json!({"type":"object","required":["page"],"properties":{"page":{"type":"string","maxLength":90},"search":{"type":"string","maxLength":100},"offset":{"type":"integer","minimum":0,"maximum":4096}}})
}
fn get_schema() -> Value {
    json!({"type":"object","required":["page","id"],"properties":{"page":{"type":"string","maxLength":90},"id":{"type":"integer","minimum":1}}})
}

enum Write {
    Save,
    Delete,
}
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "base/grid"
    }
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::Save).then_some(bilibi_agent_api::CreatedRecord {
            kind: "grid_view",
            id_pointer: "/id",
        })
    }
    fn resolve_page(&self, input: &Value, _output: &Value) -> Option<bilibi_agent_api::ResultPage> {
        match self {
            Self::Save => input["page"]
                .as_str()
                .and_then(list_path)
                .map(bilibi_agent_api::ResultPage::fixed),
            Self::Delete => None,
        }
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let summary = match self {
                Self::Save => {
                    let audience = audience(&input["audience"])?;
                    if audience != Audience::OnlyMe {
                        bilibi_authz::authorize_proof(client, scope, SHARE_VIEWS).await?;
                    }
                    let page = input["page"].as_str().unwrap_or_default();
                    let resolved = save_page(client, scope, page).await?;
                    let table = resolved.as_ref().map_or(page, |(_, cols)| cols.table());
                    let view = view(input, table)?;
                    params(input)?;
                    let summary = if audience == Audience::OnlyMe {
                        format!(
                            "Save personal list view “{}” on {}",
                            input["name"].as_str().unwrap_or_default(),
                            page
                        )
                    } else {
                        format!(
                            "Share list view “{}” on {}",
                            input["name"].as_str().unwrap_or_default(),
                            page
                        )
                    };
                    let audience = match audience {
                        Audience::OnlyMe => AudiencePreview::only_me(),
                        Audience::Everyone => AudiencePreview::everyone(),
                        Audience::Roles(mut roles) => {
                            roles.sort_unstable();
                            roles.dedup();
                            let known = bilibi_authz::filter_staff_role_ids(
                                client.sql_client().await?,
                                scope,
                                &roles,
                            )
                            .await?;
                            if known != roles {
                                return Err(bilibi_agent_api::invalid(
                                    "audience",
                                    "choose staff roles that exist in this tenant",
                                ));
                            }
                            AudiencePreview::roles(client, scope, roles).await?
                        }
                    };
                    let columns = if let Some((_, mut page_cols)) = resolved {
                        let sql = client.sql_client().await?;
                        let catalog = Catalog::for_scope(sql, scope)
                            .await
                            .map_err(Error::from)?
                            .without_custom_references();
                        Some(
                            page_cols
                                .preview_columns(&catalog, view)
                                .into_iter()
                                .map(|(spec, label)| json!({"spec":spec,"label":label}))
                                .collect::<Vec<_>>(),
                        )
                    } else {
                        None
                    };
                    return Ok(json!({
                        "summary": summary,
                        "audience_preview": audience.review(json!(columns)),
                        "input": input,
                    })
                    .into());
                }
                Self::Delete => {
                    let row = client.query_opt("SELECT name, owner_id, personal, page FROM base_grid_shared_views WHERE tenant_id=$1 AND id=$2", &[&scope.tenant(), &input["id"].as_i64().ok_or(Error::Invalid)?]).await?.ok_or(Error::NotFound)?;
                    let personal: bool = row.get(2);
                    if row.get::<_, i64>(1) != scope.user() {
                        if personal {
                            return Err(Error::NotFound.into());
                        }
                        bilibi_authz::authorize_proof(client, scope, SHARE_VIEWS).await?;
                    }
                    authorize_table_page(client, scope, row.get(3)).await?;
                    if personal {
                        format!("Delete personal view “{}”", row.get::<_, String>(0))
                    } else {
                        format!("Delete shared view “{}”", row.get::<_, String>(0))
                    }
                }
            };
            Ok(json!({"summary": summary}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let views = bound()?;
            let output = match self {
                Self::Save => {
                    let page = input["page"].as_str().unwrap_or_default();
                    let resolved = save_page(tx.sql(), scope, page).await?;
                    let table = resolved
                        .as_ref()
                        .map_or(page, |(_, cols)| cols.table())
                        .to_owned();
                    let arrangement = view(input, &table)?;
                    let id = views
                        .save_shared_for_page(
                            tx,
                            scope,
                            page,
                            &arrangement,
                            &params(input)?,
                            input["name"].as_str().unwrap_or_default(),
                            &audience(&input["audience"])?,
                        )
                        .await?;
                    if resolved.is_none() {
                        return Ok(json!({"id": id}).into());
                    }
                    let saved = views
                        .shared_on(tx.sql(), scope, page, Some(id))
                        .await?
                        .into_iter()
                        .next()
                        .ok_or(Error::Internal)?;
                    json!({"id": id, "view": shared_json(&saved, true)})
                }
                Self::Delete => {
                    views
                        .delete_shared(tx, scope, input["id"].as_i64().ok_or(Error::Invalid)?)
                        .await?;
                    json!({"deleted": true})
                }
            };
            Ok(output.into())
        })
    }
}
fn save_schema() -> Value {
    json!({"type":"object","required":["page","view","params","name","audience"],"properties":{
        "page":{"type":"string","maxLength":90},
        "view":{"type":"string","maxLength":16384,"description":"JSON arrangement with columns (ordered strings), lenses (spec to lens), zoom (integer) and since (date or null)."}, "params":{"type":"string","maxLength":16384,"description":"JSON object of the page query keys and their decoded string values, without Grid or pagination keys."},
        "name":{"type":"string","maxLength":80}, "audience":{"type":"object","properties":{"only_me":{"type":"boolean"},"everyone":{"type":"boolean"},"roles":{"type":"array","items":{"type":"integer","minimum":1}}}}}})
}
fn delete_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":1}}})
}
fn view_output() -> Value {
    json!({"type":"object","description":"A saved view visible to the reader. The arrangement and page parameters are reapplied with the reader's own access.","properties":{
        "id":{"type":"integer"},"owned":{"type":"boolean"},"name":{"type":"string"},
        "view":{"type":"object","properties":{"columns":{"type":"array","items":{"type":"string"}},"lenses":{"type":"object"},"zoom":{"type":"integer"},"since":{"type":"string","nullable":true}}},
        "params":{"type":"object"},"audience":{"type":"object","properties":{"only_me":{"type":"boolean"},"everyone":{"type":"boolean"},"roles":{"type":"array","items":{"type":"integer"}},"name":{"type":"string"}}}}})
}
fn list_output() -> Value {
    json!({"type":"object","properties":{"views":{"type":"array","items":view_output()}}})
}
fn fields_output() -> Value {
    json!({"type":"object","description":"Page query keys and scoped Grid column suggestions; the notice explains their bounds.","properties":{
        "page":{"type":"string"},
        "columns":{"type":"array","items":{"type":"object","properties":{"spec":{"type":"string"},"label":{"type":"string"},"type":{"type":"string"}}}},
        "filters":{"type":"array","items":{"type":"object","properties":{"key":{"type":"string"},"type":{"type":"string"},"label":{"type":"string"},"field":{"type":"string"},"description":{"type":"string"},"default":{"type":"string"},"operator":{"type":"string"},"operators":{"type":"array","items":{"type":"string"}},"choices":{"type":"array","items":{"type":"string"}}}}},
        "search_key":{"type":"string"},"next_offset":{"type":"integer","nullable":true},"notice":{"type":"string"}}})
}
fn save_output() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer"},"view":view_output()}})
}
fn output() -> Value {
    json!({"type":"object"})
}
inventory::submit! { Contribution::new(DEFINITIONS, "base/grid.views", Provenance { module: "base/grid", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: "base.grid.view.pages", title: "List pages that take shared views", summary: "The list pages you may open, with their visible saved views and whether you can add a view.", keywords: &["list", "view", "page", "share"], capability: bilibi_agent_api::SIGNED_IN, input: pages_schema, output: pages_output, handler: Handler::Read(&Read::Pages), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.grid.view.list", title: "Shared list views", summary: "List the views you can open on a page.", keywords: &["list", "view", "share"], capability: bilibi_agent_api::SIGNED_IN, input: list_schema, output: list_output, handler: Handler::Read(&Read::List), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.grid.view.get", title: "Shared list view", summary: "Read a shared view you can open.", keywords: &["list", "view", "get"], capability: bilibi_agent_api::SIGNED_IN, input: get_schema, output: view_output, handler: Handler::Read(&Read::Get), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.grid.view.fields", title: "List view fields and filters", summary: "Find permitted Grid columns and the page's query filters.", keywords: &["list", "view", "fields", "filters"], capability: bilibi_agent_api::SIGNED_IN, input: fields_schema, output: fields_output, handler: Handler::Read(&Read::Fields), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.grid.view.save", title: "Save a list view", summary: "Save columns, filters and sort for yourself, everyone or staff roles. Readers retain their own access checks.", keywords: &["list", "view", "save", "share"], capability: bilibi_agent_api::SIGNED_IN, input: save_schema, output: save_output, handler: Handler::SafeWrite(&Write::Save), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.grid.view.delete", title: "Delete a saved list view", summary: "Delete your own view, or another owner’s shared view with sharing permission.", keywords: &["list", "view", "delete"], capability: bilibi_agent_api::SIGNED_IN, input: delete_schema, output, handler: Handler::SafeWrite(&Write::Delete), channels: Channels::Every, step_up: &[] },
    ], guides: &[Guide { key:"base.grid.views", title:"Shared list views", summary:"Discover list fields and filters, share a view, and read it back.", keywords:&["grid","list","view","share"], capability:SHARE_VIEWS, body:"Use base.grid.view.fields with a page key to discover the page's columns and filter keys. Search and follow next_offset for walked columns. Use base.grid.view.list and base.grid.view.get to read views you can open. Save with base.grid.view.save using a registered page key. View and params are JSON strings, and audience is everyone or role IDs. Review the named audience and columns as you see them; each recipient retains their own access, so their result can differ. The save result includes the saved view. Delete your own view with base.grid.view.delete, or another owner's if you have sharing permission." }],
}) }

/// What may be changed: every list page the reader may open, with or
/// without a shared view.
fn customisation_choices(reads: &[Value]) -> Vec<bilibi_labels::Choice> {
    let pages = reads[0]["pages"].as_array().into_iter().flatten();
    let mut choices = Vec::new();
    for page in pages {
        let (Some(name), Some(saved_views)) =
            (page["page"].as_str(), page["saved_views"].as_array())
        else {
            continue;
        };
        let shared_only: Vec<&Value> = saved_views
            .iter()
            .filter(|view| view["audience"]["only_me"] != true)
            .collect();
        let views: Vec<_> = shared_only
            .iter()
            .filter_map(|view| view["name"].as_str())
            .collect();
        let title = page["label"].as_str().unwrap_or(name);
        let address = page["path"].as_str().map(str::to_owned);
        let record_kinds: Vec<_> = page["record_kinds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|kind| kind.as_str().map(str::to_owned))
            .collect();
        choices.push(bilibi_labels::Choice {
            subject: name.to_owned(),
            keywords: "save add create share shared list view views columns column filter sort layout arrange",
            title: format!("{title}: shared list views"),
            page: address.clone(),
            record_kinds: record_kinds.clone(),
            value: Some(json!(views)),
            default: Some(json!([])),
            source: Some(
                if views.is_empty() {
                    "default"
                } else {
                    "tenant"
                }
                .into(),
            ),
            customised: !views.is_empty(),
            input: json!({"page": name}),
            verify_input: json!({"page": name}),
            writes: Some(if page["can_save"] == true {
                vec!["base.grid.view.save"]
            } else {
                Vec::new()
            }),
            ..Default::default()
        });
        choices.extend(shared_only.into_iter().filter_map(|view| {
            let id = view["id"].as_i64()?;
            let can_delete = view["owned"].as_bool()? || page["can_share"].as_bool()?;
            Some(bilibi_labels::Choice {
                subject: format!("{name}:{id}"),
                keywords: if can_delete {
                    "delete remove shared list view views"
                } else {
                    "shared list view views"
                },
                title: format!("{title}: {}", view["name"].as_str()?),
                page: address.clone(),
                record_kinds: record_kinds.clone(),
                value: Some(view.clone()),
                source: Some("tenant".into()),
                customised: true,
                input: json!({"id": id}),
                verify_input: json!({"page": name}),
                writes: Some(if can_delete {
                    vec!["base.grid.view.delete"]
                } else {
                    Vec::new()
                }),
                ..Default::default()
            })
        }));
    }
    choices
}

fn customisation_rows(read: &Value) -> Vec<bilibi_labels::CustomisationRow> {
    read["pages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|page| {
            page["saved_views"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|view| {
                    if view["audience"]["only_me"] == true {
                        return None;
                    }
                    if view["owned"] != true && page["can_share"] != true {
                        return None;
                    }
                    let id = view["id"].as_i64()?;
                    Some(bilibi_labels::CustomisationRow {
                        description: format!(
                            "{} · {}",
                            page["label"].as_str().or_else(|| page["page"].as_str())?,
                            view["name"].as_str()?
                        ),
                        audit_kind: crate::shared_views::KIND,
                        audit_id: id,
                        revision: 1,
                        input: json!({"id":id}),
                    })
                })
        })
        .collect()
}

inventory::submit! {
    Contribution::new(bilibi_agent_api::page::PAGE_BINDINGS, "base.grid.view.delete.customisations",
        Provenance { module: "base/grid", source: file!(), line: line!() },
        &bilibi_agent_api::page::PageBinding { service: "base/labels.customisations",
            event: "customisation.shared_view", contract: "base.grid.view.delete" })
}

inventory::submit! { Contribution::new(bilibi_labels::SECTIONS, "base/grid.customisations", Provenance { module: "base/grid", source: file!(), line: line!() }, &bilibi_labels::CustomisationSection {
    title: "Shared list views",
    personal: false,
    audit_kinds: &[bilibi_labels::AuditKind::every(crate::shared_views::KIND, &["page", "name"])],
    undo: Some(bilibi_labels::Undo {
        read: "base.grid.view.pages", read_input: pages_input, action: Some(bilibi_labels::UndoAction { operation: "base.grid.view.delete",
        event: "customisation.shared_view", label: "Remove view",
        detail: "The people it was shared with lose the saved view." }), rows: customisation_rows,
    }),
    changes: Some(bilibi_labels::Changes {
        purpose: "Save a list's columns, filters and sort as a named view for everyone in this tenant or for chosen roles.",
        limits: "Up to 100 shared views on a list, each with a name of at most 80 characters, for everyone or 1 to 50 roles. A view never widens what a reader may see: their own grants and field restrictions still apply.",
        guide: "base.grid.views",
        reads: &[bilibi_labels::Read { operation: "base.grid.view.pages", input: pages_input }],
        choices: customisation_choices,
        change: &["base.grid.view.save"],
        preview: None,
        verify: "base.grid.view.list",
        restore: Some("base.grid.view.delete"),
    }),
}) }
fn pages_input() -> Value {
    json!({})
}

fn project_receipt<'a>(
    client: &'a dyn OperationClient,
    scope: &'a Scope,
    change: &'a mut Value,
    _: &'a Value,
) -> bilibi_labels::ReceiptFuture<'a> {
    Box::pin(async move {
        let side = if change["after"].is_null() {
            &change["before"]
        } else {
            &change["after"]
        };
        let Some(page) = side["page"].as_str() else {
            return Ok(false);
        };
        match authorized_page(client, scope, page).await {
            Ok(Some(_)) => {}
            Ok(None)
            | Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden),
            ) => return Ok(false),
            Err(error) => return Err(error),
        }
        let Some(id) = change["id"].as_str().and_then(|id| id.parse().ok()) else {
            return Ok(false);
        };
        let current = bound()?.shared_on(client, scope, page, Some(id)).await?;
        if let Some(view) = current.first() {
            let mut effective = shared_json(view, true);
            effective["page"] = json!(page);
            change["effective"] = effective;
            change["changed_since"] = json!(false);
            return Ok(true);
        }

        let owner = side["owner_id"].as_i64().or_else(|| {
            (change["actor_type"] == "user" && change["after"].is_object())
                .then(|| change["actor_id"].as_i64())
                .flatten()
        });
        let roles: Vec<i64> = serde_json::from_value(side["roles"].clone()).unwrap_or_default();
        let allowed = if side["personal"] == true {
            owner == Some(scope.user())
        } else {
            owner == Some(scope.user())
                || side["shared_with_everyone"] == true
                || crate::shared_views::has_audience_role(client, scope, &roles).await?
        };
        if !allowed {
            return Ok(false);
        }
        change["effective"] = Value::Null;
        change["changed_since"] = json!(change["after"].is_object());
        Ok(true)
    })
}

inventory::submit! {
    Contribution::new(bilibi_labels::RECEIPT_SOURCES, "base/grid.shared_view_receipts",
        Provenance { module: "base/grid", source: file!(), line: line!() },
        &bilibi_labels::ReceiptSource { kind: crate::shared_views::KIND, capability: SHARE_VIEWS, subject_filter: None,
            undo: None, read: None, project: project_receipt })
}
