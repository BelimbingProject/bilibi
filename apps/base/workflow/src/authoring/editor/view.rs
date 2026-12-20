//! What the step editor draws from its state.
use super::*;

/// What one render reads beside the definition itself.
struct Read {
    names: Names,
    records: Records,
    version: Option<Document>,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}<div data-shared-ui>{% call feedback::flash_group() %}{% endcall %}{% call ui::page(id="workflow-definition-page") %}{{ header }}{{ stale }}{{ problems }}{{ tabs }}{{ body }}{{ dialog }}{% endcall %}</div>"#,
    ext = "html"
)]
struct View {
    header: Html,
    stale: Html,
    problems: Html,
    tabs: Html,
    body: Html,
    dialog: Html,
}

fn button(id: &str, label: &str, event: &str, variant: ButtonVariant) -> Result<Html> {
    render(Button {
        id,
        event,
        variant,
        button_type: "button",
        body: Html::text(label),
        ..Button::default()
    })
}

/// A submit button with a Cancel beside it, for a dialog's form.
fn actions(id: &str, label: &str) -> Result<Html> {
    let mut actions = button(
        &format!("{id}-cancel"),
        "Cancel",
        "close",
        ButtonVariant::Secondary,
    )?;
    actions.push(&render(Button {
        id: &format!("{id}-submit"),
        variant: ButtonVariant::Primary,
        button_type: "submit",
        body: Html::text(label),
        ..Button::default()
    })?);
    Ok(actions)
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The settings, run rules and paths of one card, as label and value.
fn card_rows(
    document: &Document,
    kinds: &Kinds,
    step: &DocumentStep,
    names: &Names,
) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = kinds
        .get(step.kind.as_str())
        .map(|kind| describe::settings(document, kind, step, names))
        .unwrap_or_default()
        .into_iter()
        .chain(describe::run_rules(step))
        .map(|(label, value)| (label.to_owned(), value))
        .collect();
    if step.depends_on.len() > 1 {
        rows.push((
            "Starts when".into(),
            match step.mode {
                Join::Any => "Any path arrives".into(),
                Join::All => "Every path arrives".into(),
            },
        ));
    }
    rows.extend(
        describe::paths(document, kinds, step)
            .into_iter()
            .map(|(lead, path)| (lead, capitalize(&path))),
    );
    rows
}

fn facts(id: &str, rows: &[(String, String)]) -> Result<Html> {
    let ids: Vec<String> = (0..rows.len()).map(|n| format!("{id}-{n}")).collect();
    render(Facts {
        id: &format!("{id}-facts"),
        items: rows
            .iter()
            .zip(&ids)
            .map(|((title, value), id)| Fact {
                title,
                id,
                value: Html::text(value),
            })
            .collect(),
    })
}

impl Editor {
    async fn read(&self, db: &mut Db, scope: &Scope) -> Result<Read> {
        let mut read = Read {
            names: Names::new(),
            records: Records::new(),
            version: None,
        };
        let Some(definition) = &self.definition else {
            return Ok(read);
        };
        let engine = &self.pages.engine;
        let client = db.get_mut().await?;
        let sql = client.transaction().await?;
        if let Dialog::Version(version) = self.dialog {
            read.version = Some(
                engine
                    .definition_version_in(&sql, scope, self.id, version)
                    .await?,
            );
        }
        let documents: Vec<&Document> = self
            .shown()
            .into_iter()
            .chain(read.version.as_ref())
            .collect();
        read.names = engine
            .record_names_in(&sql, scope, &definition.subject, &documents)
            .await?;
        if let (Dialog::Step(draft), Some(owner)) = (&self.dialog, self.owner()) {
            for field in draft.kind.fields {
                if let super::super::catalogue::StepFieldKind::Record { source } = field.kind {
                    read.records
                        .insert(source, owner.rules.records(&sql, scope, source).await?);
                }
            }
        }
        sql.commit().await?;
        Ok(read)
    }

