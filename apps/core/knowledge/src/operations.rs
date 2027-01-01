//! Core AI-first operation contracts for `core/knowledge`: passage Q&A (`ask`,
//! `customer.ask`), citation verification, article discovery/read/authoring,
//! inline file reading, related-record linking, and unanswered-question gaps.
use crate::{
    ask::{AskQuery, CustomerAskQuery},
    citations::{Citation, CitedStatus},
    gaps::GapQuery,
    operations_schemas::{
        answer_json, article_id_schema, ask_schema, citations_schema, create_schema,
        customer_ask_schema, delete_schema, file_read_output, file_read_schema, gap_dismiss_schema,
        gap_list_schema, gap_record_schema, get_schema, link_schema, list_output, obj_output,
        parse_gap_input, parse_id_version, parse_link_input, parse_search, parse_string_list,
        parse_transition, parse_unlink_input, required_revision_id, revision_json, save_schema,
        search_schema, transition_schema, unlink_schema,
    },
    operations_write::{CREATE_ARTICLE, SAVE_ARTICLE},
    Knowledge, AUTHOR, CUSTOMER_ASK, DEFAULT_PASSAGES, MANAGE, MAX_CITED, MAX_FLOOR, MAX_PASSAGES,
    MIN_FLOOR, MODULE, VIEW,
};
use bilibi_agent_api::{
    invalid, Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tokio_postgres::GenericClient;

static OWNER: OnceLock<Arc<Knowledge>> = OnceLock::new();

pub(crate) fn bind(owner: Arc<Knowledge>) -> bilibi_module_registry::Result<()> {
    OWNER.set(owner).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate knowledge operations binding".into(),
        )
    })
}

pub(crate) fn owner() -> bilibi_agent_api::Result<&'static Knowledge> {
    OWNER.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}

pub(crate) fn map_err(err: Error, default_field: &str) -> bilibi_agent_api::Error {
    match err {
        Error::NotFound => bilibi_agent_api::Error::NotFound,
        Error::Forbidden | Error::Unauthorized => bilibi_agent_api::Error::Forbidden,
        err if err.is_conflict() => match err.current_revision().cloned() {
            Some(rev) => bilibi_agent_api::record_changed(rev),
            None => bilibi_agent_api::Error::Backend(err),
        },
        Error::Refused(msg) => invalid(default_field, msg),
        Error::Invalid => invalid(default_field, "invalid value"),
        other => bilibi_agent_api::Error::Backend(other),
    }
}

pub(crate) async fn run_read<'a, F, Fut>(
    client: &'a dyn OperationClient,
    f: F,
) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output>
where
    F: FnOnce(&'a tokio_postgres::Client) -> Fut,
    Fut: std::future::Future<Output = bilibi_agent_api::Result<Value>>,
{
    let sql = client.sql_client().await?;
    Ok(f(sql).await?.into())
}

struct FileReadOp;

impl ReadHandler for FileReadOp {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let revision_id = input["revision_id"]
                .as_i64()
                .filter(|n| *n > 0)
                .ok_or_else(|| invalid("revision_id", "must be a positive whole number"))?;
            let public_id = input["public_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid("public_id", "is required"))?;
            let out = owner()?
                .read_file(db, scope, revision_id, public_id)
                .await?;
            Ok(out.into())
        })
    }
}

enum ReadOp {
    Ask,
    CustomerAsk,
    CheckCitations,
    ArticleList,
    ArticleGet,
    ArticleRevisions,
    ArticleSearch,
    ArticleLinks,
    Discover,
    GapList,
}

