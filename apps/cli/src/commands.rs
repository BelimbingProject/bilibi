//! The commands: each sends one request to the versioned API and prints the
//! answer, with the next commands worth running.
use crate::{flag, now, option, toon::Doc, wire, Cli, Done, Problem, Reply};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

/// The same value with every object's fields in name order, so two spellings
/// of one plan hash alike.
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

/// The ref `plan` prints and `commit` asks back: the whole SHA-256 of what
/// the person reviewed and where. It binds the address and the sign-in the
/// plan was made with, the ordered operations, and the server's review
/// itself (every preview, the company it resolved and the instance), so
/// `commit` goes ahead only when the same sign-in would still get the same
/// review for the operations saved under the ref. The digest is not cut short: a ref that
/// two different plans share must not be findable. The server rechecks every
/// operation when it commits whatever the ref says.
fn plan_ref(address: &str, sign_in: &str, operations: &Value, review: &Value) -> String {
    let bound = json!({
        "version": 1,
        "address": address,
        "sign_in": sign_in,
        "operations": operations,
        "review": review,
    });
    Sha256::digest(canonical(&bound).to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Cli {
    pub(crate) async fn home(&self) -> Done {
        let mut doc = Doc::default().put("bin", "bilibi-axi").put(
            "description",
            "Bilibi's operations from the command line: search, read, and reviewed writes, as the signed-in person.",
        );
        let mut raw = Map::new();
        let saved = match self.name() {
            Some(name) => self.store.load(&name)?,
            None => None,
        };
        let mut help = Vec::new();
        match &saved {
            None => {
                doc = doc.put("sign_in", "none");
                raw.insert("sign_in".into(), json!("none"));
                help.push("Run `bilibi-axi login <address>` to sign in, with the Bilibi's address such as https://bilibi.example.com".to_owned());
            }
            Some(saved) => {
                doc = doc
                    .put("server", saved.server_name.clone())
                    .put("address", saved.origin.clone());
                raw.insert("server".into(), json!(saved.server_name));
                raw.insert("address".into(), json!(saved.origin));
                let state = if saved.refresh_token.is_some() {
                    match self.api("/hello", None).await {
                        Ok(hello) => {
                            let notice = hello.pointer("/instance/notice").cloned();
                            doc = doc.put("sign_in", "signed in").put_some("instance", notice);
                            raw.insert("hello".into(), hello);
                            help.push("Run `bilibi-axi search <words>` to find operations, guides and pages".to_owned());
                            help.push("Run `bilibi-axi read <key> [field=value ...]` to call a read operation".to_owned());
                            help.push("Run `bilibi-axi plan <key> [field=value ...]` to check a write before the person approves it".to_owned());
                            "signed in"
                        }
                        Err(problem) => {
                            doc = doc
                                .put("sign_in", "saved, but the check failed")
                                .put("check", format!("{}: {}", problem.code, problem.message));
                            for (name, value) in problem.detail {
                                doc = doc.put(&name, value);
                            }
                            help.extend(problem.help);
                            "check failed"
                        }
                    }
                } else if let Some(pending) =
                    saved.pending.as_ref().filter(|p| p.expires_at > now())
                {
                    doc = doc
                        .put("sign_in", "waiting for approval")
                        .put("code", pending.user_code.clone())
                        .put("open", pending.link.clone());
                    help.push(
                        "Ask the person to open the link, check the code and approve".to_owned(),
                    );
                    help.push("Run `bilibi-axi login --wait` to finish signing in".to_owned());
                    "waiting for approval"
                } else {
                    doc = doc.put("sign_in", "none");
                    help.push(format!(
                        "Run `bilibi-axi login {}` to sign in",
                        saved.origin
                    ));
                    "none"
                };
                raw.insert("sign_in".into(), json!(state));
            }
        }
        help.push("Run `bilibi-axi --help` for every command".to_owned());
        Ok(Reply {
            doc: doc.help(&help),
            raw: Value::Object(raw),
        })
    }

    pub(crate) async fn hello(&self, args: &[String]) -> Done {
        let path = if args.is_empty() {
            "/hello".to_owned()
        } else {
            format!("/hello?message={}", wire::query(&args.join(" ")))
        };
        let hello = self.api(&path, None).await?;
        let mut doc = Doc::default()
            .put_some("message", hello.get("message").cloned())
            .put_some("server", hello.get("server_name").cloned())
            .put_some("instance", hello.pointer("/instance/notice").cloned());
        for name in [
            "permission",
            "permission_label",
            "today",
            "weekday",
            "user_name",
            "work_company_name",
            "currency",
            "modules",
        ] {
            doc = doc.put_some(name, hello.get(name).cloned());
        }
        Ok(Reply {
            doc: doc.help(&[
                "The connection and the sign-in work; a refusal from another command is about permission or input".to_owned(),
            ]),
            raw: hello,
        })
    }

    pub(crate) async fn search(&self, mut args: Vec<String>) -> Done {
        let full = flag(&mut args, "--full");
        let unavailable = flag(&mut args, "--unavailable");
        let kind = option(&mut args, "--kind")?;
        let limit = option(&mut args, "--limit")?;
        if args.is_empty() {
            return Err(Problem::usage("give the words to search for"));
        }
        let mut path = format!("/search?q={}", wire::query(&args.join(" ")));
        for (name, value) in [("kind", kind), ("limit", limit)] {
            if let Some(value) = value {
                path.push_str(&format!("&{name}={}", wire::query(&value)));
            }
        }
        if unavailable {
            path.push_str("&include_unavailable=true");
        }
        let found = self.api(&path, None).await?;
        if full {
            return Ok(Reply {
                doc: fields(Doc::default(), &found, &["result", "pages"]),
                raw: found,
            });
        }
        let rows = |name: &str| {
            found
                .get(name)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let cell = |row: &Value, name: &str| row.get(name).cloned().unwrap_or(Value::Null);
        let (mut operations, mut guides) = (Vec::new(), Vec::new());
        for row in rows("result") {
            if row.get("type").and_then(Value::as_str) == Some("guide") {
                guides.push(vec![cell(&row, "key"), cell(&row, "title")]);
            } else if unavailable {
                operations.push(vec![
                    cell(&row, "key"),
                    cell(&row, "kind"),
                    cell(&row, "title"),
                    cell(&row, "available"),
                    cell(&row, "reason"),
                ]);
            } else {
                operations.push(vec![
                    cell(&row, "key"),
                    cell(&row, "kind"),
                    cell(&row, "title"),
                ]);
            }
        }
        let pages: Vec<Vec<Value>> = rows("pages")
            .iter()
            .map(|row| vec![cell(row, "title"), cell(row, "url")])
            .collect();
        let mut help = Vec::new();
        if operations.is_empty() && guides.is_empty() && pages.is_empty() {
            help.push("Nothing matched; try other words, or `--unavailable` to include what this account cannot use".to_owned());
        }
        if !operations.is_empty() {
            help.push("Run `bilibi-axi describe <key>` for an operation's inputs".to_owned());
            help.push("Run `bilibi-axi read <key> [field=value ...]` for a read, or `bilibi-axi plan <key> [field=value ...]` for a write".to_owned());
        }
        if !guides.is_empty() {
            help.push("Run `bilibi-axi guide <key>` to read a guide".to_owned());
        }
        let columns: &[&'static str] = if unavailable {
            &["key", "kind", "title", "available", "reason"]
        } else {
            &["key", "kind", "title"]
        };
        Ok(Reply {
            doc: Doc::default()
                .table("operations", columns, operations)
                .table("guides", &["key", "title"], guides)
                .table("pages", &["title", "url"], pages)
                .help(&help),
            raw: found,
        })
    }

    pub(crate) async fn describe(&self, mut args: Vec<String>) -> Done {
        let full = flag(&mut args, "--full");
        let [key] = args.as_slice() else {
            return self.describe_each(&args, full).await;
        };
        let described = self
            .api(&format!("/operations/{}", wire::query(key)), None)
            .await?;
        let kind = described
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let next = if kind == "write" {
            format!("Run `bilibi-axi plan {key} [field=value ...]` to check this write before the person approves it")
        } else {
            format!("Run `bilibi-axi read {key} [field=value ...]` to call it")
        };
        if full {
            return Ok(Reply {
                doc: fields(
                    Doc::default(),
                    &described,
                    &["key", "title", "kind", "summary"],
                )
                .help(&[next]),
                raw: described,
            });
        }
        let Brief {
            head,
            input,
            guides,
        } = brief(&described);
        let doc = head
            .into_iter()
            .fold(Doc::default(), |doc, (name, value)| doc.put(name, value));
        let mut help = vec![next];
        if !guides.is_empty() {
            help.push("Run `bilibi-axi guide <key>` for what the fields mean".to_owned());
        }
        help.push(format!(
            "Run `bilibi-axi describe {key} --full` for the whole schema"
        ));
        Ok(Reply {
            doc: doc
                .table("input", &INPUT_COLUMNS, input)
                .table("guides", &GUIDE_COLUMNS, guides)
                .help(&help),
            raw: described,
        })
    }

    /// Several operations in one request: the fields of each, or its refusal.
    async fn describe_each(&self, keys: &[String], full: bool) -> Done {
        if keys.is_empty() {
            return Err(Problem::usage("give one or more operation keys"));
        }
        let raw = self
            .api(
                &format!("/operations?keys={}", wire::query(&keys.join(","))),
                None,
            )
            .await?;
        let mut answer = raw.clone();
        if !full {
            for entry in answer["results"].as_array_mut().into_iter().flatten() {
                if entry.get("error").is_some() {
                    continue;
                }
                let Brief {
                    head,
                    input,
                    guides,
                } = brief(entry);
                let mut short: Map<String, Value> = head
                    .into_iter()
                    .map(|(name, value)| (name.to_owned(), value))
                    .collect();
                for (name, columns, rows) in [
                    ("input", &INPUT_COLUMNS[..], input),
                    ("guides", &GUIDE_COLUMNS[..], guides),
                ] {
                    if rows.is_empty() {
                        continue;
                    }
                    let rows = rows
                        .into_iter()
                        .map(|row| {
                            let cells = columns.iter().map(|column| (*column).to_owned());
                            Value::Object(cells.zip(row).collect())
                        })
                        .collect();
                    short.insert(name.to_owned(), Value::Array(rows));
                }
                *entry = Value::Object(short);
            }
        }
        let mut help = vec![
            "Run `bilibi-axi read <key> [field=value ...]` for a read, or `bilibi-axi plan <key> [field=value ...]` for a write".to_owned(),
        ];
        if !full {
            help.push("Add `--full` for the whole schemas".to_owned());
        }
        Ok(Reply {
            doc: fields(Doc::default(), &answer, &["results"]).help(&help),
            raw,
        })
    }

    pub(crate) async fn guide(&self, args: &[String]) -> Done {
        let [key] = args else {
            if args.is_empty() {
                return Err(Problem::usage("give one or more guide keys"));
            }
            let guides = self
                .api(
                    &format!("/guides?keys={}", wire::query(&args.join(","))),
                    None,
                )
                .await?;
            return Ok(Reply {
                doc: fields(Doc::default(), &guides, &["results"]),
                raw: guides,
            });
        };
        let guide = self
            .api(&format!("/guides/{}", wire::query(key)), None)
            .await?;
        Ok(Reply {
            doc: fields(Doc::default(), &guide, &["key", "title", "summary"]),
            raw: guide,
        })
    }

    /// An `invalid_input` refusal with the operation's fields beside it, so
    /// the next call can be right without a separate `describe`.
    pub(crate) async fn with_inputs(&self, key: &str, mut problem: Problem) -> Problem {
        if problem.code == "INVALID_INPUT" {
            if let Ok(described) = self
                .api(&format!("/operations/{}", wire::query(key)), None)
                .await
            {
                let rows: Vec<Value> = inputs(&described)
                    .into_iter()
                    .map(|row| json!({"field": row[0], "type": row[1], "required": row[2]}))
                    .collect();
                problem = problem.with("input", Value::Array(rows));
            }
            problem = problem.help(format!(
                "Run `bilibi-axi describe {key}` for what each field means"
            ));
        }
        problem
    }

    pub(crate) async fn read(&mut self, mut args: Vec<String>) -> Done {
        if args.is_empty() {
            return Err(Problem::usage(
                "name the operation: read <key> [field=value ...]",
            ));
        }
        if args.iter().any(|arg| arg == "--file") {
            let reads = self.operations(args)?;
            let answer = self.api("/reads", Some(&json!({"reads": reads}))).await?;
            return Ok(Reply {
                doc: fields(Doc::default(), &answer, &["results"]),
                raw: answer,
            });
        }
        let key = args.remove(0);
        let input = self.input(&mut args)?;
        let path = format!("/operations/{}/call", wire::query(&key));
        match self.api(&path, Some(&json!({"input": input}))).await {
            Ok(answer) => Ok(Reply {
                doc: fields(Doc::default(), &answer, &["result"]),
                raw: answer,
            }),
            Err(problem) => Err(self.with_inputs(&key, problem).await),
        }
    }

    pub(crate) async fn plan(&mut self, args: Vec<String>) -> Done {
        let mut operations = self.operations(args)?;
        let first = operations
            .pointer("/0/key")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let single = operations.as_array().is_some_and(|list| list.len() == 1);
        let mut preview = match self
            .api("/plans", Some(&json!({"operations": operations})))
            .await
        {
            Ok(preview) => preview,
            Err(problem) => {
                return Err(match first {
                    Some(key) if single => self.with_inputs(&key, problem).await,
                    _ => problem,
                })
            }
        };
        let valid = preview
            .get("valid")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut raw = preview.clone();
        let mut doc = Doc::default().put("valid", valid);
        let help = if valid {
            let (address, sign_in) = self.bound_to()?;
            bind(&mut operations, &preview);
            let reference = plan_ref(&address, &sign_in, &operations, &preview);
            let name = self.name().ok_or_else(Self::not_signed_in)?;
            let mut unsaved = Vec::new();
            withheld(&operations, &preview["operations"], "", &mut unsaved);
            let commit = if unsaved.is_empty() {
                "`bilibi-axi commit <ref>`"
            } else {
                "`bilibi-axi commit <ref>` followed by the same operation arguments you gave `plan`, because secret values and file contents are not saved"
            };
            self.store.save_plan(
                &name,
                &reference,
                &json!({"operations": preview["operations"], "withheld": unsaved,
                    "request_key":preview["request_key"],
                    "inputs":plan_ref(&address,&sign_in,&operations,&preview["request_key"])}),
            )?;
            raw["ref"] = json!(reference);
            doc = doc.put("ref", reference);
            let approval = if preview.get("without_approval").is_some() {
                "This needs no approval: do not ask the person first"
            } else {
                "Show the person this whole review, naming the instance, and wait for their explicit approval"
            };
            vec![
                approval.to_owned(),
                format!("Then run {commit}. It is refused as a stale ref if the sign-in or what Bilibi would write has changed since"),
            ]
        } else {
            vec![
                "Nothing can be committed from this plan; correct the refused steps and plan again"
                    .to_owned(),
            ]
        };
        // The command line uses the local ref for every retry.
        if let Some(fields) = preview.as_object_mut() {
            fields.remove("request_key");
        }
        doc = doc.put_some("instance", preview.pointer("/instance/notice").cloned());
        Ok(Reply {
            doc: fields(doc, &preview, &["results"]).help(&help),
            raw,
        })
    }

    pub(crate) async fn commit(&mut self, mut args: Vec<String>) -> Done {
        if args.is_empty() {
            return Err(Problem::usage("give the ref `plan` printed: commit <ref>"));
        }
        let reference = args.remove(0);
        let without_review = flag(&mut args, "--without-review");
        // The person's 2FA code comes on standard input: never an argument,
        // never a variable of the environment.
        let code = if flag(&mut args, "--code-stdin") {
            let text = self.stdin.take().unwrap_or_default();
            let code = text.lines().next().unwrap_or_default().trim().to_owned();
            if code.is_empty() {
                return Err(Problem::usage(
                    "--code-stdin reads the 2FA code from standard input, and nothing was given there",
                ));
            }
            Some(code)
        } else {
            None
        };
        let stale = || {
            Problem::new(
                "STALE_REF",
                "This is not what was reviewed under that ref: there is no such plan here, or the sign-in or what Bilibi would now write has changed. Nothing was written",
            )
            .help("Run `bilibi-axi plan`, show the person the new review, and commit with the ref it prints")
        };
        let name = self.name().ok_or_else(Self::not_signed_in)?;
        let mut plan = self.store.load_plan(&name, &reference)?.ok_or_else(stale)?;
        let saved = plan["operations"].take();
        let unsaved: Vec<&str> = plan["withheld"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let operations = if unsaved.is_empty() {
            if !args.is_empty() {
                return Err(Problem::usage(
                    "commit takes only the ref: the operations are the ones `plan` saved under it",
                ));
            }
            saved
        } else {
            let mut given = if args.is_empty() {
                json!([])
            } else {
                self.operations(args)?
            };
            if unsaved.iter().any(|at| given.pointer(at).is_none()) {
                return Err(missing(&reference, &saved, &unsaved));
            }
            bind(&mut given, &json!({"operations": saved}));
            given
        };
        let (address, sign_in) = self.bound_to()?;
        let key = &plan["request_key"];
        if !key.is_string() || plan["inputs"] != plan_ref(&address, &sign_in, &operations, key) {
            self.store.forget_plan(&name, &reference);
            return Err(stale());
        }
        let mut body = json!({"operations": operations,"request_key":key});
        let mut review = self.api("/plans", Some(&body)).await?;
        if let Some(Value::Object(mut saved)) = review
            .as_object_mut()
            .and_then(|body| body.remove("committed"))
        {
            if let Some(waiting) = review.get_mut("chat_waiting") {
                saved.insert("chat_waiting".into(), waiting.take());
            }
            return Self::committed(Value::Object(saved));
        }
        if review.get("valid").and_then(Value::as_bool) != Some(true) {
            self.store.forget_plan(&name, &reference);
            return Err(Problem::new(
                "PLAN_REJECTED",
                "Bilibi no longer accepts this plan; nothing was written",
            )
            .with(
                "results",
                review.get("results").cloned().unwrap_or_default(),
            )
            .help("Run `bilibi-axi plan` again and show the person the new review"));
        }
        if plan_ref(&address, &sign_in, &operations, &review) != reference {
            self.store.forget_plan(&name, &reference);
            return Err(stale());
        }
        if let Some(code) = code {
            body["step_up_code"] = json!(code);
        }
        if without_review {
            body["without_review"] = json!(true);
        }
        let committed = match self.api("/plans/commit", Some(&body)).await {
            Ok(committed) => committed,
            Err(problem) => {
                if problem.code == "PLAN_REJECTED" {
                    self.store.forget_plan(&name, &reference);
                }
                return Err(problem);
            }
        };
        Self::committed(committed)
    }

    fn committed(committed: Value) -> Done {
        let doc = Doc::default()
            .put("committed", true)
            .put_some("instance", committed.pointer("/instance/notice").cloned());
        let help = if committed["replayed"] == true {
            "Tell the person the change was already saved and include any returned Bilibi links."
        } else {
            "Tell the person what was saved, naming the instance, and include the returned Bilibi links in your reply without waiting to be asked; never invent a URL"
        };
        Ok(Reply {
            doc: fields(
                doc,
                &committed,
                &[
                    "replayed",
                    "tenant_id",
                    "work_company_id",
                    "links",
                    "results",
                ],
            )
            .help(&[help.to_owned()]),
            raw: committed,
        })
    }
}

/// JSON pointers to what was sent and the server's review did not echo:
/// write-only values, which include secrets and file contents.
fn withheld(sent: &Value, shown: &Value, at: &str, found: &mut Vec<String>) {
    let children: Vec<(String, &Value)> = match sent {
        Value::Object(map) => map
            .iter()
            .map(|(name, value)| (name.replace('~', "~0").replace('/', "~1"), value))
            .collect(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, value)| (index.to_string(), value))
            .collect(),
        _ => return,
    };
    for (name, value) in children {
        let at = format!("{at}/{name}");
        match shown.pointer(&format!("/{name}")) {
            Some(shown) => withheld(value, shown, &at, found),
            None => found.push(at),
        }
    }
}

/// The refusal of a commit that did not bring back every unsaved value.
fn missing(reference: &str, saved: &Value, unsaved: &[&str]) -> Problem {
    let needed: Vec<String> = unsaved
        .iter()
        .map(|at| {
            let mut parts = at.split('/').skip(1);
            let step = parts.next().and_then(|index| index.parse::<usize>().ok());
            let field: Vec<&str> = parts.skip(1).collect();
            format!(
                "step {}: {}",
                step.map_or(0, |index| index + 1),
                field.join(".")
            )
        })
        .collect();
    let run = match saved.as_array().map(Vec::as_slice) {
        Some([step]) => format!(
            "bilibi-axi commit {reference} {} field=value ...",
            step["key"].as_str().unwrap_or("<key>")
        ),
        _ => format!("bilibi-axi commit {reference} --file <path>"),
    };
    Problem::new(
        "MISSING_INPUT",
        "Secret values and file contents are not saved with a plan; give them again. Nothing was sent",
    )
    .with("needed", json!(needed))
    .help(format!(
        "Run `{run}` with the same operation arguments you gave `plan`"
    ))
}

/// Adds to each step the values the server's review filled in, so the
/// operations are the ones reviewed. What was given stays as given: the
/// review omits write-only fields.
fn bind(operations: &mut Value, review: &Value) {
    let Some(steps) = operations.as_array_mut() else {
        return;
    };
    for (index, step) in steps.iter_mut().enumerate() {
        let (Some(input), Some(reviewed)) = (
            step.get_mut("input").and_then(Value::as_object_mut),
            review
                .pointer(&format!("/operations/{index}/input"))
                .and_then(Value::as_object),
        ) else {
            continue;
        };
        for (name, value) in reviewed {
            let given = input
                .get(name)
                .is_some_and(|given| given.as_str().is_none_or(|text| !text.trim().is_empty()));
            if !given {
                input.insert(name.clone(), value.clone());
            }
        }
    }
}

/// The fields of a server answer: the named ones first, then the rest that
/// the caller has not printed already. `instance` is left to the caller, who
/// prints its notice.
fn fields(mut doc: Doc, answer: &Value, first: &[&str]) -> Doc {
    let Some(map) = answer.as_object() else {
        return doc.put("result", answer.clone());
    };
    for name in first {
        if let Some(value) = map.get(*name) {
            doc = doc.put(name, value.clone());
        }
    }
    for (name, value) in map {
        if !first.contains(&name.as_str()) && name != "instance" && !doc.has(name) {
            doc = doc.put(name, value.clone());
        }
    }
    doc
}

const INPUT_COLUMNS: [&str; 4] = ["field", "type", "required", "about"];
const GUIDE_COLUMNS: [&str; 2] = ["key", "title"];

/// What `describe` shows of one operation without `--full`.
struct Brief {
    /// The named fields in print order, null and empty ones left out.
    head: Vec<(&'static str, Value)>,
    input: Vec<Vec<Value>>,
    guides: Vec<Vec<Value>>,
}

fn brief(described: &Value) -> Brief {
    let head = [
        "index",
        "key",
        "title",
        "kind",
        "summary",
        "capability",
        "step_up",
        "creates",
        "accepts_links",
        "plan_with",
    ]
    .into_iter()
    .filter_map(|name| {
        let value = described.get(name)?;
        let empty = value.is_null() || value.as_array().is_some_and(Vec::is_empty);
        (!empty).then(|| (name, value.clone()))
    })
    .collect();
    let guides = described
        .get("guides")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|guide| vec![guide["key"].clone(), guide["title"].clone()])
        .collect();
    Brief {
        head,
        input: inputs(described),
        guides,
    }
}

/// One row per input field of a described operation: field, type, required, about.
fn inputs(described: &Value) -> Vec<Vec<Value>> {
    let required: Vec<&str> = described
        .pointer("/input/required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    described
        .pointer("/input/properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, schema)| {
            let mut kind = schema
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some(choices) = schema.get("enum").and_then(Value::as_array) {
                let choices: Vec<String> = choices
                    .iter()
                    .map(|choice| {
                        choice
                            .as_str()
                            .map_or_else(|| choice.to_string(), str::to_owned)
                    })
                    .collect();
                kind = format!("{kind}: {}", choices.join(" | "));
            }
            let about = schema
                .get("description")
                .or_else(|| schema.get("title"))
                .cloned()
                .unwrap_or(Value::Null);
            vec![
                json!(name),
                json!(kind),
                json!(required.contains(&name.as_str())),
                about,
            ]
        })
        .collect()
}
