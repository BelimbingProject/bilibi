//! The approved script card shared by each version on the watcher record page,
//! using a searchable `RecordPicker` over the trigger's Grid table instead of a
//! raw record ID text box.
use super::*;
use crate::definition::Definition;
use crate::store::{WatcherView, Watchers};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{params, PickerHit, RecordPicker, RecordState, RelatedRecord};
use serde_json::Value;
use std::collections::BTreeMap;
use tokio_postgres::GenericClient;

#[derive(Default)]
pub(super) struct ScriptRunner {
    version: Option<i32>,
    table_label: String,
    initial_hits: Vec<PickerHit>,
    states: BTreeMap<(i32, usize), PickerState>,
}

#[derive(Default)]
struct PickerState {
    query: String,
    hits: Option<Vec<PickerHit>>,
    selected: Option<(String, String)>,
}

fn parse_key(raw: &str) -> Option<(i32, usize)> {
    let (v, s) = raw.split_once(':')?;
    let version = v.parse::<i32>().ok()?;
    let script = s.parse::<usize>().ok().filter(|s| *s > 0)?;
    Some((version, script))
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars().take(100) {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

async fn query_trigger_records(
    client: &(impl GenericClient + Sync),
    watchers: &Watchers,
    scope: &Scope,
    trigger_key: &str,
    query: &str,
) -> (String, Vec<PickerHit>) {
    let Some(trigger) = watchers.trigger(trigger_key) else {
        return ("Record".into(), Vec::new());
    };
    let table = trigger.definition.table;
    let Ok(catalog) = bilibi_grid::Catalog::for_scope(client, scope).await else {
        return ("Record".into(), Vec::new());
    };
    let Some(root) = catalog.table(table) else {
        return ("Record".into(), Vec::new());
    };
    let kind_label = root.label().to_owned();
    let Ok(key_expr) = bilibi_grid::scalar_expression(&catalog, table, root.key()) else {
        return (kind_label, Vec::new());
    };
    let label_expr = root
        .decl
        .label_field
        .filter(|field| !catalog.masked(root.id(), field))
        .and_then(|field| bilibi_grid::scalar_expression(&catalog, table, field).ok());
    let display_expr = match label_expr {
        Some(expr) => format!("COALESCE(({expr})::text, '')"),
        None => format!("({key_expr})::text"),
    };
    let sql = format!(
        "SELECT ({key_expr})::text AS id, {display_expr} AS label FROM {} r \
         WHERE $1::bigint IS NOT NULL AND $2::bigint IS NOT NULL AND $3::bigint IS NOT DISTINCT FROM $3::bigint \
           AND ($4::text = '' OR ({display_expr}) ILIKE '%' || $4 || '%' ESCAPE '\\' OR ({key_expr})::text ILIKE '%' || $4 || '%' ESCAPE '\\') \
         ORDER BY ({key_expr})::text DESC LIMIT 20",
        root.scoped_source()
    );
    let company = scope.current_company().map(|c| c.get());
    let pattern = escape_like(query.trim());
    let Ok(explain_row) = client
        .query_one(
            &format!("EXPLAIN (FORMAT JSON) {sql}"),
            &[&scope.tenant(), &scope.user(), &company, &pattern],
        )
        .await
    else {
        return (kind_label, Vec::new());
    };
    let explain: Value = explain_row.get(0);
    if !explain[0]["Plan"]["Total Cost"]
        .as_f64()
        .is_some_and(|cost| cost.is_finite() && cost <= bilibi_grid::MAX_ESTIMATED_COST)
    {
        return (kind_label, Vec::new());
    }
    let Ok(rows) = client
        .query(&sql, &[&scope.tenant(), &scope.user(), &company, &pattern])
        .await
    else {
        return (kind_label, Vec::new());
    };
    let hits = rows
        .into_iter()
        .filter_map(|row| {
            let id: String = row.try_get(0).ok()?;
            let name: String = row.try_get(1).unwrap_or_default();
            let trimmed = name.trim();
            let label = if trimmed.is_empty() || trimmed == id {
                format!("{kind_label} #{id}")
            } else {
                trimmed.to_owned()
            };
            Some(PickerHit {
                value: id,
                label,
                kind_label: kind_label.clone(),
                instant: None,
            })
        })
        .collect();
    (kind_label, hits)
}

pub(super) fn runnable(view: &WatcherView, number: i32) -> Option<Definition> {
    if view.summary.state == WatcherState::Off || view.summary.running != Some(number) {
        return None;
    }
    let version = view.versions.iter().find(|version| version.number == number)?;
    let definition = Definition::parse(&version.definition, &mut Vec::new())?;
    definition.scripts().next()?;
    Some(definition)
}

impl ScriptRunner {
    pub(super) async fn prime(
        &mut self,
        client: &(impl GenericClient + Sync),
        watchers: &Watchers,
        scope: &Scope,
        trigger: &str,
        version: Option<i32>,
    ) {
        if self.version == version {
            return;
        }
        *self = Self::default();
        if let Some(version) = version {
            let (label, hits) = query_trigger_records(client, watchers, scope, trigger, "").await;
            self.version = Some(version);
            self.table_label = label;
            self.initial_hits = hits;
        }
    }

    pub(super) async fn submit(
        &self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        watcher_id: i64,
        value: &Value,
    ) -> Result<(i64, std::result::Result<Value, ContractError>)> {
        let get = |k: &str| value.get(k).and_then(Value::as_str);
        let number = get("version")
            .and_then(|v| v.parse::<i32>().ok())
            .ok_or(Error::Invalid)?;
        let script = get("script")
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or(Error::Invalid)?;
        let subject = self
            .states
            .get(&(number, usize::try_from(script).map_err(|_| Error::Invalid)?))
            .and_then(|state| state.selected.as_ref())
            .map_or("", |(id, _)| id.as_str());
        let call = Call {
            scope,
            credential,
            service: crate::PAGES,
            event: "run_script",
            contract: "base.watchers.script.run",
        };
        let outcome = pages
            .contracts
            .submit(
                db,
                &call,
                json!({"watcher_id": watcher_id, "version": number, "script": script, "subject": subject}),
            )
            .await;
        Ok((script, outcome))
    }

    pub(super) async fn handle(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        watcher_id: i64,
        kind: &str,
        value: &Value,
    ) -> Result<bool> {
        let get = |k: &str| value.get(k).and_then(Value::as_str);
        match kind {
            "script_subject_change" => {
                let version = get("version")
                    .and_then(|v| v.parse::<i32>().ok())
                    .ok_or(Error::Invalid)?;
                let script = get("script")
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|s| *s > 0)
                    .ok_or(Error::Invalid)?;
                let form = params::form_values_checked(value, "run", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let query: String = form
                    .get("subject_search")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(100)
                    .collect();
                let client = db.get().await?;
                let view = pages.watchers.get(&**client, scope, watcher_id).await?;
                if !bilibi_authz::decide(&**client, scope, crate::RUN_SCRIPT)
                    .await?
                    .allowed
                    || runnable(&view, version)
                        .is_none_or(|definition| definition.scripts().nth(script - 1).is_none())
                {
                    return Err(Error::Forbidden);
                }
                if self.states.get(&(version, script)).map_or("", |state| &state.query) == query {
                    return Ok(true);
                }
                let hits = if query.trim().is_empty() {
                    None
                } else {
                    Some(query_trigger_records(
                        &**client,
                        &pages.watchers,
                        scope,
                        &view.summary.trigger,
                        &query,
                    ).await.1)
                };
                let state = self.states.entry((version, script)).or_default();
                state.query = query;
                state.hits = hits;
            }
            "script_subject_pick" => {
                let (version, script) = get("key").and_then(parse_key).ok_or(Error::Invalid)?;
                let record = get("record")
                    .map(str::trim)
                    .filter(|r| !r.is_empty() && r.len() <= 200)
                    .ok_or(Error::Invalid)?;
                let label = self
                    .states
                    .get(&(version, script))
                    .and_then(|s| s.hits.as_ref())
                    .unwrap_or(&self.initial_hits)
                    .iter()
                    .find(|hit| hit.value == record)
                    .map(|hit| hit.label.clone())
                    .ok_or(Error::Invalid)?;
                let state = self.states.entry((version, script)).or_default();
                state.selected = Some((record.to_owned(), label));
                state.query.clear();
                state.hits = None;
            }
            "script_subject_clear" => {
                let (version, script) = get("key").and_then(parse_key).ok_or(Error::Invalid)?;
                if let Some(state) = self.states.get_mut(&(version, script)) {
                    state.selected = None;
                    state.query.clear();
                    state.hits = None;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

pub(super) fn cards(
    runner: &ScriptRunner,
    definition: &crate::definition::Definition,
    dom: &str,
    version: i32,
) -> Result<Html> {
    let mut cards = Html::EMPTY;
    let field_label = if runner.table_label.is_empty() {
        "Record"
    } else {
        runner.table_label.as_str()
    };
    for (index, script) in definition.scripts().enumerate() {
        let number = index + 1;
        let form_id = format!("{dom}-script-{number}-run");
        let picker_id = format!("{form_id}-subject");
        let state = runner.states.get(&(version, number));
        let query = state.map_or("", |s| s.query.as_str());
        let hits = state
            .and_then(|s| s.hits.as_deref())
            .unwrap_or(&runner.initial_hits);
        let selected = state.and_then(|s| {
            let (id, label) = s.selected.as_ref()?;
            let pill = RelatedRecord::new(
                format!("{picker_id}-pill"),
                "",
                id.clone(),
                RecordState::Named {
                    label: label.clone(),
                    href: None,
                },
            );
            Some((id.as_str(), pill))
        });
        let mut fields = Html::EMPTY;
        for hidden in [
            Field::named("version")
                .kind(InputKind::Hidden)
                .value(version.to_string()),
            Field::named("script")
                .kind(InputKind::Hidden)
                .value(number.to_string()),
        ] {
            fields.push(&render(hidden)?);
        }
        fields.push(&render(
            RecordPicker::new(
                &picker_id,
                "run",
                "subject",
                field_label,
                query,
                hits,
                selected,
                ("script_subject_pick", "script_subject_clear"),
                Vec::new(),
            )
            .key(format!("{version}:{number}"))
            .open_on_focus()
            .required()
            .hint(format!(
                "Runs as you and reads: {}.",
                script.fields.join(", ")
            )),
        )?);
        let action = render(Button {
            variant: ButtonVariant::Primary,
            id: &format!("{form_id}-submit"),
            button_type: "submit",
            body: Html::text("Review and run"),
            ..Button::default()
        })?;
        let form = Form {
            id: &form_id,
            event: "script_subject_change",
            change: true,
            body: fields,
            actions: action,
            ..Form::default()
        }
        .submit_event("run_script")
        .map_err(|_| Error::Internal)?;
        let mut run = render(SectionHeading {
            title: &format!("Run {}", script.name),
            id: &format!("{form_id}-heading"),
            ..SectionHeading::default()
        })?;
        run.push(&form);
        cards.push(&render(Card {
            id: &format!("{form_id}-card"),
            role: "region",
            labelledby: &format!("{form_id}-heading"),
            body: run,
            ..Card::default()
        })?);
    }
    Ok(cards)
}