    fn header(&self, definition: &Definition) -> Result<Html> {
        let mut badges = Html::EMPTY;
        let badge = |kind: BadgeKind, text: &str| render(Badge::status(kind, text));
        match &definition.published {
            Some((version, _)) => badges.push(&badge(
                BadgeKind::Success,
                &format!("Version {version} published"),
            )?),
            None => badges.push(&badge(BadgeKind::Neutral, "Not published")?),
        }
        if self.working.is_some() {
            badges.push(&badge(BadgeKind::Warning, "Draft")?);
        }
        if self.dirty {
            badges.push(&badge(BadgeKind::Warning, "Unsaved changes")?);
        }
        let mut actions = Html::EMPTY;
        let back = BackLink {
            href: INDEX,
            id: "workflow-back",
            title: "Back to workflows",
            ..BackLink::default()
        };
        actions.push(&if self.dirty {
            back.asking("leave_open").map_err(|_| Error::Internal)?
        } else {
            render(back)?
        });
        if let Some(record) = &definition.described {
            actions.push(&render(Button {
                id: "workflow-record",
                href: &record.href,
                body: Html::text("Open record"),
                ..Button::default()
            })?);
        }
        if self.may_manage() && self.owner().is_some() {
            if self.working.is_none() {
                actions.push(&button(
                    "workflow-edit",
                    "Edit",
                    "edit",
                    ButtonVariant::Primary,
                )?);
            } else {
                actions.push(&button(
                    "workflow-save",
                    "Save draft",
                    "save",
                    if self.dirty {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Secondary
                    },
                )?);
                actions.push(&button(
                    "workflow-validate",
                    "Validate",
                    "validate",
                    ButtonVariant::Secondary,
                )?);
                actions.push(&button(
                    "workflow-changes",
                    "Preview changes",
                    "changes",
                    ButtonVariant::Secondary,
                )?);
                if self.held.contains(PUBLISH) {
                    actions.push(&button(
                        "workflow-publish",
                        "Publish",
                        "publish_open",
                        if self.dirty {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Primary
                        },
                    )?);
                }
                actions.push(&button(
                    "workflow-discard",
                    "Discard draft",
                    "discard_open",
                    ButtonVariant::Secondary,
                )?);
            }
        }
        // Last, so its panel opens from the page's right edge.
        if self.held.contains(AUDIT_LIST) {
            actions.push(&render(LivePanelAnchor { id: HISTORY_PANEL })?);
        }
        let title = self.title().unwrap_or_default();
        render(Header {
            title: Html::text(&title),
            // A process with no name of its own is already titled by its key.
            subtitle: if title == definition.key {
                ""
            } else {
                &definition.key
            },
            title_actions: badges,
            actions,
        })
    }

    fn error_summary(&self) -> Result<Html> {
        let mut summary = ErrorSummary::new("workflow-problems").before("publishing");
        for problem in &self.problems {
            let step = problem
                .step
                .as_deref()
                .filter(|key| self.shown().is_some_and(|d| d.step(key).is_some()));
            let target = step.map_or_else(|| "workflow-steps".to_owned(), |k| format!("step-{k}"));
            // Workflow's own checks already open with the step's name, so an
            // agent reads it too; a Domain's or a refused field's may not.
            let mut message = match (step, self.shown()) {
                (Some(key), Some(document))
                    if !problem.message.starts_with(&document.name(key)) =>
                {
                    format!("{}: {}", document.name(key), problem.message)
                }
                _ => problem.message.clone(),
            };
            if !problem.hint.is_empty() {
                message.push(' ');
                message.push_str(&problem.hint);
            }
            summary.push(target, message);
        }
        render(summary)
    }

    /// The numbered cards of `document`, with their buttons when `editing`.
    fn cards(
        &self,
        id: &str,
        document: &Document,
        names: &Names,
        editing: bool,
    ) -> Result<Vec<StepCard>> {
        let kinds = self.kinds();
        let total = document.steps.len();
        let mut cards = Vec::with_capacity(total);
        for (at, step) in document.steps.iter().enumerate() {
            let number = at + 1;
            let kind = kinds.get(step.kind.as_str());
            let card = format!("{id}-{}", step.key);
            let mut actions = Html::EMPTY;
            if editing {
                let icon = |base: IconButton<'_>,
                            event: &str,
                            name: &str,
                            disabled: bool|
                 -> Result<Html> {
                    render(IconButton {
                        id: &format!("{card}-{event}"),
                        event,
                        name,
                        value: &step.key,
                        button_type: "button",
                        disabled,
                        ..base
                    })
                };
                if kind.is_some_and(|k| self.held.contains(k.capability)) {
                    actions.push(&icon(
                        IconButton::edit(&format!("Edit step {number}")),
                        "edit_step",
                        "key",
                        false,
                    )?);
                }
                actions.push(&icon(
                    IconButton::new("arrow-up", &format!("Move step {number} up")),
                    "move_up",
                    "key",
                    at == 0,
                )?);
                actions.push(&icon(
                    IconButton::new("arrow-down", &format!("Move step {number} down")),
                    "move_down",
                    "key",
                    number == total,
                )?);
                actions.push(&icon(
                    IconButton::new("plus", &format!("Add a step after step {number}")),
                    "add_open",
                    "after",
                    false,
                )?);
                actions.push(&icon(
                    IconButton::delete(&format!("Remove step {number}")),
                    "remove",
                    "key",
                    false,
                )?);
            }
            cards.push(StepCard {
                heading: format!("Step {number} of {total}: {}", step.label),
                // A step still called by its kind's name needs no badge.
                badge: match kind {
                    Some(k) if k.label == step.label => String::new(),
                    Some(k) => k.label.to_owned(),
                    None => "Unavailable step".into(),
                },
                body: facts(&card, &card_rows(document, &kinds, step, names))?,
                actions,
                id: card,
            });
        }
        Ok(cards)
    }

