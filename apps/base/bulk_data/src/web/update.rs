//! `/updates/{id}`: one bulk update as its company reads it (issue 133): what
//! it sets, on which records, its state and progress, Stop while it works,
//! and each record's result. Live, so it follows the job. It reads like an import run.
use super::{dismiss, held_because, render, view, when, Confirmation, Pages, UPDATES};
use crate::{Outcome, UpdateRun, UpdateState, WriteError};
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_records::{Reference, Resolved};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices,
    list_state::{Filter, ListState, PageCounts, FILTERS_FORM},
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, ActionLink, Alert, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant,
    Card, Cluster, ColumnType, ColumnsOutcome, Fact, Facts, FilterToolbar, FlexRow, FlexTable,
    Header, Html, ListColumns, ListSpec, Pagination, Restricted, SectionHeading, StatusKind,
    TableEmpty, ToolbarControl,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/bulk_data",
    static ROWS = bilibi_table_columns::TableColumns::new("base_bulk_data_update_rows")
        .key(&["update_id", "row_number"])
        .shown(&[("row_number", "row"), ("record_id", "record")])
        .exclude(&[("update_id", "Every row is of the update this page shows")]);
}

const PAGE_SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        filters: BTreeMap::from([(
            "outcome".into(),
            Filter::one_of(&["all", "error", "update", "skip"], "all"),
        )]),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("update row list spec")
});
fn builtins() -> Vec<BuiltinColumn> {
    let mut row = BuiltinColumn::new("row", "#");
    row.kind = ColumnType::Integer;
    vec![
        row,
        BuiltinColumn::new("record", "Record"),
        BuiltinColumn::new("outcome", "Result"),
        BuiltinColumn::new("message", "Why"),
    ]
}

/// The update's state as people read it.
pub(super) fn status(run: &UpdateRun) -> Result<Html> {
    render(match (run.state, run.stopped, run.held) {
        (_, _, true) => Badge::status(BadgeKind::Warning, "Held"),
        (_, true, _) => Badge::status(BadgeKind::Danger, "Stopped"),
        (UpdateState::Resolving, _, _) => Badge::status(BadgeKind::Plain, "Finding records"),
        (UpdateState::Running, _, _) => Badge::status(BadgeKind::Plain, "Updating"),
        (UpdateState::Completed, _, _) => Badge::status(BadgeKind::Success, "Done"),
        (UpdateState::Cancelled, _, _) => Badge::status(BadgeKind::Warning, "Cancelled"),
        (UpdateState::Failed, _, _) => Badge::status(BadgeKind::Danger, "Not started"),
    })
}

/// What the update sets, as people read it.
pub(super) fn sets(bulk: &crate::BulkData, id: &str, field: &str, run: &UpdateRun) -> Result<Html> {
    let mut sets = Html::text(&format!("{field} to "));
    if run.restricted {
        sets.push(&render(Restricted::new(id))?);
    } else {
        sets.push(&Html::text(&shown_value(
            bulk,
            &run.record_type,
            &run.field,
            &run.value,
        )));
    }
    Ok(sets)
}

fn shown_value(bulk: &crate::BulkData, record_type: &str, field: &str, value: &Value) -> String {
    match value {
        Value::String(text) => bulk.choice_label(record_type, field, text),
        Value::Bool(true) => "Yes".into(),
        Value::Bool(false) => "No".into(),
        other => other.to_string(),
    }
}

pub(super) struct UpdatePage {
    pages: Pages,
    id: i64,
    state: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    confirm: bool,
    flash: Option<(StatusKind, String)>,
    framed: bool,
}

