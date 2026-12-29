//! Same-plan links: a later step takes an earlier step's new record
//! (`N.id`) or the version its record has after it (`N.version`).
//! Only owners declare created records. No guessed IDs or preview writes.
use crate::{Handler, PlannedOperation, RegisteredOperation, Registry, Result, WriteHandler};
use bilibi_tenancy::Scope;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// One record an owner promises to create, with its ID in the commit result.
/// `id_pointer` is a JSON pointer relative to Output's result, never input.
#[derive(Clone, Copy, Serialize)]
pub struct CreatedRecord {
    pub kind: &'static str,
    pub id_pointer: &'static str,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
struct Link {
    step: usize,
    kind: &'static str,
    label: String,
    /// The operation of the step linked to.
    #[serde(skip)]
    source: String,
    /// Whether the preview can run that step ahead of this one.
    #[serde(skip)]
    runs_ahead: bool,
    /// Whether the link stays on one record: a version on the record the
    /// linked step made or changed, a new ID in a table of the same `kind`.
    #[serde(skip)]
    same_record: bool,
}
/// What a link takes from its step.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Id,
    Version,
}
/// The `kind` of a link to a version. No created record is named so.
const VERSION: &str = "version";
/// Core records whose ID field says the same thing in every module.
const CORE_IDS: &[(&str, &str)] = &[
    ("company_id", "company"),
    ("organisation_id", "company"),
    ("person_id", "person"),
    ("product_id", "product"),
];

/// Owner preview context. Fields remain explicit $ref objects in the input.
/// Owners must accept only the endpoints they can preview without the record,
/// validate all other facts, and leave record proofs to their ordinary commit.
#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct PlanReferences(BTreeMap<String, Link>);
impl PlanReferences {
    pub fn contains(&self, field: &str) -> bool {
        self.0.contains_key(field)
    }
    /// The kind of new record `field` links to, or `version`, when it holds a
    /// reference.
    pub fn kind(&self, field: &str) -> Option<&'static str> {
        self.0.get(field).map(|link| link.kind)
    }
    /// Refuse undeclared endpoints and links to another record kind.
    pub fn require(&self, allowed: &[(&str, &str)]) -> Result<()> {
        for (field, link) in &self.0 {
            if !allowed.contains(&(field.as_str(), link.kind)) {
                return Err(crate::invalid(
                    field,
                    "this field cannot refer to that new record",
                ));
            }
        }
        Ok(())
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(crate) fn paths(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }
}
fn parse(value: &Value) -> Option<(usize, Part)> {
    let text = value
        .as_object()
        .filter(|v| v.len() == 1)?
        .get("$ref")?
        .as_str()?;
    let (number, part) = text.split_once('.')?;
    let part = match part {
        "id" => Part::Id,
        "version" => Part::Version,
        _ => return None,
    };
    let step = number.parse::<usize>().ok()?;
    (step > 0 && number == step.to_string()).then_some((step, part))
}
/// The step whose new record `value` links to.
pub(crate) fn created_in(value: &Value) -> Option<usize> {
    parse(value)
        .filter(|(_, part)| *part == Part::Id)
        .map(|(step, _)| step)
}
/// Whether a preview may run this step for real inside its rolled-back
/// savepoint, as far as the operation and its input tell. Never for operations
/// that already simulate their writes, require 2FA step-up (`StepUp::require`
/// uses an independent connection), stage out-of-transaction work
/// (`prepares()`) or must run alone.
pub(crate) fn runs_ahead(
    registered: &RegisteredOperation,
    owner: &dyn WriteHandler,
    input: &Value,
) -> bool {
    !owner.simulates_preview()
        && registered.definition.step_up.is_empty()
        && !owner.prepares_input(input)
        && !owner.reduces_agent_permission()
        && !owner.requires_single_step_plan()
}
fn literal_object(schema: &Value) -> bool {
    schema["x-bilibi-literal-json"] == true
}

