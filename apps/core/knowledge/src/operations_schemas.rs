//! JSON schemas and input decoders for `core/knowledge` operations.
use crate::{
    ask::Answer,
    authoring::{CreateArticleInput, SaveArticleInput, SectionPatch},
    gaps::GapInput,
    store::Search,
    transitions::TransitionInput,
    Draft, Reference, Revision, UnlinkTarget,
};
use bilibi_agent_api::{inline_file_output, inline_files_schema, invalid};
use serde_json::{json, Value};

pub(crate) fn revision_json(rev: &Revision) -> Value {
    json!({
        "id": rev.article_id,
        "article_id": rev.article_id,
        "revision_id": rev.id,
        "number": rev.number,
        "author_id": rev.author_id,
        "language": rev.language,
        "parent_article_id": rev.parent_article_id,
        "parent_number": rev.parent_number,
        "certified_source_number": rev.certified_source_number,
        "source": rev.source,
        "title": rev.title,
        "summary": rev.summary,
        "questions": rev.questions,
        "body_markdown": rev.body_markdown,
        "audience": rev.audience,
        "for_support": rev.for_support,
        "category_id": rev.category_id,
        "tags": rev.tags,
        "status": rev.status,
        "approver_id": rev.approver_id,
        "publish_on_approve": rev.publish_on_approve,
        "verified_at": rev.verified_at,
        "review_due_on": rev.review_due_on,
        "publish_at": rev.publish_at,
        "expires_at": rev.expires_at,
        "published_at": rev.published_at,
        "useful_count": rev.useful_count,
        "not_useful_count": rev.not_useful_count,
        "view_count": rev.view_count,
        "created_at": rev.created_at,
        "updated_at": rev.updated_at,
        "version": rev.version,
        "url": crate::web::revision_path(rev.article_id,rev.id),
    })
}

pub(crate) fn answer_json(answer: Answer, customer: bool) -> Value {
    match answer {
        Answer::Grounded {
            passages,
            confidence,
            floor,
            fallback,
        } => {
            let items: Vec<Value> = passages
                .into_iter()
                .map(|p| {
                    let key = p.citation.key();
                    let url = if customer {
                        crate::portal_web::portal_article_path(p.article_id)
                    } else {
                        p.citation.url()
                    };
                    json!({
                        "article_id": p.article_id,
                        "revision_id": p.revision_id,
                        "revision_number": p.revision_number,
                        "title": p.title,
                        "summary": p.summary,
                        "language": p.language,
                        "audience": p.audience,
                        "for_support": p.for_support,
                        "heading": p.heading,
                        "slug": p.slug,
                        "body": p.body,
                        "relevance": p.relevance,
                        "verified_at": p.verified_at,
                        "review_due_on": p.review_due_on,
                        "citation_key": key,
                        "url": url,
                        "span": {"start": p.citation.start, "end": p.citation.end},
                    })
                })
                .collect();
            json!({
                "answer": "grounded",
                "confidence": confidence,
                "floor": floor,
                "fallback_language": fallback,
                "passages": items,
            })
        }
        Answer::NoAnswer {
            reason,
            best,
            floor,
            gap_topic,
        } => json!({
            "answer": "no_answer",
            "reason": reason.code(),
            "best_relevance": best,
            "floor": floor,
            "gap_topic": gap_topic,
        }),
    }
}

pub(crate) fn parse_ref(val: &Value) -> Option<Reference> {
    let kind = val.get("kind")?.as_str()?.trim();
    let id = match val.get("id")? {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!kind.is_empty() && !id.is_empty()).then(|| Reference::new(kind, id))
}

