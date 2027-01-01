//! Supporting operation contracts for `core/knowledge`: categories, Markdown
//! templates, workspace languages, article translations, and usefulness votes.
use crate::{
    categories::CategoryInput,
    operations::{map_err, owner, run_read},
    operations_schemas::{optional_revision_id, parse_id_version, revision_json},
    readers::ReadersChange,
    templates::TemplateInput,
    APPROVE, AUTHOR, MANAGE, MODULE, VIEW,
};
use bilibi_agent_api::{
    invalid, Channels, Definitions, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

enum AdminRead {
    Rating,
    CategoryList,
    TemplateList,
    TemplateGet,
    LanguageList,
    LocalizationList,
}

impl ReadHandler for AdminRead {
    fn owner(&self) -> &'static str {
        MODULE
    }

    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match self {
                Self::Rating => {
                    let article_id = req_pos_int(input, "article_id")?;
                    run_read(client, |sql| async move {
                        let summary = owner()?
                            .rating_on(sql, scope, article_id)
                            .await
                            .map_err(|e| map_err(e, "article_id"))?;
                        Ok(json!(summary))
                    })
                    .await
                }
                Self::CategoryList => {
                    let audience = input["audience"].as_str().unwrap_or("internal").to_owned();
                    run_read(client, |sql| async move {
                        let knowledge = owner()?;
                        // Managers also see the categories they may not read,
                        // and who may, so that they can change it.
                        if audience == "internal" {
                            match knowledge.managed_categories(sql, scope).await {
                                Ok(all) => return Ok(json!({"categories": all})),
                                Err(Error::Forbidden) => {}
                                Err(error) => return Err(map_err(error, "audience")),
                            }
                        }
                        let fresh = knowledge.fresh(sql, scope, VIEW).await?;
                        let cats = crate::categories::categories_on(sql, &fresh, &audience)
                            .await
                            .map_err(|e| map_err(e, "audience"))?;
                        Ok(json!({"categories": cats}))
                    })
                    .await
                }
                Self::TemplateList => {
                    run_read(client, |sql| async move {
                        let items = owner()?
                            .templates_on(sql, scope)
                            .await
                            .map_err(|e| map_err(e, "templates"))?;
                        Ok(json!({"templates": items}))
                    })
                    .await
                }
                Self::TemplateGet => {
                    let id = req_pos_int(input, "template_id")?;
                    run_read(client, |sql| async move {
                        let item = owner()?
                            .template_on(sql, scope, id)
                            .await
                            .map_err(|e| map_err(e, "template_id"))?;
                        Ok(json!(item))
                    })
                    .await
                }
                Self::LanguageList => {
                    run_read(client, |sql| async move {
                        let items = owner()?
                            .languages_on(sql, scope)
                            .await
                            .map_err(|e| map_err(e, "languages"))?;
                        Ok(json!({"languages": items}))
                    })
                    .await
                }
                Self::LocalizationList => {
                    let article_id = req_pos_int(input, "article_id")?;
                    run_read(client, |sql| async move {
                        let items = owner()?
                            .localizations_on(sql, scope, article_id)
                            .await
                            .map_err(|e| map_err(e, "article_id"))?;
                        Ok(json!(items))
                    })
                    .await
                }
            }
        })
    }
}

enum AdminWrite {
    Rate,
    Localize,
    MarkCurrent,
    CategorySave,
    CategoryMove,
    CategoryDelete,
    TemplateSave,
    TemplateDelete,
    LanguageSave,
    LanguageRemove,
}