pub(crate) fn collect(
    registry: &Registry,
    operations: &[PlannedOperation],
    index: usize,
) -> Result<PlanReferences> {
    fn walk(
        registry: &Registry,
        operations: &[PlannedOperation],
        index: usize,
        schema: &Value,
        input: &Value,
        path: &str,
        links: &mut PlanReferences,
    ) -> Result<()> {
        if literal_object(schema) {
            return Ok(());
        }
        match input {
            Value::Object(object) if object.contains_key("$ref") => {
                let (step, part) = parse(input).filter(|(step, _)| *step <= index)
                    .ok_or_else(|| crate::invalid(path, "use {\"$ref\":\"N.id\"} for the new record of an earlier step N, or {\"$ref\":\"N.version\"} for the version its record has after it; steps count from 1, and forward links and cycles are refused"))?;
                let operation = &operations[step - 1];
                let source =
                    registry
                        .operations
                        .get(operation.key.as_str())
                        .and_then(|registered| match registered.definition.handler {
                            Handler::SafeWrite(owner) => Some((registered, owner)),
                            _ => None,
                        });
                let (kind, label) = match (part, source) {
                    (Part::Id, Some((_, owner))) => owner
                        .creates()
                        .map(|created| {
                            let label = format!("the new {} (step {})", created.kind, step);
                            (created.kind, label)
                        })
                        .ok_or_else(|| {
                            crate::invalid(
                                path,
                                format!("step {step} (`{}`) does not declare a created record; use the ID of the record it changes", operation.key),
                            )
                        })?,
                    (Part::Version, Some(_)) => {
                        (VERSION, format!("the version after step {step}"))
                    }
                    (_, None) => {
                        return Err(crate::invalid(
                            path,
                            format!("step {step} (`{}`) is not a write this plan can link to", operation.key),
                        ))
                    }
                };
                let later = &operations[index];
                let same_record = match part {
                    Part::Version => names_same_record(operation, later, path, step),
                    Part::Id => !matches!(path, "id" | "record_id") || same_kind(operation, later),
                };
                links.0.insert(
                    path.into(),
                    Link {
                        step,
                        kind,
                        label,
                        source: operation.key.clone(),
                        runs_ahead: source.is_some_and(|(registered, owner)| {
                            runs_ahead(registered, owner, &operation.input)
                        }),
                        same_record,
                    },
                );
            }
            Value::Object(object) => {
                for (key, value) in object {
                    walk(
                        registry,
                        operations,
                        index,
                        &schema["properties"][key],
                        value,
                        &join(path, key),
                        links,
                    )?;
                }
            }
            Value::Array(array) => {
                for (i, value) in array.iter().enumerate() {
                    walk(
                        registry,
                        operations,
                        index,
                        &schema["items"],
                        value,
                        &join(path, &i.to_string()),
                        links,
                    )?;
                }
            }
            _ => (),
        }
        Ok(())
    }
    let schema = registry
        .operations
        .get(operations[index].key.as_str())
        .map_or(&Value::Null, |registered| &registered.input);
    let mut links = PlanReferences::default();
    walk(
        registry,
        operations,
        index,
        schema,
        &operations[index].input,
        "",
        &mut links,
    )?;
    Ok(links)
}
/// `core.company` of `core.company.update`.
fn subject(key: &str) -> &str {
    key.rsplit_once('.').map_or(key, |(subject, _)| subject)
}
/// Two tables one module tells apart by `kind` number their rows separately.
fn same_kind(source: &PlannedOperation, later: &PlannedOperation) -> bool {
    source.input.get("kind") == later.input.get("kind")
}
/// Whether the version of the record step `step` made or changed may be given
/// to `later` at `field`: another record's version can have the same number and
/// would pass the check that stops a lost update. Every ID `later` carries must
/// be the linked step's new record or its own, so anything unsure is refused.
fn names_same_record(
    source: &PlannedOperation,
    later: &PlannedOperation,
    field: &str,
    step: usize,
) -> bool {
    let mut ids = later
        .input
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| *name == "id" || name.ends_with("_id"))
        .peekable();
    !field.contains('.')
        && subject(&source.key) == subject(&later.key)
        && same_kind(source, later)
        && ids.peek().is_some()
        && ids.all(|(name, value)| {
            created_in(value) == Some(step) || source.input.get(name) == Some(value)
        })
}
/// Whether an operation key names a creation by its last segment:
/// `create`, `create_*` or `*_create`. The boot check and Bulk Data's import
/// discovery read the same convention, so it is defined once here.
pub fn create_operation(key: &str) -> bool {
    key.rsplit('.').next().is_some_and(|verb| {
        verb == "create" || verb.starts_with("create_") || verb.ends_with("_create")
    })
}