    fn steps(&self, read: &Read) -> Result<Html> {
        let editing = self.editing();
        let document = self.shown().filter(|d| !d.steps.is_empty());
        let Some(document) = document else {
            let mut body = Html::text(if editing {
                "This process has no steps yet. "
            } else {
                "This process has no published steps yet. "
            });
            if editing {
                body.push(&render(Button {
                    id: "workflow-add-first",
                    event: "add_open",
                    button_type: "button",
                    body: Html::text("Add step"),
                    ..Button::default()
                })?);
            }
            return render(Card {
                id: "workflow-steps",
                body,
                ..Card::default()
            });
        };
        let mut body = render(StepList {
            id: "workflow-steps",
            label: "Steps",
            steps: self.cards("step", document, &read.names, editing)?,
            announcement: &self.announcement,
        })?;
        if editing {
            let last = document.steps.last().map_or("", |s| s.key.as_str());
            body.push(&render(Button {
                id: "workflow-add",
                event: "add_open",
                name: "after",
                value: last,
                button_type: "button",
                body: Html::text("Add step"),
                ..Button::default()
            })?);
        }
        Ok(body)
    }

    fn versions(
        &mut self,
        definition: &Definition,
        display: &DisplayContext,
    ) -> Result<(Html, usize)> {
        let rows: &[DefinitionVersion] = &definition.versions;
        let page = self.list.paginate(rows);
        let counts = page.counts;
        let shown = page.entries.len();
        self.columns
            .load(page.entries, |row| row.version.to_string());
        let editable = self.may_manage() && self.owner().is_some();
        let mut table_rows = Vec::with_capacity(shown);
        for row in page.entries {
            let version = row.version.to_string();
            let published = when(display, &row.published_at)
                .map_or_else(|| row.published_at.clone(), |at| at.text);
            let mut table_row = FlexRow::new(version.clone())
                .slot("version", Html::text(&format!("Version {version}")))
                .slot("published", Html::text(&published));
            let view = format!("View version {version}");
            table_row.actions = render(IconButton {
                event: "view_version",
                name: "version",
                value: &version,
                button_type: "button",
                ..IconButton::new("eye", &view)
            })?;
            if editable {
                let restore = format!("Restore version {version} to the draft");
                table_row.actions.push(&render(IconButton {
                    event: "restore_open",
                    name: "version",
                    value: &version,
                    button_type: "button",
                    ..IconButton::new("arrow-uturn-left", &restore)
                })?);
            }
            table_rows.push(table_row);
        }
        let mut table = FlexTable::new(
            "workflow-versions-table",
            self.columns.flex_columns(),
            table_rows,
        )
        .pagination(Pagination::new(
            "workflow-versions-pagination",
            counts,
            &PAGE_SIZES,
        ));
        self.columns.apply_to(&mut table);
        table.caption = "Published versions";
        table.framed = false;
        table.actions = true;
        if counts.total_entries == 0 {
            table.empty = Some(bilibi_ui::TableEmpty::Content(Html::text(
                "Nothing has been published yet.",
            )));
        }
        Ok((
            render(Card {
                id: "workflow-versions",
                inner_class: "p-0",
                body: render(table)?,
                ..Card::default()
            })?,
            shown,
        ))
    }