impl WriteHandler for AdminWrite {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn requires_work_company(&self) -> bool {
        false
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => self.preview_sql(tx, scope, input).await,
                None => {
                    self.preview_sql(client.sql_client().await?, scope, input)
                        .await
                }
            }
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match self {
                Self::Rate => {
                    let article_id = req_pos_int(input, "article_id")?;
                    let useful = input.get("useful").and_then(Value::as_bool);
                    let out = owner()?
                        .rate(tx, scope, article_id, optional_revision_id(input)?, useful)
                        .await
                        .map_err(|e| map_err(e, "article_id"))?;
                    Ok(json!(out).into())
                }
                Self::Localize => {
                    let article_id = req_pos_int(input, "article_id")?;
                    let language = req_str(input, "language")?;
                    let title = input["title"].as_str();
                    let body = input["body_markdown"].as_str();
                    let rev = owner()?
                        .localize(tx, scope, article_id, language, title, body)
                        .await
                        .map_err(|e| map_err(e, "language"))?;
                    Ok(revision_json(&rev).into())
                }
                Self::MarkCurrent => {
                    let article_id = req_pos_int(input, "article_id")?;
                    let rev = owner()?
                        .mark_current(
                            tx,
                            scope,
                            article_id,
                            req_pos_int(input, "revision_id")?,
                            req_pos_int(input, "version")?,
                            (
                                req_pos_int(input, "translation_revision_id")?,
                                req_pos_int(input, "translation_version")?,
                            ),
                        )
                        .await
                        .map_err(|e| map_err(e, "article_id"))?;
                    Ok(revision_json(&rev).into())
                }
                Self::CategorySave => {
                    let parsed = category_input(tx.sql(), scope, input).await?;
                    let cat = owner()?
                        .save_category(tx, scope, &parsed)
                        .await
                        .map_err(|e| map_err(e, "name"))?;
                    Ok(json!(cat).into())
                }
                Self::CategoryMove => {
                    let (id, version) = parse_id_version(input, "category_id")?;
                    let (parent_id, pos) = place(tx.sql(), scope, input, Some(id)).await?;
                    let cat = owner()?
                        .move_category(tx, scope, id, version, parent_id, pos)
                        .await
                        .map_err(|e| map_err(e, "category_id"))?;
                    Ok(json!(cat).into())
                }
                Self::CategoryDelete => {
                    let (id, version) = parse_id_version(input, "category_id")?;
                    owner()?
                        .delete_category(tx, scope, id, version)
                        .await
                        .map_err(|e| map_err(e, "category_id"))?;
                    Ok(json!({"deleted_category_id": id}).into())
                }
                Self::TemplateSave => {
                    let parsed = parse_template_input(input)?;
                    let tpl = owner()?
                        .save_template(tx, scope, &parsed)
                        .await
                        .map_err(|e| map_err(e, "name"))?;
                    Ok(json!(tpl).into())
                }
                Self::TemplateDelete => {
                    let (id, version) = parse_id_version(input, "template_id")?;
                    owner()?
                        .delete_template(tx, scope, id, version)
                        .await
                        .map_err(|e| map_err(e, "template_id"))?;
                    Ok(json!({"deleted_template_id": id}).into())
                }
                Self::LanguageSave => {
                    let code = req_str(input, "code")?;
                    let name = input
                        .get("name")
                        .map(|_| req_str(input, "name"))
                        .transpose()?;
                    let is_base = input["is_base"].as_bool().unwrap_or(false);
                    let lang = owner()?
                        .save_language(tx, scope, code, name, is_base)
                        .await
                        .map_err(|e| map_err(e, "code"))?;
                    Ok(json!(lang).into())
                }
                Self::LanguageRemove => {
                    let code = req_str(input, "code")?;
                    owner()?
                        .remove_language(tx, scope, code, expected_language_id(input)?)
                        .await
                        .map_err(|e| map_err(e, "code"))?;
                    Ok(json!({"removed_code": code}).into())
                }
            }
        })
    }
}