impl UpdatePage {
    pub(super) fn new(
        pages: Pages,
        path: &HashMap<String, String>,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let views = pages.views.clone();
        let id = path
            .get("id")
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .ok_or(Error::NotFound)?;
        Ok(Self {
            pages,
            id,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            // columns: ROWS
            columns: KeptColumns::later(
                views.clone(),
                "base-bulk-update-rows",
                ListColumns::mount("bulk-update-rows", builtins()).map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows_changed: true,
            confirm: false,
            flash: None,
            framed,
        })
    }

    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let (run, may_stop, display, results, total) = {
            let object = db.get().await?;
            let client: &tokio_postgres::Client = object;
            let run = pages.bulk.update(client, scope, self.id).await?;
            let may_stop = pages.bulk.may_update_run(client, scope, &run).await?;
            let display = pages.display(client, scope).await?;
            let outcome = Outcome::parse(&self.state.filters["outcome"]);
            let size = self.state.page_size as i64;
            let (mut results, total) = pages
                .bulk
                .update_rows(
                    client,
                    scope,
                    run.id,
                    outcome,
                    self.state.offset() as i64,
                    size,
                )
                .await?;
            // A page past the end, from a stale link or Back, moves to the last.
            let last = (total.max(0) as u64).div_ceil(self.state.page_size);
            if self.state.clamp_to_last_page(last, true) {
                results = pages
                    .bulk
                    .update_rows(
                        client,
                        scope,
                        run.id,
                        outcome,
                        self.state.offset() as i64,
                        size,
                    )
                    .await?
                    .0;
            }
            (run, may_stop, display, results, total)
        };
        // Each record by its name, linked, as the reader may see it.
        let names: HashMap<String, Resolved> = match pages.bulk.record_kind(&run.record_type) {
            Some(kind) => {
                let references: Vec<Reference> = results
                    .iter()
                    .map(|result| Reference::new(kind, result.record_id.as_str()))
                    .collect();
                pages
                    .records
                    .resolve(db, scope, &references)
                    .await?
                    .into_iter()
                    .map(|resolved| (resolved.reference.id.clone(), resolved))
                    .collect()
            }
            None => HashMap::new(),
        };
        let label = pages.bulk.label(&run.record_type).to_owned();
        let mut parts = vec![render(Header {
            title: Html::text(&format!("Bulk update of {label}")),
            subtitle: "",
            title_actions: status(&run)?,
            actions: render(BackLink {
                href: UPDATES,
                id: "bulk-update-back",
                title: "Back to bulk updates",
                class: "",
            })?,
        })?];
        let field = pages.bulk.field_label(&run.record_type, &run.field);
        let noun = label.to_lowercase();
        let chosen = match (run.selection, run.records) {
            ("selected", Some(n)) => format!("{n} ticked {noun}"),
            ("selected", None) => format!("The ticked {noun}"),
            (_, Some(n)) => format!("{n} {noun} matching the list's filters"),
            (_, None) => format!("Every one of the {noun} matching the list's filters"),
        };
        let mut items = vec![
            Fact {
                title: "Records",
                id: "bulk-update-records",
                value: Html::text(&chosen),
            },
            Fact {
                title: "Sets",
                id: "bulk-update-sets",
                value: sets(&pages.bulk, "bulk-update-sets-value", field, &run)?,
            },
            Fact {
                title: "Started",
                id: "bulk-update-started",
                value: when(&display, "bulk-update-started-at", run.created_at)?,
            },
        ];
        if let Some(finished) = run.finished_at {
            items.push(Fact {
                title: "Finished",
                id: "bulk-update-finished",
                value: when(&display, "bulk-update-finished-at", finished)?,
            });
        }
        parts.push(render(Card {
            id: "bulk-update-facts",
            body: render(Facts {
                id: "bulk-update-facts-list",
                items,
            })?,
            ..Card::default()
        })?);
        let records = run.records.unwrap_or(0);
        let note = match run.state {
            _ if run.held => Some((
                StatusKind::Warning,
                format!(
                    "This run is waiting because {}. Resume it to continue, or cancel it.",
                    held_because(run.hold_reason.as_deref())
                ),
            )),
            _ if run.stopped => Some((StatusKind::Warning, format!("Stopped after {} of {records} records. Stop this update and start again for the rest.", run.progress))),
            UpdateState::Resolving => Some((StatusKind::Info, "Finding the records, once, with the version each has now. This page follows along; you can leave it.".to_owned())),
            UpdateState::Running => Some((StatusKind::Info, format!("{} of {records} records done. This page follows along; you can leave it. The person running it gets a notice when it ends.", run.progress))),
            UpdateState::Failed => Some((StatusKind::Error, run.error.clone().unwrap_or_default())),
            UpdateState::Cancelled if run.records.is_none() => Some((StatusKind::Warning, "Stopped early. Nothing was changed.".to_owned())),
            UpdateState::Cancelled => Some((StatusKind::Warning, format!("Stopped after {} of {records} records. Records already updated stay and are listed below.", run.progress))),
            UpdateState::Completed => None,
        };
        if let Some((kind, text)) = note {
            let mut body = render(Alert {
                kind,
                id: "bulk-update-progress",
                class: "",
                body: Html::text(&text),
            })?;
            if run.state.working() && may_stop {
                if run.held {
                    body.push(&render(Cluster {
                        parts: vec![
                            render(Button {
                                variant: ButtonVariant::Primary,
                                id: "bulk-update-resume",
                                button_type: "button",
                                event: "resume_update",
                                working: "Resuming…",
                                body: Html::text("Resume"),
                                ..Button::default()
                            })?,
                            render(Button {
                                variant: ButtonVariant::Danger,
                                id: "bulk-update-stop",
                                button_type: "button",
                                event: "request_cancel",
                                body: Html::text("Cancel update"),
                                ..Button::default()
                            })?,
                        ],
                    })?);
                } else {
                    body.push(&render(Button {
                        id: "bulk-update-stop",
                        button_type: "button",
                        event: "request_cancel",
                        body: Html::text("Stop update"),
                        ..Button::default()
                    })?);
                }
            }
            parts.push(render(Card {
                id: "bulk-update-working",
                body,
                ..Card::default()
            })?);
        }
        parts.push(
            self.results(db, scope, &run, &results, &names, total)
                .await?,
        );
        if self.confirm && run.state.working() {
            parts.push(render(Confirmation {
                id: "bulk-update-cancel-confirm",
                consequence: "Stop this bulk update?",
                detail:
                    "Records already updated stay and are listed. The rest are left as they are.",
                confirm: "Stop",
                working: "Stopping…",
                confirm_event: "cancel_update",
                cancel_event: "dismiss_confirm",
            })?);
        } else {
            self.confirm = false;
        }
        view("bulk-update-detail", &self.flash, parts)
    }

