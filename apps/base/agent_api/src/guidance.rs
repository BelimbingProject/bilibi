//! What a refusal tells its caller: why, which field, and what to call next.
//! Every door and every plan step answers through this module, so no refusal
//! leaves an AI with a bare code and another round of guessing.
//!
//! `error` (a door) or `error.code` (a plan step) names the class. Beside it,
//! `next` is one sentence saying what to do and `next_operation` the operation
//! to call, always one this caller may use. An owner steers both by naming an
//! operation key in its own refusal sentence. Only an agent is guided: a page
//! words its own refusals.
use crate::{reach, search, Channels, Error, Handler, RegisteredOperation, Registry};
use bilibi_tenancy::{Channel, Scope};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::GenericClient;

pub(crate) const INVALID: &str = "One of the values sent is not allowed.";
const NOT_FOUND: &str = "The record was not found, or you may not see it.";
const NO_MATCH: &str = "matches no record you may see";
/// Fields named when the owner did not say which one it refused.
const NAMED_FIELDS: usize = 10;
/// The most edits that still read as a mistyped key.
const TYPO_EDITS: usize = 2;
/// The longest key, in bytes, compared with every operation name. A plan takes
/// no longer key either.
const MAX_KEY_BYTES: usize = 255;

/// One operation a caller tried: its key and, when the door still holds it,
/// the input it sent.
#[derive(Clone, Copy)]
pub struct Attempt<'a> {
    pub key: &'a str,
    pub input: Option<&'a Value>,
}

struct Next {
    say: String,
    operation: Option<&'static str>,
}

/// The body a door answers for `error`: its class in `error` and a sentence in
/// `message`. The `/mcp` and `/api/v1` doors share it, so an AI reads the same
/// refusal through both.
pub fn refusal_body(error: &Error) -> Value {
    use bilibi_database::Error as Backend;
    match error {
        Error::InvalidInput(fields) => json!({"error": "invalid_input", "fields": fields}),
        Error::Forbidden | Error::Backend(Backend::Forbidden) => {
            json!({"error": "forbidden", "reason": "missing_capability"})
        }
        Error::PlanRejected(results) => json!({"error": "plan_rejected", "results": results}),
        Error::ReviewRequired { settings_url } => json!({
            "error": "review_required",
            "message": format!("This AI Connect app uses Ask before saving. Show the review to the person, or point them to {settings_url} to choose Save without asking. Only a plan made up entirely of writes that describe marks without_approval needs neither."),
            "settings_url": settings_url,
        }),
        Error::TenantOff => tenant_off(),
        Error::Backend(Backend::Refused(why)) if why == "ai_tenant_off" => tenant_off(),
        Error::Backend(Backend::StepUpRequired { operation, reason }) => {
            bilibi_step_up::refusal(operation, reason)
        }
        Error::Backend(error) if error.is_conflict() => {
            let mut body = json!({"error": "rejected", "reason": "record_changed"});
            if let Some(current_revision) = error.current_revision() {
                body["current_revision"] = current_revision.clone();
            }
            body
        }
        Error::Backend(Backend::Refused(why)) => {
            let reason = if why.trim().is_empty() {
                "Operation was refused."
            } else {
                why.as_str()
            };
            json!({"error": "rejected", "reason": reason, "message": reason})
        }
        Error::Backend(Backend::Invalid) => json!({"error": "invalid_input", "message": INVALID}),
        Error::NotFound | Error::Backend(Backend::NotFound) => {
            json!({"error": "not_found", "message": NOT_FOUND})
        }
        Error::Backend(Backend::UnrecoveredTransaction(message)) => {
            let text = if message.trim().is_empty() {
                "Transaction outcome could not be confirmed."
            } else {
                message.as_str()
            };
            json!({"error": "transaction_unrecovered", "message": text})
        }
        Error::Backend(Backend::Busy) => json!({
            "error": "busy",
            "message": "The server is temporarily busy. Please try again shortly."
        }),
        Error::Backend(_) => json!({
            "error": "temporarily_unavailable",
            "message": "The server could not complete the request due to a temporary storage or internal error."
        }),
        Error::UnknownOperation => {
            json!({"error": "unknown_operation", "message": "No operation has that name."})
        }
        Error::UnknownGuide => {
            json!({"error": "unknown_guide", "message": "No guide has that name."})
        }
        Error::WritesNotEnabled => {
            json!({"error": "writes_not_enabled", "message": "This call cannot run that operation."})
        }
        Error::ChannelNotAllowed => {
            json!({"error": "channel_not_allowed", "message": "This operation is not offered here."})
        }
    }
}