impl AdminWrite {
    async fn preview_sql<C: GenericClient + Sync>(
        &self,
        sql: &C,
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let out = match self {
            Self::Rate => {
                let article_id = req_pos_int(input, "article_id")?;
                let useful = input.get("useful").and_then(Value::as_bool);
                owner()?
                    .preview_rate(sql, scope, article_id, optional_revision_id(input)?, useful)
                    .await
                    .map_err(|e| map_err(e, "article_id"))?
            }
            Self::Localize => {
                let article_id = req_pos_int(input, "article_id")?;
                let language = req_str(input, "language")?;
                owner()?
                    .preview_localize(sql, scope, article_id, language, input["title"].as_str())
                    .await
                    .map_err(|e| map_err(e, "language"))?
            }
            Self::MarkCurrent => {
                let article_id = req_pos_int(input, "article_id")?;
                let (parent_id, old_num, latest_num) = owner()?
                    .preview_mark_current(
                        sql,
                        scope,
                        article_id,
                        req_pos_int(input, "revision_id")?,
                        req_pos_int(input, "version")?,
                        (
                            req_pos_int(input, "translation_revision_id")?,
                            req_pos_int(input, "translation_version")?,
                        ),
                    )
                    .await
                    .map_err(|e| map_err(e, "article_id"))?;
                json!({
                    "article_id": article_id,
                    "source_article_id": parent_id,
                    "previous_source_number": old_num,
                    "current_source_number": latest_num,
                })
            }
            Self::CategorySave => {
                let parsed = category_input(sql, scope, input).await?;
                owner()?
                    .preview_save_category(sql, scope, &parsed)
                    .await
                    .map_err(|e| map_err(e, "name"))?
            }
            Self::CategoryMove => {
                let (id, version) = parse_id_version(input, "category_id")?;
                let (parent_id, pos) = place(sql, scope, input, Some(id)).await?;
                owner()?
                    .preview_move_category(sql, scope, id, version, parent_id, pos)
                    .await
                    .map_err(|e| map_err(e, "category_id"))?
            }
            Self::CategoryDelete => {
                let (id, version) = parse_id_version(input, "category_id")?;
                owner()?
                    .preview_delete_category(sql, scope, id, version)
                    .await
                    .map_err(|e| map_err(e, "category_id"))?
            }
            Self::TemplateSave => {
                let parsed = parse_template_input(input)?;
                owner()?
                    .preview_save_template(sql, scope, &parsed)
                    .await
                    .map_err(|e| map_err(e, "name"))?
            }
            Self::TemplateDelete => {
                let (id, version) = parse_id_version(input, "template_id")?;
                let found = owner()?
                    .preview_delete_template(sql, scope, id, version)
                    .await
                    .map_err(|e| map_err(e, "template_id"))?;
                json!(found)
            }
            Self::LanguageSave => {
                let code = req_str(input, "code")?;
                let name = input
                    .get("name")
                    .map(|_| req_str(input, "name"))
                    .transpose()?;
                let is_base = input["is_base"].as_bool().unwrap_or(false);
                owner()?
                    .preview_save_language(sql, scope, code, name, is_base)
                    .await
                    .map_err(|e| map_err(e, "code"))?
            }
            Self::LanguageRemove => {
                let code = req_str(input, "code")?;
                let found = owner()?
                    .preview_remove_language(sql, scope, code, expected_language_id(input)?)
                    .await
                    .map_err(|e| map_err(e, "code"))?;
                json!(found)
            }
        };
        Ok(out.into())
    }
}

fn req_pos_int(input: &Value, key: &str) -> bilibi_agent_api::Result<i64> {
    input[key]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid(key, "must be a positive whole number"))
}

fn req_str<'a>(input: &'a Value, key: &str) -> bilibi_agent_api::Result<&'a str> {
    input[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid(key, "is required"))
}

/// Parent and position. Left out they stay as they are, because a category that
/// leaves its parent unnoticed also leaves the limit above it.
async fn place<C: GenericClient + Sync>(
    sql: &C,
    scope: &Scope,
    input: &Value,
    id: Option<i64>,
) -> bilibi_agent_api::Result<(Option<i64>, i32)> {
    let position = input["position"].as_i64();
    let now = match id {
        Some(id) if input.get("parent_id").is_none() || position.is_none() => owner()?
            .category_place(sql, scope, id)
            .await
            .map_err(|e| map_err(e, "category_id"))?,
        _ => (None, 0),
    };
    Ok((
        match input.get("parent_id") {
            Some(parent) => parent.as_i64(),
            None => now.0,
        },
        position.map_or(now.1, |p| i32::try_from(p).unwrap_or(0)),
    ))
}