    async fn results(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        run: &UpdateRun,
        results: &[crate::UpdateRow],
        names: &HashMap<String, Resolved>,
        total: i64,
    ) -> Result<Html> {
        if self.rows_changed {
            self.columns
                .load(results, |row: &crate::UpdateRow| row.row.to_string());
        }
        let mut html = render(SectionHeading {
            title: "Results",
            id: "bulk-update-results-heading",
            description: "What happened to each record.",
            ..SectionHeading::default()
        })?;
        let count = |n: i64| Html::text(&n.to_string());
        html.push(&render(Card {
            id: "bulk-update-counts",
            body: render(Facts {
                id: "bulk-update-counts-list",
                items: vec![
                    Fact {
                        title: "Updated",
                        id: "bulk-update-count-update",
                        value: count(run.counts.update),
                    },
                    Fact {
                        title: "Already set",
                        id: "bulk-update-count-skip",
                        value: count(run.counts.skip),
                    },
                    Fact {
                        title: "Not updated",
                        id: "bulk-update-count-error",
                        value: count(run.counts.error),
                    },
                ],
            })?,
            ..Card::default()
        })?);
        let form = self.state.filters_form();
        html.push(&render(FilterToolbar::new(
            "bulk-update-results-filters",
            vec![ToolbarControl::select(
                "bulk-update-results-outcome",
                "outcome",
                "Filter by result",
                &form["outcome"],
                choices(&[
                    ("All records", "all"),
                    ("Not updated", "error"),
                    ("Updated", "update"),
                    ("Already set", "skip"),
                ]),
            )],
        ))?);
        let path = self.pages.bulk.record_path(&run.record_type);
        let mut rows = Vec::with_capacity(results.len());
        for result in results {
            let key = result.row.to_string();
            let badge = match result.outcome {
                Outcome::Update | Outcome::Create => Badge::status(BadgeKind::Success, "Updated"),
                Outcome::Skip => Badge::status(BadgeKind::Neutral, "Already set"),
                Outcome::Action => return Err(Error::Internal),
                Outcome::Error => Badge::status(BadgeKind::Danger, "Not updated"),
            };
            let record = match (names.get(&result.record_id), path) {
                (Some(resolved), _) => {
                    render(resolved.pill(format!("bulk-update-row-record-{key}"), self.framed))?
                }
                (None, Some(path)) => render(ActionLink {
                    id: &format!("bulk-update-row-record-{key}"),
                    icon: "",
                    title: "Open the record",
                    href: &path.replace("{id}", &result.record_id),
                    method: "",
                    body: Html::text(&result.record_id),
                })?,
                (None, None) => Html::text(&result.record_id),
            };
            let mut row = FlexRow::new(key.clone())
                .slot("row", Html::text(&key))
                .slot("record", record)
                .slot("outcome", render(badge)?)
                .slot(
                    "message",
                    Html::text(result.message.as_deref().unwrap_or("")),
                );
            row.dom_id = Some(format!("bulk-update-row-{key}"));
            rows.push(row);
        }
        let counts = PageCounts::new(self.state.page, self.state.page_size, total as u64);
        let keys = results.iter().map(|result| {
            let stored = bilibi_table_columns::composite(&[&run.id, &result.row]);
            (result.row.to_string(), stored)
        });
        ROWS.load_keyed(db, scope, &mut self.columns, keys).await?;
        let mut table =
            FlexTable::new("bulk-update-rows", self.columns.flex_columns(), rows).pagination(
                Pagination::new("bulk-update-rows-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
        table.caption = "Record results";
        table.framed = false;
        if total == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if run.state.working() {
                "No records done yet."
            } else {
                "No records with this result."
            })));
        }
        html.push(&render(Card {
            id: "bulk-update-results",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(html)
    }

    async fn resume(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        let version = {
            let client = db.get().await?;
            self.pages
                .bulk
                .update(&**client, scope, self.id)
                .await?
                .version
        };
        self.flash = match self
            .pages
            .bulk
            .resume_update_in_browser(db, scope, self.id, version)
            .await
        {
            Ok(_) => Some((StatusKind::Success, "Bulk update resumed.".into())),
            Err(WriteError::Invalid(errors)) if errors.contains_key("field") => Some((
                StatusKind::Error,
                "You may not set this field on these records, so you cannot resume this update."
                    .into(),
            )),
            Err(WriteError::Backend(
                error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
            )) => return Err(error),
            Err(WriteError::Access | WriteError::Backend(Error::Forbidden)) => Some((
                StatusKind::Error,
                bilibi_ui::forbidden("resume this update"),
            )),
            Err(_) => Some((
                StatusKind::Error,
                "The update could not be resumed; reload to see its current state.".into(),
            )),
        };
        Ok(())
    }

    async fn cancel(&mut self, db: &mut Db, scope: &Scope, credential: &str) -> Result<()> {
        let version = {
            let client = db.get().await?;
            self.pages
                .bulk
                .update(&**client, scope, self.id)
                .await?
                .version
        };
        let call = Call {
            scope,
            credential,
            service: super::PAGES,
            event: "cancel_update",
            contract: "base.bulk_data.update.cancel",
        };
        let input = json!({"update_id": self.id, "version": version});
        // A stop shows in the badge and the note above the results; only a
        // refusal needs words of its own.
        self.flash = match self.pages.contracts.submit(db, &call, input).await {
            Ok(_) => return Ok(()),
            Err(ContractError::Backend(
                error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
            )) => return Err(error),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                Some((StatusKind::Error, bilibi_ui::forbidden("stop this update")))
            }
            Err(_) => Some((
                StatusKind::Error,
                "The update could not be stopped; it may have just ended. Reload to see.".into(),
            )),
        };
        Ok(())
    }
}

