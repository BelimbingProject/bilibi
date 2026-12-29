//! `/watchers/{id}`: one watcher, the version that awaits approval or runs (with
//! the approval review and Approve through a confirmation), the on/off
//! switch and the latest receipts in words.
use super::words::{effect_reason, observed, reason};
use super::*;
use bilibi_grid::KeptColumns;

bilibi_table_columns::table_columns! { "base/watchers",
    static RUNS = bilibi_table_columns::TableColumns::new("base_watcher_runs")
        .labels(&[
            ("activation_at", "Set for"),
            ("cause_run_id", "Caused by run"),
            ("depth", "Runs before it"),
            ("event_id", "Event"),
            ("event_name", "Event name"),
            ("subject_version", "Record version"),
        ])
        .shown(&[
            ("created_at", "at"),
            ("subject", "record"),
            ("version_id", "version"),
            ("state", "outcome"),
            ("reason", "why"),
        ])
        .exclude(&[
            ("logical_event", "An internal key that stops a second run"),
            ("watcher_id", "Every row is of the watcher this page shows"),
        ]);
}

#[derive(Template)]
#[template(path = "watcher.html")]
struct ShowView<'a> {
    flash: FlashMap<'a>,
    watcher_id: String,
    header: Html,
    summary: Html,
    versions: Vec<Html>,
    runs: Html,
    dialog: Html,
}

fn run_columns() -> Vec<BuiltinColumn> {
    let mut at = BuiltinColumn::new("at", "When");
    at.kind = ColumnType::Datetime;
    vec![
        at,
        BuiltinColumn::new("record", "Record"),
        BuiltinColumn::new("version", "Version"),
        BuiltinColumn::new("outcome", "Outcome"),
        BuiltinColumn::new("why", "Why"),
    ]
}

/// A review message as a sentence: a capital first letter and a full stop.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let mut out: String = chars
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default();
    out.push_str(chars.as_str());
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

fn why(run: &RunView, described: &crate::describe::Described) -> Vec<String> {
    let mut lines: Vec<String> = observed(run).into_iter().collect();
    match run.state.as_str() {
        _ if run.outcomes.get("restricted").is_some() => {
            lines.push("Which conditions held is hidden: you may not read these records.".into());
        }
        "no_match" | "done" | "partial" | "matched" => {
            if let Some(outcomes) = run.outcomes.as_array() {
                for (i, held) in outcomes.iter().enumerate() {
                    let condition = described.conditions.get(i).cloned().unwrap_or_default();
                    lines.push(format!(
                        "{} {condition}",
                        if held.as_bool() == Some(true) {
                            "Held:"
                        } else {
                            "Did not hold:"
                        }
                    ));
                }
            }
            if outcomes_empty(run) && run.state != "no_match" {
                lines.push("No conditions: every event matches.".into());
            }
        }
        _ => {}
    }
    if let Some(code) = &run.reason {
        if code != "action_refused" || run.effects.is_empty() {
            lines.push(reason(code).into());
        }
    }
    for effect in &run.effects {
        let action = if described.scripted {
            effect.operation.clone()
        } else {
            described
                .actions
                .get(effect.position as usize)
                .cloned()
                .unwrap_or_else(|| effect.operation.clone())
        };
        lines.push(match effect.state.as_str() {
            "done" => format!("Did: {action}"),
            _ => {
                let words = effect
                    .result
                    .get("refusal")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        effect
                            .result
                            .get("fields")
                            .and_then(Value::as_object)
                            .map(|fields| {
                                fields
                                    .values()
                                    .flat_map(|v| v.as_array().into_iter().flatten())
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join("; ")
                            })
                    });
                let code = effect.reason.as_deref().unwrap_or("refused");
                match words.filter(|w| !w.is_empty()) {
                    Some(words) => format!("Not done: {action}, {} ({words})", effect_reason(code)),
                    None => format!("Not done: {action}, {}", effect_reason(code)),
                }
            }
        });
    }
    lines
}
fn outcomes_empty(run: &RunView) -> bool {
    run.outcomes.as_array().is_none_or(Vec::is_empty)
}
fn outcome_badge(run: &RunView) -> Result<Html> {
    render(match run.state.as_str() {
        "restricted" => Badge::status(BadgeKind::Plain, "Restricted"),
        "done" => Badge::status(BadgeKind::Success, "Acted"),
        "no_match" => Badge::status(BadgeKind::Neutral, "No match"),
        "partial" => Badge::status(BadgeKind::Warning, "Partly done"),
        "refused" => Badge::status(BadgeKind::Danger, "Refused"),
        _ => Badge::status(BadgeKind::Plain, "Waiting"),
    })
}