fn tenant_off() -> Value {
    json!({"error": "ai_tenant_off", "error_description": crate::TENANT_OFF_MESSAGE})
}

impl Registry {
    /// Adds `next` and `next_operation` to a door's refusal `body`, and the
    /// fields to check when the owner named none. `attempt` is the one
    /// operation the call was about.
    pub async fn guide_refusal(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        attempt: Attempt<'_>,
        body: &mut Value,
    ) {
        // The commit key comes from the plan, not the operation's schema.
        // Individual plan steps still get guidance for their own input fields.
        if body["error"] == "invalid_input"
            && body["fields"]
                .as_object()
                .is_some_and(|fields| fields.len() == 1 && fields.contains_key("request_key"))
        {
            return;
        }
        let Some(visible) = self.visible(client, scope).await else {
            return;
        };
        let next = visible.next(attempt, body);
        put(body, next);
    }

    /// [`Registry::guide_refusal`] for every refused step of a plan.
    pub(crate) async fn guide_steps(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        operations: &[crate::PlannedOperation],
        results: &mut [Value],
    ) {
        if results.iter().all(|result| result["valid"] != false) {
            return;
        }
        let Some(visible) = self.visible(client, scope).await else {
            return;
        };
        for (result, operation) in results.iter_mut().zip(operations) {
            if result["valid"] != false {
                continue;
            }
            let attempt = Attempt {
                key: &operation.key,
                input: Some(&operation.input),
            };
            let next = visible.next(attempt, &mut result["error"]);
            put(result, next);
        }
    }

    /// `None` for a caller that is no agent, or when reach cannot be read: the
    /// refusal then stands without guidance, never replaced by a storage
    /// failure.
    async fn visible<'a>(
        &'a self,
        client: &(impl GenericClient + Sync),
        scope: &'a Scope,
    ) -> Option<Visible<'a>> {
        if !matches!(scope.channel(), Channel::Api | Channel::Mcp) {
            return None;
        }
        Some(Visible {
            registry: self,
            reach: reach::capabilities(client, scope).await.ok()?,
            scope,
        })
    }
}

fn put(body: &mut Value, next: Option<Next>) {
    let (Some(next), Some(object)) = (next, body.as_object_mut()) else {
        return;
    };
    object.insert("next".into(), json!(next.say));
    if let Some(operation) = next.operation {
        object.insert("next_operation".into(), json!(operation));
    }
}

/// The operations one caller may use now.
struct Visible<'a> {
    registry: &'a Registry,
    reach: BTreeSet<String>,
    scope: &'a Scope,
}

