//! CLI commands for editable write reviews and
//! local plan reference hashing (`input_ref` and `plan_ref`).
use crate::{option, pairs, toon::Doc, Cli, Done, Problem, Reply};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut fields: Vec<(&String, &Value)> = map.iter().collect();
            fields.sort_by(|a, b| a.0.cmp(b.0));
            Value::Object(
                fields
                    .into_iter()
                    .map(|(name, value)| (name.clone(), canonical(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn digest(bound: &Value) -> String {
    Sha256::digest(canonical(bound).to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn input_ref(
    address: &str,
    sign_in: &str,
    operations: &Value,
    request_key: &Value,
) -> String {
    digest(
        &json!({"version":1,"address":address,"sign_in":sign_in,"operations":operations,"review":request_key}),
    )
}

pub(crate) fn plan_ref(
    address: &str,
    sign_in: &str,
    operations: &Value,
    review: &Value,
) -> Result<String, Problem> {
    let request_key = review["request_key"].as_str();
    let review_digest = review["review_digest"].as_str();
    let (Some(request_key), Some(review_digest)) = (request_key, review_digest) else {
        return Err(Problem::new(
            "SERVER_UPGRADE_REQUIRED",
            "Upgrade the server to Bilibi 0.3.0 or later to use reviewed writes with this CLI",
        ));
    };
    Ok(digest(&json!({
        "version": 2,
        "address": address,
        "sign_in": sign_in,
        "operations": operations,
        "request_key": request_key,
        "review_digest": review_digest,
    })))
}

impl Cli {
    pub(crate) async fn review(&mut self, mut args: Vec<String>) -> Done {
        let replaces = option(&mut args, "--replaces")?;
        let mut body = if let Some(file) = option(&mut args, "--file")? {
            if !args.is_empty() {
                return Err(Problem::usage("give --file or one operation, not both"));
            }
            let source = if file == "-" {
                file
            } else {
                format!("@{file}")
            };
            match serde_json::from_str::<Value>(&self.text(&source)?) {
                Ok(list @ Value::Array(_)) => json!({"operations": list}),
                Ok(Value::Object(object))
                    if object.len() == 2
                        && object.contains_key("key")
                        && object.contains_key("entries") =>
                {
                    Value::Object(object)
                }
                _ => {
                    return Err(Problem::usage(
                        "the file must be a JSON list of {\"key\":..,\"input\":{..}} steps or a {\"key\":..,\"entries\":[..]} object",
                    ))
                }
            }
        } else {
            if args.is_empty() {
                return Err(Problem::usage(
                    "name the operation: review <key> [field=value ...] [--replaces <review_id>]",
                ));
            }
            let key = args.remove(0);
            let input = pairs(&args)?;
            json!({"key": key, "entries": [input]})
        };
        if let Some(replaces) = replaces {
            body["replaces"] = json!(replaces);
        }
        let first_key = body
            .get("key")
            .and_then(Value::as_str)
            .or_else(|| body.pointer("/operations/0/key").and_then(Value::as_str))
            .map(str::to_owned);
        let single = body
            .get("entries")
            .and_then(Value::as_array)
            .is_some_and(|list| list.len() == 1)
            || body
                .get("operations")
                .and_then(Value::as_array)
                .is_some_and(|list| list.len() == 1);
        let card = match self.api("/reviews", Some(&body)).await {
            Ok(card) => card,
            Err(problem) => {
                return Err(match first_key {
                    Some(key) if single => self.with_inputs(&key, problem).await,
                    _ => problem,
                })
            }
        };
        let review_id = card
            .get("review_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let review_url = card
            .get("review_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let doc = Doc::default()
            .put("review_id", review_id)
            .put("review_url", review_url)
            .put_some("replaces", card.get("replaces").cloned())
            .help(&[
                format!("Share {review_url} with the person so they can edit and save in Bilibi"),
                wait_command(review_id),
            ]);
        Ok(Reply { doc, raw: card })
    }

    pub(crate) async fn review_status(&self, mut args: Vec<String>) -> Done {
        let wait = option(&mut args, "--wait")?;
        let [id] = args.as_slice() else {
            return Err(Problem::usage("review-status <id> [--wait seconds]"));
        };
        let mut body = json!({"review_id": id});
        if let Some(wait) = wait {
            let seconds = wait
                .parse::<u64>()
                .ok()
                .filter(|n| *n <= 25)
                .ok_or_else(|| Problem::usage("--wait takes a whole number from 0 to 25"))?;
            body["wait_seconds"] = json!(seconds);
        }
        let raw = self
            .api("/reviews/status", Some(&body))
            .await
            .map_err(|mut problem| {
                if problem.code == "NOT_FOUND" {
                    problem.message = "This review is unavailable on this connection".into();
                    problem.help =
                        vec!["Check the review ID and use the sign-in that opened it".into()];
                }
                problem
            })?;
        let mut doc =
            crate::commands::fields(Doc::default(), &raw, &["status", "review_id", "saved_rows"]);
        if matches!(raw["status"].as_str(), Some("open" | "refused")) {
            doc = doc.help(&[wait_command(id)]);
        }
        Ok(Reply { doc, raw })
    }
}

fn wait_command(id: &str) -> String {
    format!("Check the result with `bilibi-axi review-status {id} --wait 25`")
}