pub(crate) fn parse_string_list(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn parse_search(input: &Value) -> Search {
    Search {
        text: input["text"].as_str().unwrap_or_default().to_owned(),
        audience: input["audience"].as_str().map(str::to_owned),
        exact_audience: None,
        for_support: input.get("for_support").and_then(Value::as_bool),
        status: input["status"].as_str().map(str::to_owned),
        category_id: input["category_id"].as_i64(),
        language: input["language"].as_str().map(str::to_owned),
        tag: input["tag"].as_str().map(str::to_owned),
        published_only: input["published_only"].as_bool().unwrap_or(false),
        page: input["page"].as_i64().unwrap_or(1).max(1),
        page_size: input["page_size"].as_i64().unwrap_or(25).clamp(1, 100),
    }
}

pub(crate) fn parse_create_input(input: &Value) -> bilibi_agent_api::Result<CreateArticleInput> {
    let title = input["title"]
        .as_str()
        .ok_or_else(|| invalid("title", "is required"))?
        .to_owned();
    let links = match input.get("links").filter(|v| !v.is_null()) {
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                parse_ref(item)
                    .ok_or_else(|| invalid(&format!("links.{i}"), "must name record kind and id"))
            })
            .collect::<bilibi_agent_api::Result<Vec<_>>>()?,
        Some(_) => return Err(invalid("links", "must be a list of record references")),
        None => Vec::new(),
    };
    let source = match input.get("source").filter(|v| !v.is_null()) {
        Some(v) => Some(parse_ref(v).ok_or_else(|| invalid("source", "must name kind and id"))?),
        None => None,
    };
    Ok(CreateArticleInput {
        draft: Draft {
            title,
            summary: input["summary"].as_str().unwrap_or_default().to_owned(),
            questions: parse_string_list(input.get("questions")),
            body_markdown: input["body_markdown"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            audience: input["audience"].as_str().unwrap_or("internal").to_owned(),
            for_support: input["for_support"].as_bool().unwrap_or(false),
            category_id: input["category_id"].as_i64(),
            tags: parse_string_list(input.get("tags")),
            publish_on_approve: input["publish_on_approve"].as_bool().unwrap_or(true),
            verified_at: input["verified_at"].as_str().unwrap_or_default().to_owned(),
            review_due_on: input["review_due_on"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            publish_at: input["publish_at"].as_str().unwrap_or_default().to_owned(),
            expires_at: input["expires_at"].as_str().unwrap_or_default().to_owned(),
        },
        language: input["language"].as_str().map(str::to_owned),
        template_id: input["template_id"].as_i64(),
        source,
        links,
        closes_gap_id: input["closes_gap_id"].as_i64(),
        publish: input["publish"].as_bool().unwrap_or(false),
        submit_for_review: input["submit_for_review"].as_bool().unwrap_or(false),
        approver_id: input["approver_id"].as_i64(),
        comment: input["comment"].as_str().map(str::to_owned),
    })
}

pub(crate) fn parse_save_input(input: &Value) -> bilibi_agent_api::Result<SaveArticleInput> {
    let (article_id, version) = parse_id_version(input, "article_id")?;
    let replace_section = match input.get("replace_section").filter(|v| !v.is_null()) {
        Some(obj) => {
            let slug = obj["slug"]
                .as_str()
                .ok_or_else(|| invalid("replace_section.slug", "is required"))?
                .to_owned();
            let markdown = obj["markdown"]
                .as_str()
                .ok_or_else(|| invalid("replace_section.markdown", "is required"))?
                .to_owned();
            Some(SectionPatch { slug, markdown })
        }
        None => None,
    };
    let category_id = match input.get("category_id") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => Some(Some(v.as_i64().filter(|n| *n > 0).ok_or_else(|| {
            invalid("category_id", "must be a positive whole number")
        })?)),
    };
    Ok(SaveArticleInput {
        article_id,
        revision_id: required_revision_id(input)?,
        version,
        title: input
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned),
        summary: input
            .get("summary")
            .and_then(Value::as_str)
            .map(str::to_owned),
        questions: input
            .get("questions")
            .filter(|v| !v.is_null())
            .map(|v| parse_string_list(Some(v))),
        body_markdown: input
            .get("body_markdown")
            .and_then(Value::as_str)
            .map(str::to_owned),
        replace_section,
        audience: input
            .get("audience")
            .and_then(Value::as_str)
            .map(str::to_owned),
        for_support: input.get("for_support").and_then(Value::as_bool),
        category_id,
        tags: input
            .get("tags")
            .filter(|v| !v.is_null())
            .map(|v| parse_string_list(Some(v))),
        publish_on_approve: input.get("publish_on_approve").and_then(Value::as_bool),
        verified_at: input
            .get("verified_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        review_due_on: input
            .get("review_due_on")
            .and_then(Value::as_str)
            .map(str::to_owned),
        publish_at: input
            .get("publish_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        expires_at: input
            .get("expires_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        remove_files: parse_string_list(input.get("remove_files")),
        closes_gap_id: input["closes_gap_id"].as_i64(),
        publish: input["publish"].as_bool().unwrap_or(false),
        submit_for_review: input["submit_for_review"].as_bool().unwrap_or(false),
        approver_id: input["approver_id"].as_i64(),
        comment: input["comment"].as_str().map(str::to_owned),
    })
}

pub(crate) fn parse_transition(input: &Value) -> bilibi_agent_api::Result<TransitionInput> {
    let (article_id, version) = parse_id_version(input, "article_id")?;
    let to = input["to"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("to", "is required"))?
        .to_owned();
    Ok(TransitionInput {
        article_id,
        revision_id: required_revision_id(input)?,
        version,
        to,
        approver_id: input["approver_id"].as_i64(),
        comment: input["comment"].as_str().map(str::to_owned),
        recall: input["recall"].as_bool().unwrap_or(false),
    })
}

pub(crate) fn required_revision_id(input: &Value) -> bilibi_agent_api::Result<i64> {
    optional_revision_id(input)?
        .ok_or_else(|| invalid("revision_id", "read the article to obtain the revision ID"))
}

pub(crate) fn optional_revision_id(input: &Value) -> bilibi_agent_api::Result<Option<i64>> {
    input
        .get("revision_id")
        .map(|value| {
            value
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| invalid("revision_id", "must be a positive whole number"))
        })
        .transpose()
}

pub(crate) fn parse_id_version(
    input: &Value,
    id_field: &str,
) -> bilibi_agent_api::Result<(i64, i64)> {
    let id = input[id_field]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid(id_field, "must be a positive whole number"))?;
    let version = input["version"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("version", "must be a positive whole number"))?;
    Ok((id, version))
}

