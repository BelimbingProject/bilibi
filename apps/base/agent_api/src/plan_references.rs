//! Same-plan record links; extends the ordered plans.
//! Only owners declare created records. No guessed IDs or preview writes.
use crate::{Handler, PlannedOperation, Registry, Result};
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
}

/// Owner preview context. Fields remain explicit $ref objects in the input.
/// Owners must accept only the endpoints they can preview without the record,
/// validate all other facts, and leave record proofs to their ordinary commit.
#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub struct PlanReferences(BTreeMap<String, Link>);
impl PlanReferences {
    pub fn contains(&self, field: &str) -> bool {
        self.0.contains_key(field)
    }
    /// The kind of new record `field` links to, when it holds a reference.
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
fn step(value: &Value) -> Option<usize> {
    let text = value
        .as_object()
        .filter(|v| v.len() == 1)?
        .get("$ref")?
        .as_str()?;
    let number = text.strip_suffix(".id")?;
    let step = number.parse::<usize>().ok()?;
    (step > 0 && number == step.to_string()).then_some(step)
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
                let step = step(input).filter(|step| *step <= index)
                    .ok_or_else(|| crate::invalid(path, "use {\"$ref\":\"N.id\"} with a one-based earlier step; forward links and cycles are refused"))?;
                let operation = &operations[step - 1];
                let created = registry
                    .operations
                    .get(operation.key.as_str())
                    .and_then(|registered| match registered.definition.handler {
                        Handler::SafeWrite(owner) => owner.creates(),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        crate::invalid(
                            path,
                            "the referenced step does not declare a created record",
                        )
                    })?;
                links.0.insert(
                    path.into(),
                    Link {
                        step,
                        kind: created.kind,
                        label: format!("the new {} (step {})", created.kind, step),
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
/// Refuse, before any preview, a link `owner` does not declare in
/// [`crate::WriteHandler::accepts_references`], saying what to do instead.
/// `at` prefixes the field path (`operations[3].input` in a review).
pub(crate) fn supported(
    owner: &dyn crate::WriteHandler,
    key: &str,
    references: &PlanReferences,
    at: &str,
) -> Result<()> {
    let accepted = owner.accepts_references();
    for (field, link) in &references.0 {
        if accepted.contains(&(field.as_str(), link.kind)) {
            continue;
        }
        let fix = format!(
            "Save step {} first, then use its ID here, or send this step without the link.",
            link.step
        );
        let message = if accepted.is_empty() {
            format!(
                "`{key}` cannot use the new {} from step {} in the same review. {fix}",
                link.kind, link.step
            )
        } else {
            let fields = accepted
                .iter()
                .map(|(field, kind)| format!("`{field}` (a new {kind})"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "`{key}` can link only {fields} to a record created in the same review, not `{field}` to the new {} from step {}. {fix}",
                link.kind, link.step
            )
        };
        return Err(crate::invalid(&join(at, field), message));
    }
    Ok(())
}
/// Resolve only the declared created ID, never an arbitrary result path.
/// `schema` is the step's input schema: a field typed string receives the
/// ID as text, as a concrete ID would be written there.
pub(crate) fn resolve(schema: &Value, input: &Value, committed: &[Value]) -> Result<Value> {
    if literal_object(schema) {
        return Ok(input.clone());
    }
    Ok(match input {
        Value::Object(object) if object.contains_key("$ref") => {
            let step = step(input).ok_or_else(|| crate::invalid("$ref", "invalid reference"))?;
            let record = committed
                .get(step - 1)
                .ok_or_else(|| crate::invalid("$ref", "missing earlier result"))?;
            let pointer = record["created"]["id_pointer"]
                .as_str()
                .ok_or_else(|| crate::invalid("$ref", "step did not create a record"))?;
            let id = record["result"]["result"]
                .pointer(pointer)
                .filter(|id| {
                    id.as_i64().is_some_and(|n| n > 0) || id.as_str().is_some_and(|s| !s.is_empty())
                })
                .ok_or_else(|| {
                    crate::invalid("$ref", "owner did not return the declared created ID")
                })?;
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
                        resolve(&schema["properties"][key], value, committed)?,
                    ))
                })
                .collect::<Result<_>>()?,
        ),
        Value::Array(array) => Value::Array(
            array
                .iter()
                .map(|value| resolve(&schema["items"], value, committed))
                .collect::<Result<_>>()?,
        ),
        scalar => scalar.clone(),
    })
}
pub(crate) fn creation(handler: &Handler) -> Value {
    match handler {
        Handler::SafeWrite(owner) => json!(owner.creates()),
        _ => Value::Null,
    }
}