impl LiveState<Scope, Error> for UpdatePage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?
                }
                LiveInput::Event(value) => {
                    let get = |key: &str| value.get(key).and_then(Value::as_str);
                    match get("type").ok_or(Error::Invalid)? {
                        "page" => self.state.put_page(get("page")),
                        FILTERS_FORM => self.state.apply_filters(
                            &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        ),
                        "grid" => match self
                            .columns
                            .handle(
                                request.db,
                                request.scope,
                                &params::string_values_checked(value, params::FIELD_LIMIT)
                                    .map_err(Error::refused)?,
                            )
                            .await
                        {
                            ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                            ColumnsOutcome::Update | ColumnsOutcome::Noop => {
                                self.rows_changed = false
                            }
                        },
                        "request_cancel" => {
                            self.flash = None;
                            self.confirm = true;
                        }
                        "dismiss_confirm" => self.confirm = false,
                        "cancel_update" => {
                            self.confirm = false;
                            self.cancel(request.db, request.scope, request.credential)
                                .await?;
                        }
                        "resume_update" => {
                            self.confirm = false;
                            self.resume(request.db, request.scope).await?;
                        }
                        "clear-flash" => dismiss(&mut self.flash, get("key")),
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![Subscription {
            receiver: self.pages.bulk.subscribe(),
        }]
    }
}