impl ReadHandler for ReadOp {
    fn owner(&self) -> &'static str {
        MODULE
    }

    fn requires_transaction(&self) -> bool {
        matches!(self, Self::ArticleGet | Self::ArticleLinks)
    }

    fn isolation(&self) -> tokio_postgres::IsolationLevel {
        if matches!(self, Self::ArticleGet | Self::ArticleLinks) {
            tokio_postgres::IsolationLevel::RepeatableRead
        } else {
            tokio_postgres::IsolationLevel::ReadCommitted
        }
    }

    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match self {
                Self::Ask => {
                    let text = input["text"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| invalid("text", "is required"))?
                        .to_owned();
                    let limit = input["limit"]
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok())
                        .unwrap_or(DEFAULT_PASSAGES)
                        .clamp(1, MAX_PASSAGES);
                    let floor = parse_floor(input)?;
                    let q = AskQuery {
                        text,
                        audience: input["audience"].as_str().unwrap_or("internal").to_owned(),
                        for_support: input.get("for_support").and_then(Value::as_bool),
                        language: input["language"].as_str().map(str::to_owned),
                        fallback: input["fallback"].as_bool().unwrap_or(false),
                        category_id: input["category_id"].as_i64(),
                        limit,
                        floor,
                    };
                    run_read(client, |sql| async move {
                        let ans = owner()?
                            .ask_on(sql, scope, &q)
                            .await
                            .map_err(|e| map_err(e, "text"))?;
                        Ok(answer_json(ans, false))
                    })
                    .await
                }
                Self::CustomerAsk => {
                    let text = input["text"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| invalid("text", "is required"))?
                        .to_owned();
                    let limit = input["limit"]
                        .as_u64()
                        .and_then(|v| usize::try_from(v).ok())
                        .unwrap_or(DEFAULT_PASSAGES)
                        .clamp(1, MAX_PASSAGES);
                    let floor = parse_floor(input)?;
                    let q = CustomerAskQuery {
                        text,
                        language: input["language"].as_str().map(str::to_owned),
                        fallback: input["fallback"].as_bool().unwrap_or(false),
                        category_id: input["category_id"].as_i64(),
                        limit,
                        floor,
                    };
                    run_read(client, |sql| async move {
                        let ans = owner()?
                            .ask_customer_on(sql, scope, &q)
                            .await
                            .map_err(|e| map_err(e, "text"))?;
                        Ok(answer_json(ans, true))
                    })
                    .await
                }
                Self::CheckCitations => {
                    let raw = input["citations"]
                        .as_array()
                        .ok_or_else(|| invalid("citations", "must be a list of citation keys"))?;
                    if raw.is_empty() || raw.len() > MAX_CITED {
                        return Err(invalid(
                            "citations",
                            format!("supply between 1 and {MAX_CITED} citation keys"),
                        ));
                    }
                    let mut parsed = Vec::with_capacity(raw.len());
                    for (idx, item) in raw.iter().enumerate() {
                        let key = item.as_str().ok_or_else(|| {
                            invalid(&format!("citations.{idx}"), "must be a citation key string")
                        })?;
                        let c = Citation::from_key(key).ok_or_else(|| {
                            invalid(
                                &format!("citations.{idx}"),
                                "must look like knowledge:<article>@<revision>#<slug>",
                            )
                        })?;
                        parsed.push(c);
                    }
                    let audience = input["audience"].as_str().unwrap_or("internal").to_owned();
                    run_read(client, |sql| async move {
                        let checked = owner()?
                            .check_citations_on(sql, scope, &parsed, &audience)
                            .await
                            .map_err(|e| map_err(e, "citations"))?;
                        let items: Vec<Value> = checked
                            .into_iter()
                            .map(|c| {
                                let superseded_by = match c.status {
                                    CitedStatus::Superseded { number } => Some(number),
                                    _ => None,
                                };
                                json!({
                                    "citation_key": c.citation.key(),
                                    "url": c.citation.url(),
                                    "status": c.status.code(),
                                    "superseded_by_number": superseded_by,
                                    "verified_at": c.verified_at,
                                    "text": c.text,
                                })
                            })
                            .collect();
                        Ok(json!({"citations": items}))
                    })
                    .await
                }
                Self::ArticleList | Self::ArticleSearch => {
                    let q = parse_search(input);
                    run_read(client, |sql| async move {
                        let found = owner()?
                            .discover_on(sql, scope, &q)
                            .await
                            .map_err(|e| map_err(e, "text"))?;
                        let list: Vec<Value> = found.rows.iter().map(revision_json).collect();
                        Ok(json!(list))
                    })
                    .await
                }
                Self::Discover => {
                    let q = parse_search(input);
                    run_read(client, |sql| async move {
                        let found = owner()?
                            .discover_on(sql, scope, &q)
                            .await
                            .map_err(|e| map_err(e, "text"))?;
                        let rows: Vec<Value> = found.rows.iter().map(revision_json).collect();
                        Ok(json!({
                            "rows": rows,
                            "total": found.total,
                            "page": found.page,
                            "page_size": found.page_size,
                            "facets": found.facets,
                        }))
                    })
                    .await
                }
                Self::ArticleGet => {
                    let article_id = input["article_id"]
                        .as_i64()
                        .or_else(|| input["id"].as_i64())
                        .filter(|n| *n > 0)
                        .ok_or_else(|| invalid("article_id", "must be a positive whole number"))?;
                    let number = input["number"].as_i64().and_then(|n| i32::try_from(n).ok());
                    let outline_only = input["outline_only"].as_bool().unwrap_or(false);
                    let sections = parse_string_list(input.get("sections"));
                    let tx = client
                        .transaction()
                        .ok_or(bilibi_agent_api::Error::ChannelNotAllowed)?;
                    let view = owner()?
                        .article_view_on(tx, scope, article_id, number, outline_only, &sections)
                        .await
                        .map_err(|e| map_err(e, "article_id"))?;
                    let mut out = revision_json(&view.revision);
                    out["outline"] = json!(view.outline);
                    out["sections"] = json!(view.sections);
                    out["files"] = json!(view.files);
                    out["links"] = json!(view.links);
                    if let Some((revision_id, version)) = owner()?
                        .clearable_draft(tx, scope, article_id)
                        .await
                        .map_err(|e| map_err(e, "article_id"))?
                    {
                        out["hidden_draft"] =
                            json!({"revision_id": revision_id, "version": version});
                    }
                    Ok(out.into())
                }
                Self::ArticleRevisions => {
                    let article_id = input["article_id"]
                        .as_i64()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| invalid("article_id", "must be a positive whole number"))?;
                    run_read(client, |sql| async move {
                        let revs = owner()?
                            .revisions_on(sql, scope, article_id)
                            .await
                            .map_err(|e| map_err(e, "article_id"))?;
                        let items: Vec<Value> = revs.iter().map(revision_json).collect();
                        Ok(json!({"revisions": items}))
                    })
                    .await
                }
                Self::ArticleLinks => {
                    let article_id = input["article_id"]
                        .as_i64()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| invalid("article_id", "must be a positive whole number"))?;
                    let tx = client
                        .transaction()
                        .ok_or(bilibi_agent_api::Error::ChannelNotAllowed)?;
                    let items = owner()?
                        .links_for_article_on(tx, scope, article_id)
                        .await
                        .map_err(|e| map_err(e, "article_id"))?;
                    let refs: Vec<crate::Reference> =
                        items.iter().map(|l| l.record.clone()).collect();
                    let readable = owner()?
                        .records
                        .readable_references(tx, scope, &refs)
                        .await
                        .map_err(bilibi_agent_api::Error::Backend)?;
                    let resolved: Vec<Value> = items
                        .into_iter()
                        .filter(|l| readable.contains(&l.record))
                        .map(|l| {
                            json!({
                                "id": l.id,
                                "article_id": l.article_id,
                                "record": l.record,
                                "linked_by": l.linked_by,
                                "linked_at": l.linked_at,
                            })
                        })
                        .collect();
                    Ok(json!({"links": resolved}).into())
                }
                Self::GapList => {
                    let q = GapQuery {
                        status: match input.get("status") {
                            Some(Value::String(s)) if s.trim() == "all" => None,
                            Some(Value::String(s)) if !s.trim().is_empty() => {
                                Some(s.trim().to_owned())
                            }
                            _ => Some("open".into()),
                        },
                        audience: input["audience"].as_str().map(str::to_owned),
                        language: input["language"].as_str().map(str::to_owned),
                        text: input["text"].as_str().unwrap_or_default().to_owned(),
                        page: input["page"].as_i64().unwrap_or(1).max(1),
                        page_size: input["page_size"].as_i64().unwrap_or(25).clamp(1, 100),
                    };
                    run_read(client, |sql| async move {
                        let page = owner()?
                            .gaps_on(sql, scope, &q)
                            .await
                            .map_err(|e| map_err(e, "status"))?;
                        Ok(json!(page))
                    })
                    .await
                }
            }
        })
    }
}