async fn category_input<C: GenericClient + Sync>(
    sql: &C,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<CategoryInput> {
    let name = req_str(input, "name")?.to_owned();
    let id = input["category_id"].as_i64();
    let (parent_id, position) = place(sql, scope, input, id).await?;
    Ok(CategoryInput {
        id,
        version: input["version"].as_i64(),
        parent_id,
        name,
        position,
        readers: parse_readers(input.get("readers"))?,
    })
}

/// Left out keeps who can read as it is, `null` opens the category to all staff.
fn parse_readers(readers: Option<&Value>) -> bilibi_agent_api::Result<ReadersChange> {
    let Some(readers) = readers else {
        return Ok(ReadersChange::Keep);
    };
    if readers.is_null() {
        return Ok(ReadersChange::AllStaff);
    }
    let ids = |key: &str| -> bilibi_agent_api::Result<Vec<i64>> {
        readers[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|id| {
                id.as_i64()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| invalid("readers", "must name companies and roles by their IDs"))
            })
            .collect()
    };
    Ok(ReadersChange::Only {
        companies: ids("companies")?,
        roles: ids("roles")?,
    })
}

fn parse_template_input(input: &Value) -> bilibi_agent_api::Result<TemplateInput> {
    let name = req_str(input, "name")?.to_owned();
    let body_markdown = req_str(input, "body_markdown")?.to_owned();
    Ok(TemplateInput {
        id: input["template_id"].as_i64(),
        version: input["version"].as_i64(),
        name,
        body_markdown,
    })
}

fn obj_out() -> Value {
    json!({"type": "object"})
}
fn article_id_in() -> Value {
    json!({"type": "object", "required": ["article_id"], "properties": {"article_id": {"type": "integer"}}})
}
fn mark_current_in() -> Value {
    json!({"type": "object", "required": ["article_id", "revision_id", "version","translation_revision_id","translation_version"], "properties": {"article_id": {"type": "integer"}, "translation_revision_id":{"type":"integer"}, "translation_version":{"type":"integer"}, "revision_id": {"type": "integer", "description": "Published source revision reviewed by the approver"}, "version": {"type": "integer", "description": "Version of that source revision"}}})
}
fn rate_in() -> Value {
    json!({"type": "object", "required": ["article_id"], "properties": {"article_id": {"type": "integer"}, "revision_id": {"type": "integer"}, "useful": {"type": "boolean", "nullable": true}}})
}
fn localize_in() -> Value {
    json!({
        "type": "object",
        "required": ["article_id", "language"],
        "properties": {
            "article_id": {"type": "integer"},
            "language": {"type": "string"},
            "title": {"type": "string", "maxLength": 255},
            "body_markdown": {"type": "string", "maxLength": 32000}
        }
    })
}
fn category_list_in() -> Value {
    json!({"type": "object", "properties": {"audience": {"type": "string", "enum": ["internal", "partner", "external"], "default": "internal"}}})
}
fn category_save_in() -> Value {
    json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "category_id": {"type": "integer"},
            "version": {"type": "integer"},
            "parent_id": {"type": "integer", "nullable": true, "description": "The category above. Null is top level. Left out, an existing category stays where it is."},
            "name": {"type": "string", "maxLength": 120},
            "position": {"type": "integer"},
            "readers": {
                "type": "object",
                "nullable": true,
                "description": "Who can read the articles: staff who work in one of these companies or hold one of these roles. Null is all staff. Left out, it stays as it is. Categories below follow it.",
                "properties": {
                    "companies": {"type": "array", "items": {"type": "integer"}, "description": "Company IDs from core.company.list"},
                    "roles": {"type": "array", "items": {"type": "integer"}, "description": "Role IDs from base.authz_agent.role.list"}
                }
            }
        }
    })
}
fn category_move_in() -> Value {
    json!({
        "type": "object",
        "required": ["category_id", "version"],
        "properties": {
            "category_id": {"type": "integer"},
            "version": {"type": "integer"},
            "parent_id": {"type": "integer", "nullable": true, "description": "The category above. Null is top level. Left out, an existing category stays where it is."},
            "position": {"type": "integer"}
        }
    })
}
fn category_del_in() -> Value {
    json!({"type": "object", "required": ["category_id", "version"], "properties": {"category_id": {"type": "integer"}, "version": {"type": "integer"}}})
}
fn empty_in() -> Value {
    json!({"type": "object", "properties": {}})
}
fn template_get_in() -> Value {
    json!({"type": "object", "required": ["template_id"], "properties": {"template_id": {"type": "integer"}}})
}
fn template_save_in() -> Value {
    json!({
        "type": "object",
        "required": ["name", "body_markdown"],
        "properties": {
            "template_id": {"type": "integer"},
            "version": {"type": "integer"},
            "name": {"type": "string", "maxLength": 120},
            "body_markdown": {"type": "string", "maxLength": 32000}
        }
    })
}
fn template_del_in() -> Value {
    json!({"type": "object", "required": ["template_id", "version"], "properties": {"template_id": {"type": "integer"}, "version": {"type": "integer"}}})
}
fn lang_save_in() -> Value {
    json!({
        "type": "object",
        "required": ["code"],
        "properties": {
            "code": {"type": "string"},
            "name": {"type": "string", "maxLength": 60, "description": "Display name. Omit with is_base true to make an existing language the default and keep its name."},
            "is_base": {"type": "boolean", "default": false}
        }
    })
}
fn expected_language_id(input: &Value) -> bilibi_agent_api::Result<Option<i64>> {
    input
        .get("language_id")
        .map(|_| req_pos_int(input, "language_id"))
        .transpose()
}