fn link_article_id(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["article_id"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("article_id", "must be a positive whole number"))
}

pub(crate) fn parse_link_input(input: &Value) -> bilibi_agent_api::Result<(i64, Reference)> {
    let article_id = link_article_id(input)?;
    let record = input
        .get("record")
        .and_then(parse_ref)
        .ok_or_else(|| invalid("record", "must name record kind and id"))?;
    Ok((article_id, record))
}

pub(crate) fn parse_unlink_input(input: &Value) -> bilibi_agent_api::Result<(i64, UnlinkTarget)> {
    if let Some(id) = input.get("link_id") {
        if input.get("record").is_some() {
            return Err(invalid(
                "link_id",
                "supply either a link ID or a stored record reference",
            ));
        }
        let link_id = id
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("link_id", "must be a positive whole number"))?;
        Ok((link_article_id(input)?, UnlinkTarget::LinkId(link_id)))
    } else {
        let (article_id, record) = parse_link_input(input)?;
        Ok((article_id, UnlinkTarget::Record(record)))
    }
}

pub(crate) fn parse_gap_input(input: &Value) -> bilibi_agent_api::Result<GapInput> {
    let question = input["question"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("question", "is required"))?
        .to_owned();
    let source = match input.get("source").filter(|v| !v.is_null()) {
        Some(v) => Some(parse_ref(v).ok_or_else(|| invalid("source", "must name kind and id"))?),
        None => None,
    };
    Ok(GapInput {
        question,
        topic: input["topic"].as_str().map(str::to_owned),
        audience: input["audience"].as_str().unwrap_or("internal").to_owned(),
        language: input["language"].as_str().map(str::to_owned),
        source,
    })
}

