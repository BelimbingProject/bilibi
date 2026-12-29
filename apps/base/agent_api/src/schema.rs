//! This is the deliberately small
//! input-schema dialect. Unknown keywords fail
//! discovery; unknown input fields fail dispatch unless explicitly permitted.
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::BTreeMap;

pub type FieldErrors = BTreeMap<String, Vec<String>>;
const MAX_DEPTH: usize = 32;

/// Removes schema-marked write-only fields before an input is persisted or
/// returned. The owner still receives the original input for preview/commit.
pub(crate) fn scrub_write_only(schema: &Value, value: &mut Value) {
    if schema["type"] == "array" {
        if let Some(items) = value.as_array_mut() {
            for item in items {
                scrub_write_only(&schema["items"], item);
            }
        }
        return;
    }
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let Some(properties) = schema["properties"].as_object() else {
        return;
    };
    for (key, child) in properties {
        if child["writeOnly"] == true {
            object.remove(key);
        } else if let Some(value) = object.get_mut(key) {
            scrub_write_only(child, value);
        }
    }
}

/// Sanitizes an operation input for dry-run responses: removes schema-marked
/// `writeOnly` fields and any undeclared fields outside open objects
/// (`additionalProperties: true`), while preserving declared fields (including
/// `$ref` objects on scalar fields and invalid values) so reviewers and agents
/// can inspect what caused a refusal.
pub(crate) fn scrub_input(schema: &Value, value: &mut Value) {
    match schema["type"].as_str() {
        Some("array") => {
            if let Some(items) = value.as_array_mut() {
                for item in items {
                    scrub_input(&schema["items"], item);
                }
            }
        }
        Some("object") => {
            let Some(object) = value.as_object_mut() else {
                return;
            };
            let open = schema["additionalProperties"] == true;
            let properties = schema["properties"].as_object();
            if !open {
                object.retain(|key, _| properties.is_some_and(|props| props.contains_key(key)));
            }
            if let Some(properties) = properties {
                for (key, child) in properties {
                    if child["writeOnly"] == true {
                        object.remove(key);
                    } else if let Some(value) = object.get_mut(key) {
                        scrub_input(child, value);
                    }
                }
            }
        }
        _ => {}
    }
}

/// The input's own required fields that declare a default.
fn required_defaults(schema: &Value) -> impl Iterator<Item = (&str, &Value)> {
    schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| {
            let name = name.as_str()?;
            Some((name, schema["properties"][name].get("default")?))
        })
}

/// Whether `input` leaves out a required field that declares a default.
pub(crate) fn lacks_default(schema: &Value, input: &Value) -> bool {
    input
        .as_object()
        .is_some_and(|input| required_defaults(schema).any(|(name, _)| !input.contains_key(name)))
}

/// Fills each required field `input` leaves out with its declared default, as
/// Bulk Data does for a row. A value that was sent is never replaced, and an
/// optional field stays out: its owner decides what leaving it out means.
pub(crate) fn fill_defaults(schema: &Value, input: &mut Value) {
    if let Some(input) = input.as_object_mut() {
        for (name, default) in required_defaults(schema) {
            input
                .entry(name.to_owned())
                .or_insert_with(|| default.clone());
        }
    }
}

