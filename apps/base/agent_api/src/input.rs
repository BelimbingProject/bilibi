//! Reading an operation's input and refusing it. The registry has already
//! checked the input against the operation's schema, so these readers only
//! settle absent, blank and padded text; a handler never re-checks types.
use crate::{schema::FieldErrors, Error};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::Scope;
use serde_json::Value;

/// Refuse one input field with a message the caller can show.
///
/// Shared helper: `return Err(bilibi_agent_api::invalid("code", "is already taken"));`
pub fn invalid(field: &str, message: impl Into<String>) -> Error {
    Error::InvalidInput(FieldErrors::from([(
        field.to_owned(),
        vec![message.into()],
    )]))
}

/// Read a text input, trimmed; empty when the field is absent or null.
///
/// Shared helper: `let code = bilibi_agent_api::text_field(input, "code");`
pub fn text_field(input: &Value, field: &str) -> String {
    input[field].as_str().unwrap_or_default().trim().to_owned()
}

/// Read an optional text input, trimmed; `None` when absent, null or blank.
///
/// Shared helper: `let note = bilibi_agent_api::optional_text_field(input, "note");`
pub fn optional_text_field(input: &Value, field: &str) -> Option<String> {
    let text = input[field].as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// One field and the reason its value was refused.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FieldError<F = &'static str, M = String> {
    pub field: F,
    pub message: M,
}
impl<F, M> FieldError<F, M> {
    pub fn new(field: impl Into<F>, message: impl Into<M>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
    pub fn new_owned(field: String, message: impl Into<M>) -> Self
    where
        String: Into<F>,
    {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

/// Turn field refusals into the operation's input error, preserving their order per field.
///
/// Shared helper: `return Err(bilibi_agent_api::invalid_fields(errors));`
pub fn invalid_fields<F: Into<String>, M: Into<String>>(
    errors: impl IntoIterator<Item = FieldError<F, M>>,
) -> Error {
    let mut fields = FieldErrors::new();
    for error in errors {
        fields
            .entry(error.field.into())
            .or_default()
            .push(error.message.into());
    }
    Error::InvalidInput(fields)
}

/// Map a missing record to the agent door's not-found refusal.
///
/// Shared helper: `query.await.map_err(bilibi_agent_api::found)?;`
pub fn found(error: bilibi_database::Error) -> Error {
    match error {
        bilibi_database::Error::NotFound => Error::NotFound,
        other => other.into(),
    }
}

/// The company a write that names none goes to; refused when an AI connection's default is withheld for its required sign-in. Use it for every write that falls back to the current company.
///
/// Shared helper: `let company = bilibi_agent_api::default_company(scope)?;`
pub fn default_company(scope: &Scope) -> crate::Result<Option<OrganisationId>> {
    scope
        .default_company()
        .map_err(|withheld| invalid("company_id", withheld.refusal()))
}

/// Read `company_id` from `input`, falling back to `scope.current_company()`.
///
/// Shared helper: `let company_id = bilibi_agent_api::work_company_id(scope, input)?;`
pub fn work_company_id(scope: &Scope, input: &Value) -> crate::Result<i64> {
    match input.get("company_id") {
        Some(value) if !value.is_null() => value
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or_else(|| invalid("company_id", "must be a positive company ID")),
        _ => default_company(scope)?.map(|id| id.get()).ok_or_else(|| {
            invalid(
                "company_id",
                "Pass company_id, or switch to a working company with core.agent.company.switch.",
            )
        }),
    }
}

pub(crate) fn explicit_company_id(input: Option<&Value>) -> Option<i64> {
    input
        .and_then(|value| value.get("company_id"))
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
}

/// The scope a plan step is prepared, previewed and committed on. It reads the
/// input as planned, so a later `$ref` value cannot change the answer between
/// preview and commit.
pub(crate) fn step_scope(scope: &Scope, input: &Value) -> Scope {
    scope.for_step(explicit_company_id(Some(input)).and_then(|id| OrganisationId::new(id).ok()))
}

pub(crate) fn resolved_company_id(scope: &Scope, input: Option<&Value>) -> Option<i64> {
    explicit_company_id(input).or_else(|| scope.current_company().map(|id| id.get()))
}

/// Read a positive record version from an operation input.
///
/// Shared helper: `let version = bilibi_agent_api::version(input)?;`
pub fn version(input: &Value) -> crate::Result<i64> {
    input["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| invalid("version", "must be a positive whole number"))
}

/// Reads typed operation input, accumulating refusals under an optional prefix.
///
/// Shared helper: `let mut reader = bilibi_agent_api::Reader::new(input, "patch");`
pub struct Reader<'a> {
    input: &'a Value,
    prefix: &'a str,
    fields: FieldErrors,
}
impl<'a> Reader<'a> {
    pub fn new(input: &'a Value, prefix: &'a str) -> Self {
        Self {
            input,
            prefix,
            fields: FieldErrors::new(),
        }
    }
    pub fn at(&self) -> &'a Value {
        if self.prefix.is_empty() {
            self.input
        } else {
            &self.input[self.prefix]
        }
    }
    pub fn refuse(&mut self, key: &str, message: impl Into<String>) {
        let path = if self.prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{}.{key}", self.prefix)
        };
        self.fields.entry(path).or_default().push(message.into());
    }
    pub fn present(&self, key: &str) -> bool {
        self.at().get(key).is_some()
    }
    pub fn text(&self, key: &str) -> Option<String> {
        self.at()[key].as_str().map(str::to_owned)
    }
    pub fn clearable_text(&self, key: &str) -> Option<Option<String>> {
        self.text(key).map(|v| (!v.trim().is_empty()).then_some(v))
    }
    pub fn done<T>(self, value: T) -> crate::Result<T> {
        if self.fields.is_empty() {
            Ok(value)
        } else {
            Err(Error::InvalidInput(self.fields))
        }
    }
    pub fn errors(self) -> Error {
        Error::InvalidInput(self.fields)
    }
}