/// A pending approval the person asked for and has not yet confirmed.
struct Request {
    number: i32,
}

pub(super) struct Show {
    pages: Pages,
    pub(super) id: i64,
    columns: KeptColumns,
    request: Option<Request>,
    flash: Option<(StatusKind, String)>,
    editor: Option<super::editor::Editor>,
    script_run: super::script_run::ScriptRunner,
}
impl Show {
    pub(super) fn new(pages: Pages, id: i64) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            id,
            // columns: RUNS
            columns: KeptColumns::later(
                views.clone(),
                "base-watcher-runs",
                ListColumns::mount("watcher-runs", run_columns()).map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            request: None,
            flash: None,
            editor: None,
            script_run: super::script_run::ScriptRunner::default(),
        })
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let kind = get("type").ok_or(Error::Invalid)?;
        if self.script_run.handle(kind, value)? {
            return Ok(());
        }
        match kind {
            "clear-flash" => self.flash = None,
            "draft_next" => {
                let client = db.get().await?;
                let view = self.pages.watchers.get(&**client, scope, self.id).await?;
                db.release();
                self.flash = None;
                self.editor = Some(super::editor::Editor::next_version(&view));
            }
            kind if kind.starts_with("draft_") => {
                let call = Call {
                    scope,
                    credential,
                    service: crate::PAGES,
                    event: "draft",
                    contract: "base.watchers.draft",
                };
                if let super::editor::Outcome::Saved { version, .. } = super::editor::Editor::event(
                    db,
                    &mut self.editor,
                    &self.pages,
                    call,
                    kind,
                    value,
                )
                .await?
                {
                    self.flash = Some((
                        StatusKind::Success,
                        format!(
                            "Version {version} is saved. It runs once an administrator approves it."
                        ),
                    ));
                }
            }
            "grid" => {
                self.columns
                    .handle(
                        db,
                        scope,
                        &params::string_values_checked(value, params::FIELD_LIMIT)
                            .map_err(Error::refused)?,
                    )
                    .await;
            }
            "request_approve" => {
                let number = get("value")
                    .and_then(|v| v.parse::<i32>().ok())
                    .ok_or(Error::Invalid)?;
                self.flash = None;
                self.request = Some(Request { number });
            }
            "cancel_approve" => self.request = None,
            "approve" => {
                let Some(request) = self.request.take() else {
                    return Ok(());
                };
                let call = Call {
                    scope,
                    credential,
                    service: crate::PAGES,
                    event: "approve",
                    contract: "base.watchers.approve",
                };
                let outcome = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call,
                        json!({"watcher_id": self.id, "version": request.number}),
                    )
                    .await;
                self.answer(
                    outcome,
                    format!(
                        "Version {} approved. It runs on every new event from now on.",
                        request.number
                    ),
                )?;
            }
            "switch" => {
                let enabled = get("value") == Some("on");
                let call = Call {
                    scope,
                    credential,
                    service: crate::PAGES,
                    event: "switch",
                    contract: "base.watchers.switch",
                };
                let outcome = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call,
                        json!({"watcher_id": self.id, "enabled": enabled}),
                    )
                    .await;
                self.answer(
                    outcome,
                    if enabled {
                        "Watcher switched on. Its approved version runs on new events again.".into()
                    } else {
                        "Watcher switched off. It no longer runs.".into()
                    },
                )?;
            }
            "run_script" => {
                let (script, outcome) = self
                    .script_run
                    .submit(db, &self.pages, scope, credential, self.id, value)
                    .await?;
                self.answer(outcome, format!("Script {script} ran as you."))?;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    fn answer(
        &mut self,
        outcome: std::result::Result<Value, ContractError>,
        done: String,
    ) -> Result<()> {
        match outcome {
            Ok(_) => self.flash = Some((StatusKind::Success, done)),
            Err(ContractError::Backend(
                error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
            )) => return Err(error),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.flash = Some((StatusKind::Error, super::denied()))
            }
            Err(ContractError::InvalidInput(fields)) => {
                let problems: Vec<String> = fields.into_values().flatten().collect();
                self.flash = Some((
                    StatusKind::Error,
                    format!("Nothing changed: {}.", problems.join("; ")),
                ))
            }
            Err(ContractError::Backend(Error::Refused(code))) if code == "watcher_off" => {
                self.flash = Some((
                    StatusKind::Error,
                    "Nothing changed. The watcher is switched off.".into(),
                ))
            }
            Err(ContractError::Backend(Error::Refused(code))) if code == "stale_version" => {
                self.flash = Some((
                    StatusKind::Error,
                    "Nothing changed. That version is not the one running now.".into(),
                ))
            }
            // A script refusal names its reason, as the run receipts do.
            Err(ContractError::Backend(Error::Refused(code))) if code.starts_with("script_") => {
                self.flash = Some((
                    StatusKind::Error,
                    format!("Nothing changed. {}", reason(&code)),
                ))
            }
            Err(_) => {
                self.flash = Some((
                    StatusKind::Error,
                    "The watcher could not be changed; nothing was saved.".into(),
                ))
            }
        }
        Ok(())
    }

    fn version_card(
        &self,
        view: &WatcherView,
        version: &VersionView,
        context: (&DisplayContext, Option<&bilibi_grid::Catalog>),
        review: Option<&crate::Review>,
        running: bool,
        can_approve: bool,
        script: Option<(
            &crate::definition::Definition,
            &super::script_run::PickerResults,
        )>,
    ) -> Result<Html> {
        let (display, labels) = context;
        let watchers = &self.pages.watchers;
        let described = watchers.describe(
            labels,
            &view.summary.trigger,
            &version.definition,
            &version.examples,
        );
        let dom = format!("watcher-version-{}", version.number);
        let description = if running {
            "This is the approved version used when the watcher is on."
        } else if version.approved_at.is_none() {
            "This version will not run until an administrator approves it."
        } else {
            "Approved earlier; another version runs now."
        };
        let actions = if can_approve && version.approved_at.is_none() {
            let ready = review.is_some_and(crate::Review::ok);
            render(Button {
                variant: ButtonVariant::Primary,
                id: &format!("{dom}-approve"),
                button_type: "button",
                event: "request_approve",
                name: "value",
                value: &version.number.to_string(),
                disabled: !ready,
                body: Html::text("Approve…"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        let heading = render(SectionHeading {
            title: &format!("Version {}", version.number),
            id: &format!("{dom}-heading"),
            description,
            actions,
            ..SectionHeading::default()
        })?;
        let matching = if described.matching == "any" {
            "Any of these holds"
        } else {
            "All of these hold"
        };
        let conditions = if described.conditions.is_empty() {
            Html::text("None: every event matches")
        } else {
            let mut html = Html::text(matching);
            html.push(&render(Bullets {
                lines: &described.conditions,
            })?);
            html
        };
        let mut drafted = Html::text(&format!(
            "{}{}, ",
            version.drafted_by,
            if version.drafted_via == "agent" {
                "'s AI bot"
            } else {
                ""
            }
        ));
        drafted.push(&render(InstantCell {
            id: &format!("{dom}-drafted-at"),
            i: instant(display, version.drafted_at),
        })?);
        let mut items = vec![Fact {
            title: "Watch",
            id: "",
            value: Html::text(&view.summary.trigger_title),
        }];
        if let Some(observation) = &described.observation {
            items.push(Fact {
                title: "AI observation",
                id: "",
                value: Html::text(observation),
            });
        }
        items.extend([
            Fact {
                title: "If",
                id: "",
                value: conditions,
            },
            Fact {
                title: "Do",
                id: "",
                value: render(Bullets {
                    lines: &described.actions,
                })?,
            },
            Fact {
                title: "Examples",
                id: "",
                value: render(Lines {
                    lines: &described.examples,
                })?,
            },
        ]);
        if let Some(review) = review.filter(|review| !review.script_examples.is_empty()) {
            items.push(Fact {
                title: "Script example results",
                id: "",
                value: render(Lines {
                    lines: &review.script_examples,
                })?,
            });
        }
        if let Some(words) = &version.explanation {
            items.push(Fact {
                title: "Asked for",
                id: "",
                value: Html::text(words),
            });
        }
        items.push(Fact {
            title: "Drafted",
            id: "",
            value: drafted,
        });
        if let (Some(by), Some(at)) = (&version.approved_by, version.approved_at) {
            let mut approved = Html::text(&format!("{by}, "));
            approved.push(&render(InstantCell {
                id: &format!("{dom}-approved-at"),
                i: instant(display, at),
            })?);
            items.push(Fact {
                title: "Approved",
                id: "",
                value: approved,
            });
        }
        let mut body = heading;
        body.push(&render(Facts {
            id: &format!("{dom}-facts"),
            items,
        })?);
        if let Some((definition, results)) = script {
            body.push(&super::script_run::cards(
                &self.script_run,
                results,
                definition,
                &dom,
                version.number,
            )?);
        }
        if let Some(review) = review.filter(|_| version.approved_at.is_none()) {
            if !review.problems.is_empty() {
                let mut lines: Vec<String> = review
                    .problems
                    .iter()
                    .map(|(_, why)| sentence(why))
                    .collect();
                lines.push("Draft a new version that fixes this; your AI bot can draft it from plain words.".into());
                body.push(&render(Alert {
                    kind: StatusKind::Error,
                    id: &format!("{dom}-problems"),
                    class: "",
                    body: render(Bullets { lines: &lines })?,
                })?);
            }
            if !review.warnings.is_empty() {
                body.push(&render(Alert {
                    kind: StatusKind::Warning,
                    id: &format!("{dom}-warnings"),
                    class: "",
                    body: render(Bullets {
                        lines: &review.warnings,
                    })?,
                })?);
            }
        }
        render(Card {
            id: &dom,
            role: "region",
            labelledby: &format!("{dom}-heading"),
            body,
            ..Card::default()
        })
    }

    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let client = db.get().await?;
        let display = pages.display(client, scope).await?;
        let view = pages.watchers.get(&**client, scope, self.id).await?;
        let can_approve = bilibi_authz::decide(&**client, scope, APPROVE)
            .await?
            .allowed;
        let can_draft = bilibi_authz::decide(&**client, scope, MANAGE)
            .await?
            .allowed;
        let can_run = bilibi_authz::decide(&**client, scope, crate::RUN_SCRIPT)
            .await?
            .allowed;
        let latest = view.versions.first();
        let review = match latest {
            Some(version) if can_approve && version.approved_at.is_none() => Some(
                pages
                    .watchers
                    .review_approval(&**client, scope, self.id, version.number)
                    .await?,
            ),
            _ => None,
        };
        let running = view
            .versions
            .iter()
            .skip(1)
            .find(|v| Some(v.number) == view.summary.running);
        let run_version = |run: &RunView| view.versions.iter().find(|v| v.number == run.version);
        let needs_labels = latest
            .into_iter()
            .chain(running)
            .any(|v| crate::describe::needs_linked_labels(&v.definition, Some(&v.examples)))
            || view.runs.iter().any(|run| {
                matches!(
                    run.state.as_str(),
                    "no_match" | "done" | "partial" | "matched"
                ) && run
                    .outcomes
                    .as_array()
                    .is_some_and(|outcomes| !outcomes.is_empty())
                    && run_version(run)
                        .is_some_and(|v| crate::describe::needs_linked_labels(&v.definition, None))
            });
        let labels = if needs_labels {
            bilibi_grid::Catalog::for_scope(&**client, scope).await.ok()
        } else {
            None
        };
        let labels = labels.as_ref();
        let runnable = view.summary.running.filter(|_| can_run).and_then(|number| {
            super::script_run::runnable(&view, number).map(|definition| (number, definition))
        });
        let picker_results = self
            .script_run
            .results(
                &**client,
                &pages.watchers,
                scope,
                &view.summary.trigger,
                runnable
                    .as_ref()
                    .map(|(number, definition)| (*number, definition)),
            )
            .await;
        let script_for = |number| {
            runnable
                .as_ref()
                .filter(|(running, _)| *running == number)
                .map(|(_, definition)| (definition, &picker_results))
        };
        db.release();
        let header = render(Header {
            title: Html::text(&view.summary.name),
            subtitle: &format!("When {}", view.summary.trigger_title.to_lowercase()),
            actions: {
                let mut actions = Html::EMPTY;
                if can_draft {
                    actions.push(&render(Button {
                        variant: ButtonVariant::Primary,
                        id: "watcher-draft",
                        button_type: "button",
                        event: "draft_next",
                        body: Html::text("Draft next version"),
                        ..Button::default()
                    })?);
                }
                actions.push(&render(bilibi_ui::BackLink {
                    id: "watcher-all",
                    href: INDEX,
                    title: "Back to watchers",
                    ..bilibi_ui::BackLink::default()
                })?);
                actions
            },
            ..Header::default()
        })?;
        let runs_now = match view.summary.state {
            WatcherState::NeedsReview => {
                Html::text("Needs review: draft and approve a new version")
            }
            WatcherState::Draft => Html::text("Not yet: approve a version first"),
            state if can_approve => render(Toggle {
                on: state == WatcherState::On,
                label: "Watcher runs",
                id: "watcher-switch",
                event: "switch",
                name: "value",
                value: if state == WatcherState::On {
                    "off"
                } else {
                    "on"
                },
                disabled: false,
            })?,
            WatcherState::On => Html::text("On"),
            WatcherState::Off => Html::text("Off"),
        };
        let last = match view.summary.last_run {
            Some(at) => render(InstantCell {
                id: "watcher-last-run",
                i: instant(&display, at),
            })?,
            None => Html::text("Not yet"),
        };
        let mut summary_body = render(SectionHeading {
            title: "Watcher",
            id: "watcher-summary-heading",
            ..SectionHeading::default()
        })?;
        summary_body.push(&render(Facts {
            id: "watcher-facts",
            items: vec![
                Fact {
                    title: "Status",
                    id: "",
                    value: state_badge(view.summary.state, view.summary.pending)?,
                },
                Fact {
                    title: "Runs",
                    id: "",
                    value: runs_now,
                },
                Fact {
                    title: "Running version",
                    id: "",
                    value: Html::text(
                        &view
                            .summary
                            .running
                            .map_or_else(|| "None".into(), |n| format!("Version {n}")),
                    ),
                },
                Fact {
                    title: "Last run",
                    id: "",
                    value: last,
                },
            ],
        })?);
        let summary = render(Card {
            id: "watcher-summary",
            role: "region",
            labelledby: "watcher-summary-heading",
            body: summary_body,
            ..Card::default()
        })?;
        let mut versions = Vec::new();
        if let Some(version) = latest {
            let running = view.summary.running == Some(version.number);
            versions.push(self.version_card(
                &view,
                version,
                (&display, labels),
                review.as_ref(),
                running,
                can_approve,
                script_for(version.number),
            )?);
        }
        if let Some(running) = running {
            versions.push(self.version_card(
                &view,
                running,
                (&display, labels),
                None,
                true,
                can_approve,
                script_for(running.number),
            )?);
        }
        let mut rows = Vec::new();
        for run in &view.runs {
            let described = run_version(run).map(|v| {
                pages
                    .watchers
                    .describe(labels, &view.summary.trigger, &v.definition, &v.examples)
            });
            let lines = described.as_ref().map(|d| why(run, d)).unwrap_or_default();
            let id = run.id.to_string();
            let mut row = FlexRow::new(id.clone())
                .slot(
                    "at",
                    render(InstantCell {
                        id: &format!("watcher-run-at-{id}"),
                        i: instant(&display, run.created_at),
                    })?,
                )
                .slot("record", Html::text(&run.subject))
                .slot("version", Html::text(&run.version.to_string()))
                .slot("outcome", outcome_badge(run)?)
                .slot("why", render(Lines { lines: &lines })?);
            row.dom_id = Some(format!("watcher-run-{id}"));
            rows.push(row);
        }
        self.columns.load(&view.runs, |run| run.id.to_string());
        let ids = view.runs.iter().map(|run| run.id);
        RUNS.load(db, scope, &mut self.columns, ids).await?;
        let mut table = FlexTable::new("watcher-runs", self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut table);
        table.caption = "Recent runs";
        table.framed = false;
        if view.runs.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text("No runs yet.")));
        }
        let runs = render(Card {
            id: "watcher-runs-card",
            title: "Recent runs",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        let mut dialog = match &self.request {
            Some(request) => {
                let consequence = format!(
                    "Approve version {} of \u{201c}{}\u{201d}?",
                    request.number, view.summary.name
                );
                let observation = view
                    .versions
                    .iter()
                    .find(|version| version.number == request.number)
                    .and_then(|version| {
                        self.pages
                            .watchers
                            .describe(
                                labels,
                                &view.summary.trigger,
                                &version.definition,
                                &version.examples,
                            )
                            .observation
                    });
                let detail = match observation {
                    None => format!(
                        "From now on it runs each time \u{201c}{}\u{201d}, without AI. A run still waiting for an earlier version will not act.",
                        view.summary.trigger_title
                    ),
                    Some(observation) => format!(
                        "From now on it runs each time \u{201c}{}\u{201d}. {observation} The answer only decides whether the approved actions run. A run still waiting for an earlier version will not act.",
                        view.summary.trigger_title
                    ),
                };
                render(ConfirmDialog {
                    id: "watcher-approve-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: "Approve",
                    working: "Approving…",
                    confirm_event: "approve",
                    cancel_event: "cancel_approve",
                })?
            }
            None => Html::EMPTY,
        };
        if let Some(editor) = &self.editor {
            dialog.push(&editor.dialog(db, &pages, scope).await?);
        }
        ShowView {
            flash: flash_map(&self.flash),
            watcher_id: self.id.to_string(),
            header,
            summary,
            versions,
            runs,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}
impl LiveState<Scope, Error> for Show {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh | LiveInput::Params(_) => {}
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                ..LiveBody::default()
            })
        })
    }
}