pub fn check(schema: &Value) -> Result<(), String> {
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err("input must be an object schema".into());
    }
    check_node(schema, 0, false)
}
/// `{"true": {"label", "description"}, "false": {...}}` on a boolean: what
/// each answer means, named for the person choosing it. Presentation only.
fn check_boolean_labels(kind: &str, labels: &Value) -> Result<(), String> {
    const SHAPE: &str = "x-bilibi-boolean-labels needs a boolean field and {\"true\":{\"label\",\"description\"},\"false\":{...}} with a label of 1-40 and a description of at most 300 characters";
    let object = labels
        .as_object()
        .filter(|_| kind == "boolean")
        .ok_or(SHAPE)?;
    if object.len() != 2 {
        return Err(SHAPE.into());
    }
    for answer in ["true", "false"] {
        let choice = object.get(answer).and_then(Value::as_object).ok_or(SHAPE)?;
        let label = choice.get("label").and_then(Value::as_str).ok_or(SHAPE)?;
        let description = choice
            .get("description")
            .and_then(Value::as_str)
            .ok_or(SHAPE)?;
        if choice.len() != 2
            || label.trim().is_empty()
            || label.chars().count() > 40
            || description.chars().count() > 300
        {
            return Err(SHAPE.into());
        }
    }
    Ok(())
}
fn check_node(node: &Value, depth: usize, array_item: bool) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("schema is too deeply nested".into());
    }
    let object = node.as_object().ok_or("schema must be an object")?;
    if array_item && object.is_empty() {
        // An empty schema `{}` inside an array (`items: {}`) accepts any JSON
        // value, validated by the receiving contract (e.g. tabular cells).
        return Ok(());
    }
    let kind = node
        .get("type")
        .and_then(Value::as_str)
        .ok_or("schema needs type")?;
    let keywords: &[&str] = match kind {
        "object" => &["properties", "required", "additionalProperties", "nullable"],
        "string" => &["enum", "maxLength", "format", "nullable"],
        "integer" | "number" => &["enum", "minimum", "maximum", "nullable"],
        "boolean" => &["nullable"],
        "array" => &["items", "nullable"],
        _ => return Err(format!("unknown schema type {kind}")),
    };
    if let Some(reference) = node.get("x-bilibi-field") {
        let field = reference
            .as_str()
            .and_then(bilibi_ui::record_field)
            .ok_or("unknown record field vocabulary reference")?;
        let expected = field.schema();
        for key in [
            "type",
            "title",
            "format",
            "x-bilibi-picklist",
            "x-bilibi-personal-data",
        ] {
            if node.get(key) != expected.get(key) {
                return Err(format!(
                    "{} disagrees with vocabulary {} ({key})",
                    field.id, field.vocabulary
                ));
            }
        }
        // A particular operation may accept fewer of the owner's choices (e.g. creation).
        if let Some(values) = expected.get("enum").and_then(Value::as_array) {
            if node
                .get("enum")
                .and_then(Value::as_array)
                .is_none_or(|actual| {
                    actual.is_empty() || actual.iter().any(|value| !values.contains(value))
                })
            {
                return Err(format!(
                    "{} disagrees with vocabulary choices",
                    field.vocabulary
                ));
            }
        }
    } else if node.get("x-bilibi-personal-data").is_some() {
        return Err("personal-data metadata needs a record field reference".into());
    }
    for key in object.keys() {
        if ![
            "type",
            "title",
            "description",
            "writeOnly",
            "x-bilibi-reference",
            "x-bilibi-picklist",
            "x-bilibi-money",
            "x-bilibi-review-verbatim",
            "x-bilibi-literal-json",
            "x-bilibi-review-textarea",
            "x-bilibi-review-preserve-empty",
            "x-bilibi-boolean-labels",
            "x-bilibi-field",
            "x-bilibi-personal-data",
            "x-bilibi-headers",
            "x-bilibi-import-exclude",
            "default",
        ]
        .contains(&key.as_str())
            && !keywords.contains(&key.as_str())
        {
            return Err(format!("unknown {kind} keyword {key}"));
        }
    }
    if let Some(headers) = node.get("x-bilibi-headers") {
        let valid = matches!(kind, "string" | "integer" | "number" | "boolean")
            && headers.as_array().is_some_and(|headers| {
                !headers.is_empty()
                    && headers.iter().all(|header| {
                        header.as_str().is_some_and(|header| {
                            !header.trim().is_empty() && header.chars().count() <= 60
                        })
                    })
            });
        if !valid {
            return Err(
                "x-bilibi-headers needs a non-empty list of 1-60 character names on a scalar field"
                    .into(),
            );
        }
    }
    if let Some(default) = node.get("default") {
        let matches_kind = match kind {
            "string" => default.is_string(),
            "integer" => default.as_i64().is_some() || default.as_u64().is_some(),
            "number" => default.is_number(),
            "boolean" => default.is_boolean(),
            _ => false,
        };
        if !matches_kind {
            return Err("default must be a value of the field's type".into());
        }
    }
    if node.get("x-bilibi-literal-json").is_some_and(|literal| {
        literal != true
            || kind != "object"
            || node["additionalProperties"] != true
            || node["properties"]
                .as_object()
                .is_some_and(|fields| !fields.is_empty())
    }) {
        return Err("x-bilibi-literal-json requires an open object and true".into());
    }
    if node.get("x-bilibi-review-verbatim").is_some_and(|fields| {
        kind != "object"
            || fields.as_array().is_none_or(|fields| {
                fields.is_empty()
                    || fields
                        .iter()
                        .any(|field| field.as_str().is_none_or(str::is_empty))
            })
    }) {
        return Err("x-bilibi-review-verbatim needs a list of field names on an object".into());
    }
    if node
        .get("x-bilibi-import-exclude")
        .is_some_and(|value| value != true)
    {
        return Err("x-bilibi-import-exclude must be true".into());
    }
    if node
        .get("x-bilibi-review-textarea")
        .is_some_and(|value| kind != "string" || value != true || node["writeOnly"] == true)
    {
        return Err("x-bilibi-review-textarea needs true on a non-secret string".into());
    }
    if node
        .get("x-bilibi-review-preserve-empty")
        .is_some_and(|value| kind != "string" || value != true || node["writeOnly"] == true)
    {
        return Err("x-bilibi-review-preserve-empty needs true on a non-secret string".into());
    }
    if node
        .get("writeOnly")
        .is_some_and(|value| kind != "string" || !value.is_boolean())
    {
        return Err("writeOnly requires a string field and a boolean".into());
    }
    for key in ["x-bilibi-reference", "x-bilibi-picklist"] {
        if let Some(value) = node.get(key) {
            if !matches!(kind, "integer" | "string")
                || value
                    .as_str()
                    .is_none_or(|text| text.is_empty() || text.len() > 255)
            {
                return Err(format!("{key} needs a scalar field and a non-empty key"));
            }
        }
    }
    if node
        .get("x-bilibi-money")
        .is_some_and(|value| kind != "string" || value != true)
    {
        return Err("x-bilibi-money requires an exact decimal string field and true".into());
    }
    if let Some(labels) = node.get("x-bilibi-boolean-labels") {
        check_boolean_labels(kind, labels)?;
    }
    for key in ["title", "description"] {
        if node.get(key).is_some_and(|v| !v.is_string()) {
            return Err(format!("{key} must be text"));
        }
    }
    if node
        .get("nullable")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err("nullable must be boolean".into());
    }
    if kind == "object" {
        if node
            .get("additionalProperties")
            .is_some_and(|v| !v.is_boolean())
        {
            return Err("additionalProperties must be boolean".into());
        }
        let properties = match node.get("properties") {
            Some(v) => v.as_object().ok_or("properties must be an object")?.clone(),
            None => Default::default(),
        };
        for (key, child) in &properties {
            if let Some(field) = child
                .get("x-bilibi-field")
                .and_then(Value::as_str)
                .and_then(bilibi_ui::record_field)
            {
                if key != field.id {
                    return Err(format!("property {key} refers to field {}", field.id));
                }
            }
            check_node(child, depth + 1, false)?;
        }
        if let Some(required) = node.get("required") {
            let required = required.as_array().ok_or("required must be an array")?;
            let mut seen = std::collections::BTreeSet::new();
            for name in required {
                let name = name.as_str().ok_or("required names must be strings")?;
                if !properties.contains_key(name) || !seen.insert(name) {
                    return Err("required names must be unique declared properties".into());
                }
            }
        }
    }
    if kind == "array" {
        check_node(
            node.get("items").ok_or("array needs items")?,
            depth + 1,
            true,
        )?;
    }
    if let Some(values) = node.get("enum") {
        let values = values.as_array().ok_or("enum must be an array")?;
        if values.is_empty() || values.iter().any(|v| !of_type(kind, v)) {
            return Err("enum must contain values of the schema type".into());
        }
    }
    for key in ["minimum", "maximum"] {
        if node.get(key).is_some_and(|v| !of_type(kind, v)) {
            return Err(format!("{key} must have schema's numeric type"));
        }
    }
    if node
        .get("minimum")
        .zip(node.get("maximum"))
        .is_some_and(|(a, b)| compare(a, b) == Some(Ordering::Greater))
    {
        return Err("minimum exceeds maximum".into());
    }
    if node.get("maxLength").is_some_and(|v| v.as_u64().is_none()) {
        return Err("maxLength must be a nonnegative integer".into());
    }
    if node
        .get("format")
        .is_some_and(|v| !matches!(v.as_str(), Some("date" | "date-time" | "email")))
    {
        return Err("unknown string format".into());
    }
    Ok(())
}
fn of_type(kind: &str, v: &Value) -> bool {
    match kind {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        "boolean" => v.is_boolean(),
        _ => false,
    }
}
// Integer schemas must not round IDs or bounds through f64 above 2^53.
fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    if let (Some(a), Some(b)) = (a.as_i64(), b.as_i64()) {
        return Some(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (a.as_u64(), b.as_u64()) {
        return Some(a.cmp(&b));
    }
    if a.is_i64() && b.is_u64() {
        return Some(Ordering::Less);
    }
    if a.is_u64() && b.is_i64() {
        return Some(Ordering::Greater);
    }
    a.as_f64()?.partial_cmp(&b.as_f64()?)
}
pub fn validate(schema: &Value, input: &Value) -> Result<(), FieldErrors> {
    validate_plan(schema, input, &Default::default())
}
const UNKNOWN_FIELD: &str = "is not a field of this operation";
/// The input's fields that `schema` does not have, each with the refusal
/// `validate` gives it. No form shows them, so no person can correct them.
pub(crate) fn unknown_fields(schema: &Value, input: &Value) -> FieldErrors {
    let mut errors = validate(schema, input).err().unwrap_or_default();
    errors.retain(|_, messages| {
        messages.retain(|message| message == UNKNOWN_FIELD);
        !messages.is_empty()
    });
    errors
}
pub(crate) fn validate_plan(
    schema: &Value,
    input: &Value,
    references: &std::collections::BTreeSet<String>,
) -> Result<(), FieldErrors> {
    let mut errors = FieldErrors::new();
    errors_at(schema, input, "", &mut errors, references, false);
    if input
        .get("page_size")
        .and_then(Value::as_u64)
        .is_some_and(|v| v > 100)
    {
        add(&mut errors, "page_size", "must be at most 100".into());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}
fn add(errors: &mut FieldErrors, path: &str, message: String) {
    errors.entry(path.into()).or_default().push(message);
}
fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.into()
    } else {
        format!("{path}.{name}")
    }
}
fn errors_at(
    schema: &Value,
    input: &Value,
    path: &str,
    errors: &mut FieldErrors,
    references: &std::collections::BTreeSet<String>,
    array_item: bool,
) {
    if references.contains(path) {
        if !matches!(schema["type"].as_str(), Some("integer" | "string")) {
            add(errors, path, "a record reference needs an ID field".into());
        }
        return;
    }
    if array_item && schema.as_object().is_some_and(|map| map.is_empty()) {
        return;
    }
    let kind = schema["type"].as_str().unwrap_or("");
    if input.is_null() && schema["nullable"].as_bool() == Some(true) {
        return;
    }
    if !of_type(kind, input) {
        add(errors, path, format!("must be of type {kind}"));
        return;
    }
    if let Some(object) = input.as_object() {
        for (key, value) in object {
            let child = &schema["properties"][key];
            let child_path = join(path, key);
            if child.is_null() && schema["additionalProperties"] == true {
                continue;
            }
            if child.is_null() {
                add(errors, &child_path, UNKNOWN_FIELD.into());
            } else {
                errors_at(child, value, &child_path, errors, references, false);
            }
        }
        if let Some(required) = schema["required"].as_array() {
            for name in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(name) {
                    add(errors, &join(path, name), "is required".into());
                }
            }
        }
    }
    if let Some(items) = input.as_array() {
        for (index, item) in items.iter().enumerate() {
            errors_at(
                &schema["items"],
                item,
                &join(path, &index.to_string()),
                errors,
                references,
                true,
            );
        }
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        if !values.contains(input) {
            add(
                errors,
                path,
                format!(
                    "must be one of the declared values: {}",
                    values
                        .iter()
                        .map(Value::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
    }
    for (key, holds, message) in [
        ("minimum", true, "must be at least"),
        ("maximum", false, "must be at most"),
    ] {
        if let Some(bound) = schema.get(key) {
            if compare(input, bound).is_some_and(|order| {
                if holds {
                    order == Ordering::Less
                } else {
                    order == Ordering::Greater
                }
            }) {
                add(errors, path, format!("{message} {}", schema[key]));
            }
        }
    }
    if let Some(text) = input.as_str() {
        if schema["maxLength"]
            .as_u64()
            .is_some_and(|n| text.chars().count() as u64 > n)
        {
            add(
                errors,
                path,
                format!("must be at most {} characters", schema["maxLength"]),
            );
        }
        let valid = match schema["format"].as_str() {
            Some("date") => text.len() == 10 && text.parse::<jiff::civil::Date>().is_ok(),
            Some("date-time") => text.parse::<jiff::Timestamp>().is_ok(),
            Some("email") => {
                let parts: Vec<_> = text.split('@').collect();
                parts.len() == 2
                    && !parts[0].is_empty()
                    && parts[1]
                        .split_once('.')
                        .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
                    && !text.chars().any(char::is_whitespace)
            }
            _ => true,
        };
        if !valid {
            // The format in words a person reads, never the quoted JSON value.
            let format = match schema["format"].as_str() {
                Some("date") => "date",
                Some("date-time") => "date and time",
                Some("email") => "email address",
                _ => "value",
            };
            add(errors, path, format!("must be a valid {format}"));
        }
    }
}