/// Create-shaped operations that deliberately declare no created record,
/// with the reason. The boot check refuses any other create-shaped Platform
/// write whose handler answers no [`CreatedRecord`].
pub(crate) const NO_CREATED_RECORD: &[(&str, &str)] = &[(
    "core.activity.create_feed_key",
    "the calendar link is a one-time secret in the result, not a record an agent may link or import",
)];

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.into()
    } else {
        format!("{path}.{key}")
    }
}
/// How a step's links are previewed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Linked {
    /// The owner declares every link in [`WriteHandler::accepts_references`]
    /// and previews without the record (`preview_dependent`).
    ByOwner,
    /// The earlier steps run first in the preview's rolled-back savepoint, and
    /// the owner's ordinary preview reads their real records.
    RunAhead,
}
fn node<'a>(schema: &'a Value, path: &str) -> &'a Value {
    let segments = path.split('.').filter(|segment| !segment.is_empty());
    segments.fold(schema, |node, segment| {
        if segment.parse::<usize>().is_ok() {
            &node["items"]
        } else {
            &node["properties"][segment]
        }
    })
}
fn leaf(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}
/// Whether `field` takes the version a record must still have. Beside a
/// `version`, a `revision` is the record's own label, as a document's is.
fn is_version(schema: &Value, field: &str) -> bool {
    match leaf(field) {
        "version" | "expected_version" | "expected_revision" => true,
        "revision" => {
            let parent = field.rsplit_once('.').map_or("", |(parent, _)| parent);
            let beside = &node(schema, parent)["properties"]["version"];
            beside.is_null()
        }
        _ => false,
    }
}
/// Whether `field` can only mean a record of `kind` made by `source`. An ID is
/// a bare number: in a field for another kind it would name a wrong record
/// that exists, so anything unsure is refused.
fn takes(schema: &Value, key: &str, field: &str, source: &str, kind: &str) -> bool {
    let annotated = &node(schema, field)["x-bilibi-reference"];
    if annotated.is_string() {
        return annotated == kind;
    }
    let name = leaf(field);
    if source.starts_with("core.")
        && CORE_IDS.iter().any(|(id, core)| {
            *core == kind
                && name
                    .strip_suffix(id)
                    .is_some_and(|rest| rest.is_empty() || rest.ends_with('_'))
        })
    {
        return true;
    }
    // `sales.order.create`, then `sales.order.confirm` with its `id`.
    if let (Some((noun, _)), Some((made, "create"))) =
        (key.rsplit_once('.'), source.rsplit_once('.'))
    {
        if noun == made && matches!(field, "id" | "record_id") {
            return true;
        }
    }
    // A new `finance.payables.vendor`, then `vendor_id` in the same module.
    let module = module(key);
    let record = leaf(kind);
    module == self::module(source)
        && name.strip_suffix("_id").is_some_and(|named| {
            named == record
                || record
                    .strip_prefix(leaf(module))
                    .and_then(|rest| rest.strip_prefix('_'))
                    == Some(named)
        })
}
/// `finance.payables` of `finance.payables.bill.create`.
fn module(key: &str) -> &str {
    key.match_indices('.')
        .nth(1)
        .map_or(key, |(at, _)| &key[..at])
}
/// How this step's links can be previewed, or a refusal, before any preview,
/// that says what to do instead. `at` prefixes the field path
/// (`operations[3].input` in a review).
pub(crate) fn supported(
    registry: &Registry,
    registered: &RegisteredOperation,
    owner: &dyn WriteHandler,
    input: &Value,
    references: &PlanReferences,
    at: &str,
) -> Result<Linked> {
    let accepted = owner.accepts_references();
    if references
        .0
        .iter()
        .all(|(field, link)| accepted.contains(&(field.as_str(), link.kind)))
    {
        return Ok(Linked::ByOwner);
    }
    let key = registered.definition.key;
    let stages = owner.prepares_input(input) || owner.prepares_preview_input(input);
    for (field, link) in &references.0 {
        let Link { step, kind, .. } = link;
        let version = *kind == VERSION;
        if version && is_version(&registered.input, field) && !link.same_record {
            return Err(crate::invalid(
                &join(at, field),
                format!("`{field}` can take the version from step {step} only when this step names the same record. Name it with {{\"$ref\":\"{step}.id\"}} or the ID step {step} uses, or save step {step} first, then read this record for its version."),
            ));
        }
        let fits = if version {
            is_version(&registered.input, field)
        } else {
            accepted.contains(&(field.as_str(), *kind))
                || takes(&registered.input, key, field, &link.source, kind)
        };
        let message = if fits && !link.same_record {
            format!("`kind` differs from step {step}'s, so its new record is not the one `{field}` would name here. Use the same `kind`, or use the ID of a record of this `kind`.")
        } else if !fits && version {
            format!("a version can go only into a version field, not `{field}`.")
        } else if !fits {
            let fields = accepts(registry, registered, &registered.public_input());
            let fields = fields
                .as_object()
                .map(|fields| {
                    fields
                        .iter()
                        .map(|(field, kind)| match kind.as_str() {
                            Some(VERSION) => format!("`{field}` (a version)"),
                            kind => format!("`{field}` (a new {})", kind.unwrap_or("record")),
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|fields| !fields.is_empty())
                .map_or(String::new(), |fields| {
                    format!(" It takes links in {}.", fields.join(", "))
                });
            format!("`{field}` of `{key}` cannot use the new {kind} from step {step}.{fields} Save step {step} first, then use its ID here, or send this step without the link.")
        } else if stages || !link.runs_ahead {
            format!("Bilibi cannot check this step before step {step} is saved. Save step {step} first, then send this step with its result.")
        } else {
            continue;
        };
        return Err(crate::invalid(&join(at, field), message));
    }
    Ok(Linked::RunAhead)
}
/// A step's links, when they need the earlier steps' real records
/// ([`Linked::RunAhead`]).
pub(crate) fn waiting(
    registry: &Registry,
    registered: &RegisteredOperation,
    owner: &dyn WriteHandler,
    operations: &[PlannedOperation],
    index: usize,
) -> Result<Option<PlanReferences>> {
    let links = collect(registry, operations, index)?;
    let input = &operations[index].input;
    let waits = !links.is_empty()
        && supported(registry, registered, owner, input, &links, "")? == Linked::RunAhead;
    Ok(waits.then_some(links))
}
/// Take a step's [`WriteHandler::lock_before_plan`]. A step that waits for an
/// earlier one still holds links: when the hook cannot read one, the step takes
/// its locks at its own commit.
pub(crate) async fn lock_before_plan(
    owner: &dyn WriteHandler,
    tx: &tokio_postgres::Transaction<'_>,
    scope: &Scope,
    input: &Value,
    waiting: Option<&PlanReferences>,
) -> Result<()> {
    match owner.lock_before_plan(tx, scope, input).await {
        Err(crate::Error::InvalidInput(errors))
            if waiting.is_some_and(|links| errors.keys().any(|field| links.contains(field))) =>
        {
            Ok(())
        }
        other => other,
    }
}
/// The fields of a write that take a link, for `describe`: each names the kind
/// of new record it takes (`N.id`), or `version` (`N.version`).
pub(crate) fn accepts(
    registry: &Registry,
    registered: &RegisteredOperation,
    input: &Value,
) -> Value {
    fn walk(schema: &Value, path: &str, visit: &mut dyn FnMut(&str, &Value)) {
        if literal_object(schema) {
            return;
        }
        for (name, child) in schema["properties"].as_object().into_iter().flatten() {
            let path = join(path, name);
            match child["type"].as_str() {
                Some("object") => walk(child, &path, visit),
                Some("array") => {
                    let path = join(&path, "0");
                    visit(&path, &child["items"]);
                    walk(&child["items"], &path, visit);
                }
                _ => visit(&path, child),
            }
        }
    }
    let Handler::SafeWrite(owner) = registered.definition.handler else {
        return Value::Null;
    };
    let key = registered.definition.key;
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (field, kind) in owner.accepts_references() {
        if node(input, field).is_null() {
            continue;
        }
        fields
            .entry((*field).to_owned())
            .and_modify(|kinds| *kinds = format!("{kinds} or {kind}"))
            .or_insert_with(|| (*kind).to_owned());
    }
    // The module's own creations, its `create` for this noun first.
    let mut siblings: Vec<(&str, &str)> = registry
        .operations
        .values()
        .filter(|source| module(source.definition.key) == module(key))
        .filter_map(|source| match source.definition.handler {
            Handler::SafeWrite(owner) => Some((source.definition.key, owner.creates()?.kind)),
            _ => None,
        })
        .collect();
    siblings.sort_unstable_by_key(|(source, _)| {
        (
            source.rsplit_once('.').map(|(noun, _)| noun)
                != key.rsplit_once('.').map(|(noun, _)| noun),
            *source,
        )
    });
    walk(input, "", &mut |path, schema| {
        if !matches!(schema["type"].as_str(), Some("integer" | "string")) {
            return;
        }
        let kind = if is_version(input, path) {
            Some(VERSION)
        } else {
            schema["x-bilibi-reference"]
                .as_str()
                .or_else(|| {
                    CORE_IDS
                        .iter()
                        .map(|(_, kind)| *kind)
                        .find(|kind| takes(input, key, path, "core.record.create", kind))
                })
                .or_else(|| {
                    siblings.iter().find_map(|(source, kind)| {
                        takes(input, key, path, source, kind).then_some(*kind)
                    })
                })
        };
        if let Some(kind) = kind {
            let field = path.replace(".0", "[]");
            fields.entry(field).or_insert_with(|| kind.to_owned());
        }
    });
    if fields.is_empty() {
        return Value::Null;
    }
    json!(fields)
}
/// The version the record of a committed step has, from the owner's answer:
/// beside the created ID, else at the top or on its `record`. Owners call it
/// `version` or `revision`; one that has both is read by the name of `field`.
fn version<'a>(record: &'a Value, field: &str) -> Option<&'a Value> {
    let names = if field.ends_with("revision") {
        ["revision", "version"]
    } else {
        ["version", "revision"]
    };
    let result = &record["result"]["result"];
    let beside = record["created"]["id_pointer"]
        .as_str()
        .and_then(|pointer| pointer.rsplit_once('/'))
        .and_then(|(parent, _)| result.pointer(parent));
    [beside, Some(result), result.get("record")]
        .into_iter()
        .flatten()
        .flat_map(|object| names.map(|name| &object[name]))
        .find(|value| usable(value))
}
fn usable(value: &Value) -> bool {
    value.as_i64().is_some_and(|n| n > 0) || value.as_str().is_some_and(|s| !s.is_empty())
}
/// The kind and ID of each new record `resolved` got from its links.
pub(crate) fn created_ids<'a>(
    resolved: &Value,
    references: &'a PlanReferences,
) -> Vec<(&'a str, i64)> {
    references
        .0
        .iter()
        .filter(|(_, link)| link.kind != VERSION)
        .filter_map(|(path, link)| Some((leaf(link.kind), at(resolved, path)?.as_i64()?)))
        .collect()
}
fn at<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.')
        .try_fold(value, |value, segment| match segment.parse::<usize>() {
            Ok(index) => value.get(index),
            Err(_) => value.get(segment),
        })
}
/// A record an earlier step made only inside this preview.
struct Named<'a> {
    id: String,
    kind: &'a str,
    label: String,
    /// The paths of this step that link to it.
    fields: Vec<&'a str>,
    page: Option<String>,
}
impl Named<'_> {
    fn has_id(&self, value: &Value) -> bool {
        match value {
            Value::Number(number) => number.to_string() == self.id,
            Value::String(text) => *text == self.id,
            _ => false,
        }
    }
    /// Whether `name` under `parent` holds this record's ID. Another table can
    /// hold a record of the same number, so the name must match as well.
    fn is(&self, subject: &str, parent: &str, name: &str, value: &Value) -> bool {
        let kind = leaf(self.kind);
        let linked = |name: &str| self.fields.iter().any(|path| leaf(path) == name);
        self.has_id(value)
            && if matches!(name, "id" | "record_id") {
                let noun = leaf(subject);
                let own = self
                    .fields
                    .iter()
                    .any(|path| matches!(*path, "id" | "record_id"))
                    || kind == noun
                    || kind.ends_with(&format!("_{noun}"));
                (own && matches!(parent, "" | "result" | "before" | "after" | "record"))
                    || parent == kind
                    || self
                        .fields
                        .iter()
                        .any(|path| leaf(path).strip_suffix("_id") == Some(parent))
            } else {
                name.strip_suffix("_id") == Some(kind) || linked(name)
            }
    }
    fn is_page(&self, link: &str) -> bool {
        self.page.as_deref().is_some_and(|page| {
            link.match_indices(page).any(|(start, _)| {
                matches!(
                    link[start + page.len()..].chars().next(),
                    None | Some('/' | '?' | '#')
                )
            })
        })
    }
}
/// Replace the numbers of records that exist only inside a preview by words
/// naming their step, so nobody reads or stores an ID that is rolled back, and
/// drop the links to their pages.
pub(crate) fn name_links(
    value: &mut Value,
    key: &str,
    registry: &Registry,
    references: &PlanReferences,
    committed: &[Value],
) {
    let made: Vec<Named<'_>> = committed
        .iter()
        .enumerate()
        .filter_map(|(index, record)| {
            let kind = record["created"]["kind"].as_str()?;
            let pointer = record["created"]["id_pointer"].as_str()?;
            let id = record["result"]["result"]
                .pointer(pointer)
                .filter(|id| usable(id))?;
            let id = id.as_str().map_or_else(|| id.to_string(), str::to_owned);
            let step = index + 1;
            let page = record["key"]
                .as_str()
                .and_then(|key| registry.operations.get(key))
                .and_then(|registered| match registered.definition.handler {
                    Handler::SafeWrite(owner) => owner.page(),
                    _ => None,
                })
                .filter(|page| page.route.contains("{id}"))
                .map(|page| page.route.replace("{id}", &id));
            Some(Named {
                kind,
                label: format!("the new {kind} (step {step})"),
                fields: references
                    .0
                    .iter()
                    .filter(|(_, link)| link.step == step && link.kind != VERSION)
                    .map(|(path, _)| path.as_str())
                    .collect(),
                page,
                id,
            })
        })
        .collect();
    fn walk(subject: &str, parent: &str, value: &mut Value, made: &[Named<'_>]) {
        match value {
            Value::Object(object) => {
                object.retain(|name, value| {
                    !(matches!(name.as_str(), "path" | "url")
                        && value
                            .as_str()
                            .is_some_and(|link| made.iter().any(|new| new.is_page(link))))
                });
                for (name, value) in object {
                    match made.iter().find(|new| new.is(subject, parent, name, value)) {
                        Some(new) => *value = json!(new.label),
                        None => walk(subject, name, value, made),
                    }
                }
            }
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| walk(subject, parent, item, made)),
            _ => (),
        }
    }
    walk(subject(key), "", value, &made);
}
/// Resolve only the declared created ID or the record's version, never an
/// arbitrary result path.
/// `schema` is the step's input schema: a field typed string receives the
/// ID as text, as a concrete ID would be written there.
pub(crate) fn resolve(schema: &Value, input: &Value, committed: &[Value]) -> Result<Value> {
    resolve_field("", schema, input, committed)
}
fn resolve_field(path: &str, schema: &Value, input: &Value, committed: &[Value]) -> Result<Value> {
    if literal_object(schema) {
        return Ok(input.clone());
    }
    Ok(match input {
        Value::Object(object) if object.contains_key("$ref") => {
            let (step, part) =
                parse(input).ok_or_else(|| crate::invalid(path, "invalid reference"))?;
            let record = committed
                .get(step - 1)
                .ok_or_else(|| crate::invalid(path, "missing earlier result"))?;
            if record["result"].is_null() {
                let refused = &record["refused"];
                if refused.is_null() {
                    return Err(crate::invalid(
                        path,
                        format!("this step waits for step {step}, which Bilibi cannot run ahead. Save step {step} first, then send this step with its result."),
                    ));
                }
                let said = refused["reason"]
                    .as_str()
                    .or_else(|| refused["message"].as_str())
                    .map(|said| format!(": {said}"))
                    .unwrap_or_default();
                return Err(crate::invalid(
                    path,
                    format!("this step waits for step {step}, which is refused{said}{} Fix step {step} first.", if said.ends_with('.') { "" } else { "." }),
                ));
            }
            let id = match part {
                Part::Version => version(record, leaf(path)).ok_or_else(|| {
                    crate::invalid(
                        path,
                        format!("step {step} does not answer with a version. Save step {step} first, then read its record for the version."),
                    )
                })?,
                Part::Id => {
                    let pointer = record["created"]["id_pointer"]
                        .as_str()
                        .ok_or_else(|| crate::invalid(path, "step did not create a record"))?;
                    record["result"]["result"]
                        .pointer(pointer)
                        .filter(|id| usable(id))
                        .ok_or_else(|| {
                            crate::invalid(path, "owner did not return the declared created ID")
                        })?
                }
            };
            match (schema["type"].as_str(), id) {
                (Some("string"), Value::Number(number)) => Value::String(number.to_string()),
                _ => id.clone(),
            }
        }
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| {
                    Ok((
                        key.clone(),
                        resolve_field(
                            &join(path, key),
                            &schema["properties"][key],
                            value,
                            committed,
                        )?,
                    ))
                })
                .collect::<Result<_>>()?,
        ),
        Value::Array(array) => Value::Array(
            array
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    resolve_field(
                        &join(path, &index.to_string()),
                        &schema["items"],
                        value,
                        committed,
                    )
                })
                .collect::<Result<_>>()?,
        ),
        scalar => scalar.clone(),
    })
}
/// What this write may share a plan with, for `describe`; null when anything.
/// `Plans::check_operation_mix` refuses the rest.
pub(crate) fn plan_with(registered: &RegisteredOperation) -> Value {
    let Handler::SafeWrite(owner) = registered.definition.handler else {
        return Value::Null;
    };
    let key = registered.definition.key;
    if owner.requires_single_step_plan() {
        json!("nothing: plan it alone")
    } else if owner.requires_homogeneous_plan() {
        let mut keys = vec![key];
        keys.extend(
            owner
                .plan_companions()
                .iter()
                .filter(|other| **other != key),
        );
        json!(format!("only {}", keys.join(", ")))
    } else if owner.requires_single_owner_plan() {
        json!(format!("only writes of {}", owner.owner()))
    } else {
        Value::Null
    }
}
pub(crate) fn creation(handler: &Handler) -> Value {
    match handler {
        Handler::SafeWrite(owner) => json!(owner.creates()),
        _ => Value::Null,
    }
}