    fn add_dialog(&self) -> Result<Html> {
        let Some(definition) = &self.definition else {
            return Ok(Html::EMPTY);
        };
        let mut offered = Vec::new();
        let mut hidden = Vec::new();
        for kind in self.pages.engine.catalogue(&definition.subject) {
            if !self.held.contains(kind.capability) {
                hidden.push(kind.label);
                continue;
            }
            offered.push(StepCard {
                id: format!("kind-{}", kind.key.replace('.', "-")),
                heading: kind.label.to_owned(),
                badge: String::new(),
                body: Html::text(kind.summary),
                actions: render(Button {
                    id: &format!("add-{}", kind.key.replace('.', "-")),
                    event: "add_kind",
                    name: "kind",
                    value: kind.key,
                    button_type: "button",
                    body: Html::text(&format!("Add {}", kind.label)),
                    ..Button::default()
                })?,
            });
        }
        let mut body = Html::EMPTY;
        if !hidden.is_empty() {
            body.push(&render(Alert {
                id: "workflow-hidden-kinds",
                kind: StatusKind::Info,
                body: Html::text(&format!(
                    "Your role cannot add these steps, so they are not listed: {}.",
                    hidden.join(", ")
                )),
                ..Alert::default()
            })?);
        }
        body.push(&render(StepList {
            id: "workflow-kinds",
            label: "Step kinds",
            steps: offered,
            announcement: "",
        })?);
        render(Modal {
            id: "workflow-add-dialog",
            title: "Add step",
            cancel_event: "close",
            close_icon: true,
            width: ModalWidth::Narrow,
            body,
            ..Modal::default()
        })
    }