fn lang_rem_in() -> Value {
    json!({
        "type": "object",
        "required": ["code"],
        "properties": {
            "code": {"type": "string"},
            "language_id": {"type": "integer", "minimum": 1, "description": "ID of the language row to remove if the code still identifies that row."}
        }
    })
}

const KW: &[&str] = &[
    "knowledge",
    "category",
    "template",
    "language",
    "translation",
    "rating",
];

static AR_RATING: AdminRead = AdminRead::Rating;
static AR_CAT_LIST: AdminRead = AdminRead::CategoryList;
static AR_TPL_LIST: AdminRead = AdminRead::TemplateList;
static AR_TPL_GET: AdminRead = AdminRead::TemplateGet;
static AR_LANG_LIST: AdminRead = AdminRead::LanguageList;
static AR_LOC_LIST: AdminRead = AdminRead::LocalizationList;

static AW_RATE: AdminWrite = AdminWrite::Rate;
static AW_LOCALIZE: AdminWrite = AdminWrite::Localize;
static AW_MARK_CUR: AdminWrite = AdminWrite::MarkCurrent;
static AW_CAT_SAVE: AdminWrite = AdminWrite::CategorySave;
static AW_CAT_MOVE: AdminWrite = AdminWrite::CategoryMove;
static AW_CAT_DEL: AdminWrite = AdminWrite::CategoryDelete;
static AW_TPL_SAVE: AdminWrite = AdminWrite::TemplateSave;
static AW_TPL_DEL: AdminWrite = AdminWrite::TemplateDelete;
static AW_LANG_SAVE: AdminWrite = AdminWrite::LanguageSave;
static AW_LANG_REM: AdminWrite = AdminWrite::LanguageRemove;

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/knowledge.admin_operations",
        Provenance { module: MODULE, source: file!(), line: line!() },
        &Definitions {
            operations: &[
                Operation { key: "core.knowledge.article.rating", title: "Read article usefulness counts", summary: "Read helpful votes, unhelpful votes, views and your own vote for an article.", keywords: KW, capability: VIEW, input: article_id_in, output: obj_out, handler: Handler::Read(&AR_RATING), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.rate", title: "Vote on article usefulness", summary: "Record or clear whether a published knowledge article answered your question.", keywords: KW, capability: VIEW, input: rate_in, output: obj_out, handler: Handler::SafeWrite(&AW_RATE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.localize", title: "Translate a knowledge article", summary: "Create a draft translation of an article in another language.", keywords: KW, capability: AUTHOR, input: localize_in, output: obj_out, handler: Handler::SafeWrite(&AW_LOCALIZE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.localization.list", title: "List article translations", summary: "List every translation of a knowledge article and whether each matches the latest source revision.", keywords: KW, capability: VIEW, input: article_id_in, output: obj_out, handler: Handler::Read(&AR_LOC_LIST), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.localization.mark_current", title: "Mark a translation up to date", summary: "Confirm that an article translation matches the latest revision of its source article.", keywords: KW, capability: APPROVE, input: mark_current_in, output: obj_out, handler: Handler::SafeWrite(&AW_MARK_CUR), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.category.list", title: "List knowledge categories", summary: "List article categories with their published article counts. Knowledge managers also see which companies and roles can read each one.", keywords: KW, capability: VIEW, input: category_list_in, output: obj_out, handler: Handler::Read(&AR_CAT_LIST), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.category.save", title: "Save a knowledge category", summary: "Create or rename a knowledge article category, or choose which companies and roles can read its articles.", keywords: KW, capability: MANAGE, input: category_save_in, output: obj_out, handler: Handler::SafeWrite(&AW_CAT_SAVE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.category.move", title: "Move a knowledge category", summary: "Change the parent category or display order of a knowledge category.", keywords: KW, capability: MANAGE, input: category_move_in, output: obj_out, handler: Handler::SafeWrite(&AW_CAT_MOVE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.category.delete", title: "Delete a knowledge category", summary: "Remove a knowledge category while keeping its articles and child categories. The preview counts articles that open to all staff.", keywords: KW, capability: MANAGE, input: category_del_in, output: obj_out, handler: Handler::SafeWrite(&AW_CAT_DEL), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.template.list", title: "List knowledge templates", summary: "List reusable Markdown templates for new knowledge articles.", keywords: KW, capability: VIEW, input: empty_in, output: obj_out, handler: Handler::Read(&AR_TPL_LIST), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.template.get", title: "Read a knowledge template", summary: "Read one knowledge article template and its Markdown body.", keywords: KW, capability: VIEW, input: template_get_in, output: obj_out, handler: Handler::Read(&AR_TPL_GET), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.template.save", title: "Save a knowledge template", summary: "Create or update a reusable Markdown template for knowledge articles.", keywords: KW, capability: MANAGE, input: template_save_in, output: obj_out, handler: Handler::SafeWrite(&AW_TPL_SAVE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.template.delete", title: "Delete a knowledge template", summary: "Remove a knowledge article template using its stored version.", keywords: KW, capability: MANAGE, input: template_del_in, output: obj_out, handler: Handler::SafeWrite(&AW_TPL_DEL), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.language.list", title: "List knowledge languages", summary: "List configured article languages and which language is the workspace default.", keywords: KW, capability: VIEW, input: empty_in, output: obj_out, handler: Handler::Read(&AR_LANG_LIST), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.language.save", title: "Save a knowledge language", summary: "Add or update an article language and optionally make it the workspace default.", keywords: KW, capability: MANAGE, input: lang_save_in, output: obj_out, handler: Handler::SafeWrite(&AW_LANG_SAVE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.language.remove", title: "Remove a knowledge language", summary: "Remove a non-default language from the knowledge language list.", keywords: KW, capability: MANAGE, input: lang_rem_in, output: obj_out, handler: Handler::SafeWrite(&AW_LANG_REM), channels: Channels::Every, step_up: &[] },
            ],
            guides: &[],
        },
    )
}