pub(crate) fn obj_output() -> Value {
    json!({"type": "object"})
}
pub(crate) fn list_output() -> Value {
    json!({"type": "array", "items": {"type": "object"}})
}
pub(crate) fn file_read_output() -> Value {
    inline_file_output("Clean knowledge attachment contents.")
}
pub(crate) fn ask_schema() -> Value {
    json!({
        "type": "object",
        "required": ["text"],
        "properties": {
            "text": {"type": "string", "maxLength": 500, "description": "Question to answer from published articles."},
            "audience": {"type": "string", "enum": ["internal", "partner", "external"], "default": "internal"},
            "for_support": {"type": "boolean", "description": "Filter to support playbooks and external help articles."},
            "language": {"type": "string", "description": "Language code such as en, ms, de or zh-CN."},
            "fallback": {"type": "boolean", "default": false, "description": "Try the workspace default language when no match is found."},
            "category_id": {"type": "integer"},
            "limit": {"type": "integer", "minimum": 1, "maximum": 10, "default": 5},
            "floor": {"type": "integer", "minimum": 20, "maximum": 100}
        }
    })
}
pub(crate) fn customer_ask_schema() -> Value {
    json!({
        "type": "object",
        "required": ["text"],
        "properties": {
            "text": {"type": "string", "maxLength": 500, "description": "Customer question to answer from published help articles."},
            "language": {"type": "string"},
            "fallback": {"type": "boolean", "default": false},
            "category_id": {"type": "integer"},
            "limit": {"type": "integer", "minimum": 1, "maximum": 10, "default": 5},
            "floor": {"type": "integer", "minimum": 20, "maximum": 100}
        }
    })
}
pub(crate) fn citations_schema() -> Value {
    json!({
        "type": "object",
        "required": ["citations"],
        "properties": {
            "citations": {"type": "array", "items": {"type": "string"}},
            "audience": {"type": "string", "enum": ["internal", "partner", "external"], "default": "internal"}
        }
    })
}
pub(crate) fn search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "text": {"type": "string"},
            "audience": {"type": "string", "enum": ["internal", "partner", "external"]},
            "for_support": {"type": "boolean"},
            "status": {"type": "string", "enum": ["draft", "in_review", "approved", "published", "expired"]},
            "category_id": {"type": "integer"},
            "language": {"type": "string"},
            "tag": {"type": "string"},
            "published_only": {"type": "boolean", "default": false},
            "page": {"type": "integer", "minimum": 1, "default": 1},
            "page_size": {"type": "integer", "minimum": 1, "maximum": 100, "default": 25}
        }
    })
}
pub(crate) fn get_schema() -> Value {
    json!({
        "type": "object",
        "required": ["article_id"],
        "properties": {
            "article_id": {"type": "integer"},
            "number": {"type": "integer"},
            "outline_only": {"type": "boolean", "default": false},
            "sections": {"type": "array", "items": {"type": "string"}}
        }
    })
}
pub(crate) fn article_id_schema() -> Value {
    json!({"type": "object", "required": ["article_id"], "properties": {"article_id": {"type": "integer"}}})
}
pub(crate) fn create_schema() -> Value {
    json!({
        "type": "object",
        "required": ["title"],
        "properties": {
            "title": {"type": "string", "maxLength": 255},
            "summary": {"type": "string", "maxLength": 500},
            "questions": {"type": "array", "items": {"type": "string", "maxLength": 200}},
            "body_markdown": {"type": "string", "maxLength": 32000},
            "audience": {"type": "string", "enum": ["internal", "partner", "external"], "default": "internal"},
            "for_support": {"type": "boolean", "default": false},
            "category_id": {"type": "integer"},
            "tags": {"type": "array", "items": {"type": "string", "maxLength": 50}},
            "language": {"type": "string"},
            "template_id": {"type": "integer"},
            "publish_on_approve": {"type": "boolean", "default": true},
            "verified_at": {"type": "string"},
            "review_due_on": {"type": "string", "format": "date"},
            "publish_at": {"type": "string"},
            "expires_at": {"type": "string"},
            "publish": {"type": "boolean", "default": false},
            "submit_for_review": {"type":"boolean", "default":false, "description":"Require a published approval rule and submit without direct publication."},
            "approver_id": {"type": "integer"},
            "comment": {"type": "string"},
            "closes_gap_id": {"type": "integer"},
            "source": {"type": "object", "required": ["kind", "id"], "properties": {"kind": {"type": "string"}, "id": {"type": "string"}}},
            "links": {"type": "array", "items": {"type": "object", "required": ["kind", "id"], "properties": {"kind": {"type": "string"}, "id": {"type": "string"}}}},
            "files": inline_files_schema("Optional files to attach to the initial revision.")
        }
    })
}
pub(crate) fn save_schema() -> Value {
    json!({
        "type": "object",
        "required": ["article_id", "revision_id", "version"],
        "properties": {
            "article_id": {"type": "integer"},
            "version": {"type": "integer"},
            "revision_id": {"type": "integer"},
            "title": {"type": "string", "maxLength": 255},
            "summary": {"type": "string", "maxLength": 500},
            "questions": {"type": "array", "items": {"type": "string", "maxLength": 200}},
            "body_markdown": {"type": "string", "maxLength": 32000},
            "replace_section": {
                "type": "object",
                "required": ["slug", "markdown"],
                "properties": {"slug": {"type": "string"}, "markdown": {"type": "string"}}
            },
            "audience": {"type": "string", "enum": ["internal", "partner", "external"]},
            "for_support": {"type": "boolean"},
            "category_id": {"type": "integer", "nullable": true},
            "tags": {"type": "array", "items": {"type": "string", "maxLength": 50}},
            "publish_on_approve": {"type": "boolean"},
            "verified_at": {"type": "string"},
            "review_due_on": {"type": "string"},
            "publish_at": {"type": "string"},
            "expires_at": {"type": "string"},
            "remove_files": {"type": "array", "items": {"type": "string"}},
            "closes_gap_id": {"type": "integer"},
            "publish": {"type": "boolean", "default": false},
            "submit_for_review": {"type":"boolean", "default":false, "description":"Require a published approval rule and submit without direct publication."},
            "approver_id": {"type": "integer"},
            "comment": {"type": "string"},
            "files": inline_files_schema("Optional files to attach to this revision.")
        }
    })
}
pub(crate) fn transition_schema() -> Value {
    json!({
        "type": "object",
        "required": ["article_id", "revision_id", "version", "to"],
        "properties": {
            "article_id": {"type": "integer"},
            "version": {"type": "integer"},
            "revision_id": {"type": "integer"},
            "to": {"type": "string", "enum": ["published", "publish", "in_review", "draft", "expired", "unpublish"]},
            "approver_id": {"type": "integer"},
            "comment": {"type": "string"},
            "recall": {"type": "boolean", "default": false}
        }
    })
}
pub(crate) fn delete_schema() -> Value {
    json!({"type": "object", "required": ["article_id", "revision_id", "version"], "properties": {"article_id": {"type": "integer"}, "version": {"type": "integer"}, "revision_id": {"type": "integer"}}})
}
pub(crate) fn link_schema() -> Value {
    json!({
        "type": "object",
        "required": ["article_id", "record"],
        "properties": {
            "article_id": {"type": "integer"},
            "record": {"type": "object", "required": ["kind", "id"], "properties": {"kind": {"type": "string"}, "id": {"type": "string"}}}
        }
    })
}
pub(crate) fn unlink_schema() -> Value {
    let mut schema = link_schema();
    schema["required"] = json!(["article_id"]);
    schema["properties"]["link_id"] = json!({"type": "integer", "minimum": 1});
    schema["properties"]["record"]["description"] =
        json!("Exact stored record reference. Supply either this reference or link_id.");
    schema["properties"]["link_id"]["description"] =
        json!("Stored link ID. Supply either this ID or record.");
    schema
}
pub(crate) fn file_read_schema() -> Value {
    json!({"type": "object", "required": ["revision_id", "public_id"], "properties": {"revision_id": {"type": "integer"}, "public_id": {"type": "string"}}})
}
pub(crate) fn gap_record_schema() -> Value {
    json!({
        "type": "object",
        "required": ["question"],
        "properties": {
            "question": {"type": "string", "maxLength": 500},
            "topic": {"type": "string", "maxLength": 200},
            "audience": {"type": "string", "enum": ["internal", "partner", "external"], "default": "internal"},
            "language": {"type": "string"},
            "source": {"type": "object", "required": ["kind", "id"], "properties": {"kind": {"type": "string"}, "id": {"type": "string"}}}
        }
    })
}
pub(crate) fn gap_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {"type": "string", "enum": ["open", "resolved", "dismissed", "all"], "default": "open"},
            "audience": {"type": "string", "enum": ["internal", "partner", "external"]},
            "language": {"type": "string"},
            "text": {"type": "string"},
            "page": {"type": "integer", "minimum": 1, "default": 1},
            "page_size": {"type": "integer", "minimum": 1, "maximum": 100, "default": 25}
        }
    })
}
pub(crate) fn gap_dismiss_schema() -> Value {
    json!({"type": "object", "required": ["gap_id", "version"], "properties": {"gap_id": {"type": "integer"}, "version": {"type": "integer"}}})
}