fn parse_floor(input: &Value) -> bilibi_agent_api::Result<Option<u8>> {
    match input.get("floor").filter(|v| !v.is_null()) {
        Some(v) => Ok(Some(
            v.as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .filter(|f| (MIN_FLOOR..=MAX_FLOOR).contains(f))
                .ok_or_else(|| invalid("floor", "must be between 20 and 100"))?,
        )),
        None => Ok(None),
    }
}

enum SimpleWrite {
    Transition,
    Delete,
    Link,
    Unlink,
    GapRecord,
    GapDismiss,
}

impl WriteHandler for SimpleWrite {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn without_approval(&self) -> Option<&'static str> {
        match self {
            Self::GapRecord => Some(
                "Logs a redacted unanswered question without altering published business records.",
            ),
            _ => None,
        }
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
                Self::Transition => {
                    let parsed = parse_transition(input)?;
                    let rev = owner()?
                        .transition_article(tx, scope, &parsed)
                        .await
                        .map_err(|e| map_err(e, "to"))?;
                    Ok(revision_json(&rev).into())
                }
                Self::Delete => {
                    let (article_id, version) = parse_id_version(input, "article_id")?;
                    let out = owner()?
                        .delete_revision(
                            tx,
                            scope,
                            article_id,
                            required_revision_id(input)?,
                            version,
                        )
                        .await
                        .map_err(|e| map_err(e, "article_id"))?;
                    Ok(out.into())
                }
                Self::Link => {
                    let (article_id, target) = parse_link_input(input)?;
                    let link = owner()?
                        .link_record(tx, scope, article_id, &target)
                        .await
                        .map_err(|e| map_err(e, "record"))?;
                    Ok(json!(link).into())
                }
                Self::Unlink => {
                    let (article_id, target) = parse_unlink_input(input)?;
                    let record = owner()?
                        .unlink_record(tx, scope, article_id, &target)
                        .await
                        .map_err(|e| map_err(e, "record"))?;
                    Ok(json!({"article_id": article_id, "unlinked": record}).into())
                }
                Self::GapRecord => {
                    let parsed = parse_gap_input(input)?;
                    let gap = owner()?
                        .record_gap_in(tx, scope, &parsed)
                        .await
                        .map_err(|e| map_err(e, "question"))?;
                    Ok(json!(gap).into())
                }
                Self::GapDismiss => {
                    let (gap_id, version) = parse_id_version(input, "gap_id")?;
                    let gap = owner()?
                        .dismiss_gap(tx, scope, gap_id, version)
                        .await
                        .map_err(|e| map_err(e, "gap_id"))?;
                    Ok(json!(gap).into())
                }
            }
        })
    }
}