impl Visible<'_> {
    fn allows(&self, operation: &RegisteredOperation) -> bool {
        operation.definition.channels.allows(self.scope.channel())
            && reach::allows(operation.definition.capability, self.scope, &self.reach)
    }

    fn operations(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.registry
            .operations
            .iter()
            .filter(|(_, operation)| self.allows(operation))
            .map(|(key, _)| *key)
    }

    fn reads(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.operations().filter(|key| {
            matches!(
                self.registry.operations[key].definition.handler,
                Handler::Read(_)
            )
        })
    }

    fn next(&self, attempt: Attempt<'_>, refusal: &mut Value) -> Option<Next> {
        let code = refusal["code"]
            .as_str()
            .or_else(|| refusal["error"].as_str())
            .unwrap_or_default()
            .to_owned();
        match code.as_str() {
            "unknown_operation" => return Some(self.unknown_operation(attempt.key, refusal)),
            "unknown_guide" => return Some(self.unknown_guide(attempt.key)),
            "missing_capability" | "forbidden" => {
                // Without a named operation the refusal's `hint` is the next step.
                let operation = self.named(attempt.key, refusal)?;
                return Some(Next {
                    say: format!("Call `{operation}`, then send `{}` again.", attempt.key),
                    operation: Some(operation),
                });
            }
            "invalid_input"
            | "not_found"
            | "rejected"
            | "writes_not_enabled"
            | "channel_not_allowed" => {}
            _ => return None,
        }
        let registered = self.registry.operations.get(attempt.key)?;
        let key = registered.definition.key;
        if let Some(operation) = self.named(key, refusal) {
            return Some(Next {
                say: format!("Call `{operation}`, then send `{key}` again."),
                operation: Some(operation),
            });
        }
        Some(match code.as_str() {
            "writes_not_enabled" => Self::wrong_call(registered),
            "channel_not_allowed" => {
                if let Channels::Only { reason, .. } = registered.definition.channels {
                    refusal["message"] = json!(reason);
                }
                Next {
                    say: "Ask the person to do this in Bilibi.".into(),
                    operation: None,
                }
            }
            "rejected" if refusal["reason"] == "record_changed" => self.changed(key, refusal),
            "rejected"
                if refusal["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with(bilibi_tenancy::ONLY_A_PERSON)) =>
            {
                Next {
                    say: "Ask the person to do this in Bilibi.".into(),
                    operation: None,
                }
            }
            "rejected" => match self.reader(key, &["get", "read", "list"]) {
                Some(read)
                    if !crate::create_operation(key)
                        && attempt
                            .input
                            .is_some_and(|input| names_record(&registered.input, input)) =>
                    Next {
                    say: format!(
                        "Read the record with `{read}`, correct what the reason names, then send `{key}` again."
                    ),
                    operation: Some(read),
                },
                _ => Next {
                    say: format!("Correct what the reason names, then send `{key}` again."),
                    operation: Some(key),
                },
            },
            _ => self.fields(registered, attempt.input, &code, refusal),
        })
    }

    /// An operation the owner named in its own words, other than the refused one.
    fn named(&self, refused: &str, refusal: &Value) -> Option<&'static str> {
        let fields = refusal["fields"].as_object().into_iter().flatten();
        let texts = ["message", "reason", "hint"]
            .into_iter()
            .filter_map(|name| refusal[name].as_str())
            .chain(
                fields
                    .filter_map(|(_, messages)| messages.as_array())
                    .flatten()
                    .filter_map(Value::as_str),
            );
        self.mentioned(texts).find(|key| *key != refused)
    }

    /// The operations `texts` name by key that this caller may use.
    fn mentioned<'a>(
        &'a self,
        texts: impl Iterator<Item = &'a str> + 'a,
    ) -> impl Iterator<Item = &'static str> + 'a {
        texts
            .flat_map(|text| {
                text.split(|c: char| {
                    !(c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
                })
            })
            .map(|word| word.trim_matches(['.', '-']))
            .filter_map(|word| self.registry.operations.get_key_value(word))
            .filter(|(_, operation)| self.allows(operation))
            .map(|(key, _)| *key)
    }

    fn wrong_call(registered: &RegisteredOperation) -> Next {
        let key = registered.definition.key;
        let (say, operation) = match registered.definition.handler {
            Handler::Read(_) => (
                format!("`{key}` only reads: call it with `read`, outside the plan."),
                Some(key),
            ),
            Handler::SafeWrite(_) => (
                format!("`{key}` changes records: send it to `plan`, then `commit`."),
                Some(key),
            ),
            Handler::UnsupportedWrite => ("Ask the person to do this in Bilibi.".into(), None),
        };
        Next { say, operation }
    }

    fn changed(&self, key: &'static str, refusal: &Value) -> Next {
        let with = if refusal["current_revision"].is_null() {
            "send your change with its current version"
        } else {
            "send your change with `current_revision` as its version"
        };
        match self.reader(key, &["get", "read", "list"]) {
            Some(read) => Next {
                say: format!(
                    "The record changed after you read it. Read it again with `{read}`, then {with}."
                ),
                operation: Some(read),
            },
            None => Next {
                say: format!(
                    "The record changed after you read it. Read it again, then {with}."
                ),
                operation: Some(key),
            },
        }
    }

    /// The refused fields, and where their right values come from.
    fn fields(
        &self,
        registered: &RegisteredOperation,
        input: Option<&Value>,
        code: &str,
        refusal: &mut Value,
    ) -> Next {
        let key = registered.definition.key;
        let refused: Vec<String> = refusal["fields"]
            .as_object()
            .into_iter()
            .flat_map(|fields| fields.keys().cloned())
            .collect();
        let to_check = if refused.is_empty() {
            let sent = sent_fields(input);
            let mut suspects = sent.clone();
            // The version only says which state, so it is not what a missing
            // record was looked up by.
            if code == "not_found" {
                suspects.retain(|field| field != "version");
            }
            match suspects.as_slice() {
                [only] => {
                    let why = if code == "not_found" {
                        NO_MATCH
                    } else {
                        "is not allowed"
                    };
                    refusal["fields"] = json!(BTreeMap::from([(only, [why])]));
                }
                _ if sent.is_empty() => {}
                _ => refusal["check_fields"] = json!(sent),
            }
            suspects
        } else {
            refused
        };
        let lookup = to_check
            .iter()
            .find_map(|field| self.lookup(registered, field).map(|read| (field, read)));
        let named = to_check
            .iter()
            .take(NAMED_FIELDS)
            .map(|field| format!("`{field}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let correct = if named.is_empty() {
            format!("Correct the input, then send `{key}` again.")
        } else {
            format!("Correct {named}, then send `{key}` again.")
        };
        match lookup {
            Some((field, read)) => Next {
                say: format!("{correct} `{read}` finds the right `{field}`."),
                operation: Some(read),
            },
            None => Next {
                say: format!("{correct} `describe` shows what it accepts."),
                operation: Some(key),
            },
        }
    }

    /// The read that finds the right value for a field.
    fn lookup(&self, registered: &RegisteredOperation, field: &str) -> Option<&'static str> {
        let key = registered.definition.key;
        let node = node_at(&registered.input, field);
        if node.is_null() {
            return None;
        }
        let name = field
            .rsplit('.')
            .find(|part| part.parse::<usize>().is_err())?;
        let annotated = node["x-bilibi-reference"].as_str();
        let noun = annotated.or_else(|| {
            name.strip_suffix("_ids")
                .or_else(|| name.strip_suffix("_id"))
        });
        let mut sought = vec![name.to_owned()];
        if let Some(noun) = noun {
            sought.extend([format!("{noun}_id"), format!("{noun}_ids")]);
        }
        // A read guessed by noun that takes the sought ID cannot find it.
        let finds = |read: &&str| {
            let takes = &self.registry.operations[read].input["properties"];
            sought.iter().all(|field| takes[field.as_str()].is_null())
        };
        // The read the field's own description names beats a guess by noun. It
        // may take the ID as a filter, but must not need it.
        let needs = |read: &str| {
            self.registry.operations[read].input["required"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|required| sought.iter().any(|field| required == field.as_str()))
        };
        let descriptions = [node, &node["items"]]
            .into_iter()
            .filter_map(|node| node["description"].as_str());
        let described = self.mentioned(descriptions).find(|read| {
            matches!(
                self.registry.operations[read].definition.handler,
                Handler::Read(_)
            ) && *read != key
                && !needs(read)
        });
        if described.is_some() {
            return described;
        }
        if name == "id" {
            return self.reader(key, &["list", "search"]);
        }
        let noun = noun?;
        self.reads()
            .filter(|read| lists(read, noun))
            .filter(finds)
            .min_by_key(|read| (std::cmp::Reverse(shared(key, read)), read.len()))
            .or_else(|| {
                annotated?;
                self.reads().find(|read| *read == "base.records.search")
            })
    }

    /// The read beside `key` that shows the same record, by verb preference.
    fn reader(&self, key: &str, verbs: &[&str]) -> Option<&'static str> {
        let (owner, _) = key.rsplit_once('.')?;
        verbs.iter().find_map(|verb| {
            self.reads().find(|read| {
                *read != key
                    && read
                        .rsplit_once('.')
                        .is_some_and(|(prefix, last)| prefix == owner && last == *verb)
            })
        })
    }

    fn unknown_guide(&self, key: &str) -> Next {
        match self.registry.operations.get_key_value(key) {
            Some((operation, registered)) if self.allows(registered) => Next {
                say: format!("`{operation}` is an operation: call `describe` on it."),
                operation: Some(operation),
            },
            _ => Next {
                say: "Call `search` with a few words from the task to find the right guide.".into(),
                operation: None,
            },
        }
    }

    fn unknown_operation(&self, key: &str, refusal: &mut Value) -> Next {
        refusal["key"] = json!(key);
        refusal["message"] = json!(format!("No operation is named `{key}`."));
        if self.registry.guides.contains_key(key) {
            return Next {
                say: format!("`{key}` is a guide: read it with `guide`."),
                operation: None,
            };
        }
        let (suggestions, meant) = self.nearest(key);
        if !suggestions.is_empty() {
            refusal["did_you_mean"] = json!(suggestions);
        }
        let say = match meant
            .as_ref()
            .map_or(suggestions.as_slice(), std::slice::from_ref)
        {
            [] => "Call `search` with a few words from the task to find the right key.".into(),
            [one] => format!("Did you mean `{one}`? Call `describe` on it to check."),
            many => format!(
                "Did you mean {}? Call `describe` on one to check.",
                many.iter()
                    .map(|key| format!("`{key}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        Next {
            say,
            operation: meant,
        }
    }

    /// Operation names this caller may use, nearest to `key` first, and the
    /// one `key` mistypes when a single name is clearly closest.
    fn nearest(&self, key: &str) -> (Vec<&'static str>, Option<&'static str>) {
        if key.len() > MAX_KEY_BYTES {
            return (Vec::new(), None);
        }
        let mut ranked: Vec<(usize, usize, &'static str)> = self
            .operations()
            .filter_map(|candidate| {
                let edits = edits(key, candidate);
                let typo = if edits <= TYPO_EDITS {
                    edits
                } else {
                    usize::MAX
                };
                let score = similarity(key, candidate);
                (typo != usize::MAX || score > 0).then_some((typo, score, candidate))
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(b.1.cmp(&a.1))
                .then(a.2.matches('.').count().cmp(&b.2.matches('.').count()))
                .then(a.2.cmp(b.2))
        });
        let meant = ranked
            .first()
            .filter(|first| {
                first.0 != usize::MAX && ranked.get(1).is_none_or(|next| next.0 > first.0)
            })
            .map(|first| first.2);
        let suggestions = ranked.into_iter().take(3).map(|(_, _, key)| key).collect();
        (suggestions, meant)
    }
}

/// How many characters must be added, removed or changed to turn `a` into `b`.
fn edits(a: &str, b: &str) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.bytes().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.bytes().enumerate() {
            let changed = diagonal + usize::from(x != y);
            diagonal = row[j + 1];
            row[j + 1] = changed.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

/// How close two dotted operation keys are: shared leading segments count
/// most, then shared words (`companies` is `company`), then a word that
/// contains the wanted last one.
fn similarity(key: &str, candidate: &str) -> usize {
    let wanted: Vec<&str> = key.split('.').collect();
    let offered: Vec<&str> = candidate.split('.').collect();
    let words = search::tokens(key)
        .intersection(&search::tokens(candidate))
        .count();
    let last = wanted.last().copied().unwrap_or_default();
    let near = offered
        .iter()
        .any(|word| word.contains(last) || last.contains(word)) as usize;
    shared(key, candidate) * 10 + words * 3 + near * 5
}

/// How many leading segments two dotted keys share.
fn shared(a: &str, b: &str) -> usize {
    a.split('.')
        .zip(b.split('.'))
        .take_while(|(a, b)| a == b)
        .count()
}

/// Whether read `key` lists records called `noun`: `core.company.list` lists
/// `company`, `finance.ledger.fiscal_year.list` lists `fiscal_year`.
fn lists(key: &str, noun: &str) -> bool {
    key.rsplit_once('.').is_some_and(|(path, verb)| {
        matches!(verb, "list" | "search")
            && path
                .replace(['.', '-'], "_")
                .strip_suffix(noun)
                .is_some_and(|rest| rest.ends_with('_'))
    })
}

fn node_at<'a>(schema: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(schema, |node, part| {
        if part.parse::<usize>().is_ok() && node["type"] == "array" {
            &node["items"]
        } else {
            &node["properties"][part]
        }
    })
}

/// The top-level fields the caller sent.
fn sent_fields(input: Option<&Value>) -> Vec<String> {
    input
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|fields| fields.keys().take(NAMED_FIELDS).cloned())
        .collect()
}

/// Whether `input` names an existing record by its ID. A link to an earlier
/// step's new record does not.
fn names_record(schema: &Value, value: &Value) -> bool {
    match value {
        Value::Object(fields) if !fields.contains_key("$ref") => {
            fields.iter().any(|(name, value)| {
                let schema = &schema["properties"][name];
                let named = name == "id"
                    || name.ends_with("_id")
                    || name.ends_with("_ids")
                    || schema["x-bilibi-reference"].is_string();
                if value.is_object() || (value.is_array() && !named) {
                    names_record(schema, value)
                } else {
                    named && !value.is_null()
                }
            })
        }
        Value::Array(items) => items
            .iter()
            .any(|item| names_record(&schema["items"], item)),
        _ => false,
    }
}