    fn publish_dialog(&self, prompt: &InlinePrompt) -> Result<Html> {
        let next = self
            .definition
            .as_ref()
            .and_then(|d| d.published.as_ref())
            .map_or(1, |(version, _)| version + 1);
        let consequence = format!("Publish version {next}?");
        let detail =
            "New runs use these steps. Runs already started keep the steps they started with.";
        let slot = match prompt {
            InlinePrompt::Hidden => {
                return render(ConfirmDialog {
                    id: "workflow-publish-dialog",
                    consequence: &consequence,
                    detail,
                    confirm: "Publish",
                    working: "Publishing…",
                    confirm_event: "publish",
                    cancel_event: "close",
                })
            }
            InlinePrompt::Unavailable => StepUpSlot::Unavailable,
            InlinePrompt::Setup { href } => StepUpSlot::Setup { href: href.clone() },
            InlinePrompt::Code { methods } => StepUpSlot::Code {
                methods: methods
                    .iter()
                    .map(|m| ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
                    .collect(),
            },
        };
        let code = slot
            .render("workflow-publish-code", &self.step_up_error)
            .map_err(|_| Error::Internal)?;
        let body = render(Form {
            id: "workflow-publish-form",
            event: "publish",
            body: code,
            actions: actions("workflow-publish", "Publish")?,
            ..Form::default()
        })?;
        render(Modal {
            id: "workflow-publish-dialog",
            title: &consequence,
            description: detail,
            cancel_event: "close",
            width: ModalWidth::Compact,
            body,
            ..Modal::default()
        })
    }

    fn dialog(&self, read: &Read) -> Result<Html> {
        match &self.dialog {
            Dialog::Closed => Ok(Html::EMPTY),
            Dialog::Add { .. } => self.add_dialog(),
            Dialog::Step(draft) => {
                let Some(document) = &self.working else {
                    return Ok(Html::EMPTY);
                };
                let (title, submit) = match &draft.place {
                    Place::Add { .. } => (format!("Add step: {}", draft.kind.label), "Add step"),
                    Place::Edit { key } => (
                        format!(
                            "Edit step {}: {}",
                            document.number(key).unwrap_or_default(),
                            draft.kind.label
                        ),
                        "Apply",
                    ),
                };
                // The server names an empty or wrong value under its box; the
                // browser's own pop-up would stop the form first.
                let body = Form {
                    id: FORM,
                    event: "step_form",
                    body: draft.fields(document, &self.kinds(), &read.records)?,
                    actions: actions("workflow-step", submit)?,
                    ..Form::default()
                }
                .submit_event_unvalidated("")
                .map_err(|_| Error::Internal)?;
                render(Modal {
                    id: "workflow-step-dialog",
                    title: &title,
                    description: draft.kind.summary,
                    cancel_event: "close",
                    width: ModalWidth::Narrow,
                    body,
                    ..Modal::default()
                })
            }
            Dialog::Changes(lines) => {
                let rows: Vec<(String, String)> = lines
                    .iter()
                    .enumerate()
                    .map(|(at, line)| (format!("Change {}", at + 1), line.clone()))
                    .collect();
                let body = if rows.is_empty() {
                    Html::text("The draft is the same as the published version.")
                } else {
                    facts("workflow-change", &rows)?
                };
                render(Modal {
                    id: "workflow-changes-dialog",
                    title: "Changes from the published version",
                    cancel_event: "close",
                    close_icon: true,
                    width: ModalWidth::Narrow,
                    body,
                    ..Modal::default()
                })
            }
            Dialog::Publish(prompt) => self.publish_dialog(prompt),
            Dialog::Discard => render(DestructiveConfirm {
                id: "workflow-discard-dialog",
                consequence: "Discard this draft?",
                detail: "The draft is removed. Published versions stay.",
                confirm: "Discard draft",
                working: "Discarding…",
                confirm_event: "discard",
                cancel_event: "close",
            }),
            Dialog::Leave(_) => render(DestructiveConfirm {
                id: "workflow-leave-dialog",
                consequence: "Discard changes?",
                detail: "Changes since you last saved are lost.",
                confirm: "Discard changes",
                working: "Leaving…",
                confirm_event: "leave",
                cancel_event: "close",
            }),
            Dialog::Restore(version) => render(ConfirmDialog {
                id: "workflow-restore-dialog",
                consequence: &format!("Restore version {version} to the draft?"),
                detail: "The draft is replaced by this version. Nothing changes for runs until you publish.",
                confirm: "Restore",
                working: "Restoring…",
                confirm_event: "restore",
                cancel_event: "close",
            }),
            Dialog::Version(version) => {
                let body = match &read.version {
                    Some(document) => render(StepList {
                        id: "workflow-version-steps",
                        label: "Steps of this version",
                        steps: self.cards("version", document, &read.names, false)?,
                        announcement: "",
                    })?,
                    None => Html::EMPTY,
                };
                render(Modal {
                    id: "workflow-version-dialog",
                    title: &format!("Version {version}"),
                    cancel_event: "close",
                    close_icon: true,
                    width: ModalWidth::Wide,
                    body,
                    ..Modal::default()
                })
            }
        }
    }

    pub async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let display = self.pages.display(db, scope).await?;
        let read = self.read(db, scope).await?;
        let Some(definition) = self.definition.clone() else {
            let mut actions = Html::EMPTY;
            actions.push(&render(BackLink {
                href: INDEX,
                id: "workflow-back",
                title: "Back to workflows",
                ..BackLink::default()
            })?);
            let header = render(Header {
                title: Html::text("Workflow not found"),
                subtitle: "It may have been removed, or the link is old.",
                actions,
                ..Header::default()
            })?;
            return View {
                header,
                stale: Html::EMPTY,
                problems: Html::EMPTY,
                tabs: Html::EMPTY,
                body: Html::EMPTY,
                dialog: Html::EMPTY,
            }
            .render()
            .map_err(|_| Error::Internal);
        };
        let versions = definition.versions.iter().map(|row| {
            let stored = bilibi_table_columns::composite(&[&definition.id, &row.version]);
            (row.version.to_string(), stored)
        });
        super::PUBLISHED
            .load_keyed(db, scope, &mut self.columns, versions)
            .await?;
        let stale = if self.stale {
            let mut body = Html::text("Someone saved a newer draft while you were editing. ");
            body.push(&button(
                "workflow-reload",
                "Load it and drop my changes",
                "reload",
                ButtonVariant::Secondary,
            )?);
            render(Alert {
                id: "workflow-stale",
                kind: StatusKind::Warning,
                body,
                ..Alert::default()
            })?
        } else {
            Html::EMPTY
        };
        let address = format!("{INDEX}/{}", self.id);
        let versions = format!("{address}?tab=versions");
        let tabs = render(Tabs {
            id: "workflow-tabs",
            label: "Definition views",
            class: "",
            tabs: vec![
                Tab::patch(&address, "Steps", !self.versions_tab),
                Tab::patch(&versions, "Versions", self.versions_tab),
            ],
        })?;
        let body = if self.versions_tab {
            self.versions(&definition, &display)?.0
        } else {
            self.steps(&read)?
        };
        View {
            header: self.header(&definition)?,
            stale,
            problems: self.error_summary()?,
            tabs,
            body,
            dialog: self.dialog(&read)?,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}