impl SimpleWrite {
    async fn preview_sql<C: GenericClient + Sync>(
        &self,
        sql: &C,
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let out = match self {
            Self::Transition => {
                let parsed = parse_transition(input)?;
                owner()?
                    .preview_transition_article(sql, scope, &parsed)
                    .await
                    .map_err(|e| map_err(e, "to"))?
            }
            Self::Delete => {
                let (article_id, version) = parse_id_version(input, "article_id")?;
                owner()?
                    .preview_delete_revision(
                        sql,
                        scope,
                        article_id,
                        required_revision_id(input)?,
                        version,
                    )
                    .await
                    .map_err(|e| map_err(e, "article_id"))?
            }
            Self::Link => {
                let (article_id, target) = parse_link_input(input)?;
                owner()?
                    .preview_link_record(sql, scope, article_id, &target)
                    .await
                    .map_err(|e| map_err(e, "record"))?
            }
            Self::Unlink => {
                let (article_id, target) = parse_unlink_input(input)?;
                let found = owner()?
                    .preview_unlink_record(sql, scope, article_id, &target)
                    .await
                    .map_err(|e| map_err(e, "record"))?;
                json!(found)
            }
            Self::GapRecord => {
                let parsed = parse_gap_input(input)?;
                owner()?
                    .preview_record_gap(sql, scope, &parsed)
                    .await
                    .map_err(|e| map_err(e, "question"))?
            }
            Self::GapDismiss => {
                let (gap_id, version) = parse_id_version(input, "gap_id")?;
                let found = owner()?
                    .preview_dismiss_gap(sql, scope, gap_id, version)
                    .await
                    .map_err(|e| map_err(e, "gap_id"))?;
                json!(found)
            }
        };
        Ok(out.into())
    }
}

const KW: &[&str] = &[
    "knowledge",
    "guide",
    "policy",
    "faq",
    "handbook",
    "sop",
    "help",
    "answer",
];

static R_ASK: ReadOp = ReadOp::Ask;
static R_CUSTOMER_ASK: ReadOp = ReadOp::CustomerAsk;
static R_CITATIONS: ReadOp = ReadOp::CheckCitations;
static R_LIST: ReadOp = ReadOp::ArticleList;
static R_GET: ReadOp = ReadOp::ArticleGet;
static R_REVISIONS: ReadOp = ReadOp::ArticleRevisions;
static R_SEARCH: ReadOp = ReadOp::ArticleSearch;
static R_LINKS: ReadOp = ReadOp::ArticleLinks;
static R_DISCOVER: ReadOp = ReadOp::Discover;
static R_FILE_READ: FileReadOp = FileReadOp;
static R_GAP_LIST: ReadOp = ReadOp::GapList;

static W_TRANSITION: SimpleWrite = SimpleWrite::Transition;
static W_DELETE: SimpleWrite = SimpleWrite::Delete;
static W_LINK: SimpleWrite = SimpleWrite::Link;
static W_UNLINK: SimpleWrite = SimpleWrite::Unlink;
static W_GAP_RECORD: SimpleWrite = SimpleWrite::GapRecord;
static W_GAP_DISMISS: SimpleWrite = SimpleWrite::GapDismiss;

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/knowledge.operations",
        Provenance { module: MODULE, source: file!(), line: line!() },
        &Definitions {
            operations: &[
                Operation { key: "core.knowledge.ask", title: "Ask the knowledge base", summary: "Answer a question from published articles with ranked passages and section citations.", keywords: KW, capability: VIEW, input: ask_schema, output: obj_output, handler: Handler::Read(&R_ASK), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.customer.ask", title: "Ask customer help articles", summary: "Answer a customer question from published customer help articles.", keywords: KW, capability: CUSTOMER_ASK, input: customer_ask_schema, output: obj_output, handler: Handler::Read(&R_CUSTOMER_ASK), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.citations.check", title: "Verify knowledge citations", summary: "Check whether stored article citations are still current, superseded or withdrawn.", keywords: KW, capability: VIEW, input: citations_schema, output: obj_output, handler: Handler::Read(&R_CITATIONS), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.list", title: "List knowledge articles", summary: "Page through knowledge articles filtered by status, audience, category, language or tag.", keywords: KW, capability: VIEW, input: search_schema, output: list_output, handler: Handler::Read(&R_LIST), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.get", title: "Read a knowledge article", summary: "Read one knowledge article, its heading outline, or specific sections by slug.", keywords: KW, capability: VIEW, input: get_schema, output: obj_output, handler: Handler::Read(&R_GET), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.revisions", title: "List article revisions", summary: "List every revision of a knowledge article from newest to oldest.", keywords: KW, capability: VIEW, input: article_id_schema, output: obj_output, handler: Handler::Read(&R_REVISIONS), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.search", title: "Search knowledge articles", summary: "Search knowledge articles by text, audience, category, tag or language.", keywords: KW, capability: VIEW, input: search_schema, output: list_output, handler: Handler::Read(&R_SEARCH), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.discover", title: "Browse knowledge articles and facets", summary: "Search knowledge articles alongside matching category counts and top tags.", keywords: KW, capability: VIEW, input: search_schema, output: obj_output, handler: Handler::Read(&R_DISCOVER), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.file.read", title: "Read an article attachment", summary: "Read a knowledge revision file inline as UTF-8 text or base64.", keywords: KW, capability: VIEW, input: file_read_schema, output: file_read_output, handler: Handler::Read(&R_FILE_READ), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.create", title: "Create a knowledge article", summary: "Create a knowledge article with optional files and record links that, with no approval rule, publishes and indexes when due or stays approved until publish_at.", keywords: KW, capability: AUTHOR, input: create_schema, output: obj_output, handler: Handler::SafeWrite(&CREATE_ARTICLE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.save", title: "Save or update a knowledge article", summary: "Update a draft or fork a published article, optionally replacing one section and publishing.", keywords: KW, capability: AUTHOR, input: save_schema, output: obj_output, handler: Handler::SafeWrite(&SAVE_ARTICLE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.transition", title: "Change article publication status", summary: "Publish, submit for review, return to draft or unpublish a knowledge article.", keywords: KW, capability: VIEW, input: transition_schema, output: obj_output, handler: Handler::SafeWrite(&W_TRANSITION), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.delete", title: "Delete an article draft", summary: "Delete an unpublished draft or expired revision of a knowledge article.", keywords: KW, capability: AUTHOR, input: delete_schema, output: obj_output, handler: Handler::SafeWrite(&W_DELETE), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.link", title: "Link an article to a record", summary: "Relate a knowledge article to a record in any module.", keywords: KW, capability: AUTHOR, input: link_schema, output: obj_output, handler: Handler::SafeWrite(&W_LINK), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.unlink", title: "Unlink an article from a record", summary: "Remove the link between a knowledge article and a related record.", keywords: KW, capability: AUTHOR, input: unlink_schema, output: obj_output, handler: Handler::SafeWrite(&W_UNLINK), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.article.links", title: "List records linked to an article", summary: "List related records linked to a knowledge article that you may view.", keywords: KW, capability: VIEW, input: article_id_schema, output: obj_output, handler: Handler::Read(&R_LINKS), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.gap.record", title: "Record an unanswered question", summary: "Log a redacted unanswered question so authors know which guide to write next.", keywords: KW, capability: VIEW, input: gap_record_schema, output: obj_output, handler: Handler::SafeWrite(&W_GAP_RECORD), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.gap.list", title: "List unanswered questions", summary: "List unanswered questions ordered by how often people asked them.", keywords: KW, capability: VIEW, input: gap_list_schema, output: obj_output, handler: Handler::Read(&R_GAP_LIST), channels: Channels::Every, step_up: &[] },
                Operation { key: "core.knowledge.gap.dismiss", title: "Dismiss an unanswered question", summary: "Mark an unanswered question as dismissed when no article is needed.", keywords: KW, capability: MANAGE, input: gap_dismiss_schema, output: obj_output, handler: Handler::SafeWrite(&W_GAP_DISMISS), channels: Channels::Every, step_up: &[] },
            ],
            guides: &[Guide {
                key: "core.knowledge",
                title: "Knowledge base",
                summary: "Answer questions with citations, write or update guides in one step, and track missing topics.",
                keywords: KW,
                capability: VIEW,
                body: include_str!("../guide.md"),
            }],
        },
    )
}
