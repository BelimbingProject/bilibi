//! A run that is ready, working or being undone.
use super::*;

impl Detail {
    /// Another person's open run: its mapping is theirs to change.
    pub(super) fn shared_ready_section(&self, run: &Run, info: &TypeInfo) -> Result<Html> {
        let mut body = Html::text(crate::access::OTHER_STARTER);
        if self.draft.is_some() {
            body.push(&render(Cluster {
                parts: vec![render(Button {
                    variant: ButtonVariant::Primary,
                    id: "import-start",
                    button_type: "button",
                    event: "start",
                    working: "Starting…",
                    body: Html::text(&format!("Import {}", row_count_text(run.row_count))),
                    ..Button::default()
                })?],
            })?);
        }
        let mut section = render(Card {
            id: "import-mapping",
            title: "Waiting to import",
            body,
            ..Card::default()
        })?;
        if let Some(preview) = self.sample_preview(run, info)? {
            section.push(&preview);
        }
        Ok(section)
    }

    pub(super) fn structured_ready_section(&self, run: &Run, info: &TypeInfo) -> Result<Html> {
        let draft = self.draft.clone().unwrap_or_default();
        let mut body = Html::text(
            "JSONL rows map directly to record fields. Preview the sample below, check the file, or start the import.",
        );
        if !info.matches.is_empty() {
            body.push(&render(Form {
                id: "import-map-form",
                event: "map",
                change: true,
                class: "",
                body: duplicate_choices(info, draft.duplicates)?,
                actions: Html::EMPTY,
            })?);
        }
        body.push(&render(Cluster {
            parts: vec![
                render(Button {
                    id: "import-check",
                    button_type: "button",
                    event: "preview",
                    working: "Starting…",
                    body: Html::text("Check file"),
                    ..Button::default()
                })?,
                render(Button {
                    variant: ButtonVariant::Primary,
                    id: "import-start",
                    button_type: "button",
                    event: "start",
                    working: "Starting…",
                    body: Html::text(&format!("Import {}", row_count_text(run.row_count))),
                    ..Button::default()
                })?,
            ],
        })?);
        let mut section = render(Card {
            id: "import-mapping",
            title: "Ready to import",
            body,
            ..Card::default()
        })?;
        if let Some(preview) = self.sample_preview(run, info)? {
            section.push(&preview);
        }
        Ok(section)
    }

    pub(super) fn working(&self, run: &Run, may_create: bool) -> Result<Html> {
        let is_run = is_run(run);
        let counts = if is_run { run.run } else { run.preview };
        let progress_label = if run.held {
            format!("Held at {} of {} rows", run.progress(), run.row_count)
        } else if run.stopped {
            format!("Stopped at {} of {} rows", run.progress(), run.row_count)
        } else if run.state == RunState::Paused {
            format!("Paused at {} of {} rows", run.progress(), run.row_count)
        } else if is_run {
            format!("Importing {} of {} rows", run.progress(), run.row_count)
        } else {
            format!("Checking {} of {} rows", run.progress(), run.row_count)
        };
        let actions = self.pages.bulk.reports_actions(&run.record_type) || counts.action > 0;
        let caption = match (is_run, actions) {
            (true, true) => format!(
                "{} created · {} updated · {} actions completed · {} skipped · {} errors",
                counts.create, counts.update, counts.action, counts.skip, counts.error
            ),
            (true, false) => format!(
                "{} created · {} updated · {} skipped · {} errors",
                counts.create, counts.update, counts.skip, counts.error
            ),
            (false, true) => format!(
                "{} to create · {} to update · {} actions to complete · {} to skip · {} errors",
                counts.create, counts.update, counts.action, counts.skip, counts.error
            ),
            (false, false) => format!(
                "{} to create · {} to update · {} to skip · {} errors",
                counts.create, counts.update, counts.skip, counts.error
            ),
        };
        let bar_kind = if run.held || run.stopped || run.state == RunState::Paused {
            StatusKind::Warning
        } else {
            StatusKind::Info
        };
        let mut body = render(ProgressBar {
            id: "import-progress-bar",
            label: &progress_label,
            value: i64::from(run.progress()),
            max: i64::from(run.row_count),
            caption: &caption,
            kind: bar_kind,
        })?;
        let text = if run.source.is_none()
            && (run.state == RunState::Paused || run.stopped || run.held)
        {
            Some(if is_run {
                "The uploaded file is unavailable. Upload it again to import the remaining rows."
                    .to_owned()
            } else {
                "The uploaded file is unavailable. Upload it again to check the remaining rows."
                    .to_owned()
            })
        } else if run.held {
            Some(format!(
                "This {} is waiting because {}.",
                if is_run { "import" } else { "check" },
                held_because(run.hold_reason.as_deref())
            ))
        } else if run.stopped {
            Some(format!("Continue from row {}.", run.progress() + 1))
        } else if run.state == RunState::Paused {
            Some(if is_run {
                format!(
                    "Paused at row {}. Already written rows stay in place.",
                    run.progress()
                )
            } else {
                format!(
                    "Paused at row {}. No records have been written.",
                    run.progress()
                )
            })
        } else {
            None
        };
        if let Some(text) = text {
            body.push(&render(Alert {
                kind: bar_kind,
                id: "import-progress",
                class: "",
                body: Html::text(&text),
            })?);
        }
        if may_create {
            let mut buttons = Vec::new();
            if (run.state == RunState::Paused || run.stopped || run.held) && run.source.is_some() {
                buttons.push(render(Button {
                    variant: ButtonVariant::Primary,
                    id: "import-resume",
                    button_type: "button",
                    event: "resume",
                    working: if run.held {
                        "Resuming…"
                    } else {
                        "Continuing…"
                    },
                    body: Html::text(if run.held { "Resume" } else { "Continue" }),
                    ..Button::default()
                })?);
            } else if run.state.pausable() && !run.stopped && !run.held {
                buttons.push(render(Button {
                    id: "import-pause",
                    button_type: "button",
                    event: "pause",
                    working: "Pausing…",
                    body: Html::text("Pause"),
                    ..Button::default()
                })?);
            }
            buttons.push(render(Button {
                variant: ButtonVariant::Danger,
                id: "import-cancel",
                button_type: "button",
                event: if is_run { "request_cancel" } else { "cancel" },
                working: if is_run { "" } else { "Stopping…" },
                body: Html::text(if is_run { "Stop import" } else { "Stop check" }),
                ..Button::default()
            })?);
            body.push(&render(Cluster { parts: buttons })?);
        }
        render(Card {
            id: "import-working",
            inner_class: "ui-surface",
            body,
            ..Card::default()
        })
    }

    pub(super) fn undo_section(
        &self,
        run: &Run,
        availability: crate::undo::Availability,
        may_create: bool,
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Html> {
        let mut body = match run.state {
            RunState::Undoing => {
                let mut html = render(ProgressBar {
                    id: "import-undo-progress-bar",
                    label: &format!(
                        "Undoing {} of {} created records",
                        run.undo.done(),
                        run.run.create
                    ),
                    value: run.undo.done(),
                    max: run.run.create,
                    caption: &format!(
                        "{} removed · {} changed · {} errors",
                        run.undo.removed, run.undo.edited, run.undo.error
                    ),
                    kind: if run.stopped || run.held {
                        StatusKind::Warning
                    } else {
                        StatusKind::Info
                    },
                })?;
                html.push(&render(Alert {
                    kind: if run.stopped || run.held {
                        StatusKind::Warning
                    } else {
                        StatusKind::Info
                    },
                    id: "import-undo-progress",
                    class: "",
                    body: Html::text(&if run.held {
                        format!(
                            "This undo is waiting because {}. Resume undo to continue.",
                            held_because(run.hold_reason.as_deref())
                        )
                    } else if run.stopped {
                        "Undo stopped before it finished. Records already removed stay removed."
                            .to_owned()
                    } else {
                        "Untouched records created by this import are being removed. Changed records stay."
                            .to_owned()
                    }),
                })?);
                html
            }
            RunState::Undone => render(Alert {
                kind: if run.undo.left() > 0 {
                    StatusKind::Warning
                } else {
                    StatusKind::Info
                },
                id: "import-undo-finished",
                class: "",
                body: Html::text(&format!(
                    "{} removed. {} changed and {} other records were left in place.",
                    run.undo.removed, run.undo.edited, run.undo.error
                )),
            })?,
            RunState::Completed | RunState::Cancelled if run.erased => render(Alert {
                kind: StatusKind::Info,
                id: "import-undo-erased",
                class: "",
                body: Html::text(
                    "This import cannot be undone because its import details were erased.",
                ),
            })?,
            RunState::Completed | RunState::Cancelled if !availability.available => {
                let mut message = Html::text(if availability.deadline.is_some() {
                    "The undo period ended "
                } else {
                    "This import created no records that can be undone."
                });
                if let Some(deadline) = availability.deadline {
                    message.push(&when(display, "import-undo-ended-at", deadline)?);
                    message.push(&Html::text("."));
                }
                render(Alert {
                    kind: StatusKind::Info,
                    id: "import-undo-expired",
                    class: "",
                    body: message,
                })?
            }
            RunState::Completed | RunState::Cancelled => {
                let deadline = availability.deadline.ok_or(Error::Internal)?;
                let mut message = Html::text("Available until ");
                message.push(&when(display, "import-undo-until", deadline)?);
                message.push(&Html::text(
                    " (only unedited records created by this import are removed).",
                ));
                render(Alert {
                    kind: StatusKind::Info,
                    id: "import-undo-available",
                    class: "",
                    body: message,
                })?
            }
            _ => Html::EMPTY,
        };
        if (matches!(run.state, RunState::Completed | RunState::Cancelled)
            || (run.state == RunState::Undoing && (run.stopped || run.held)))
            && availability.available
            && may_create
        {
            body.push(&render(Button {
                variant: ButtonVariant::Danger,
                id: "import-undo",
                button_type: "button",
                event: "request_undo",
                body: Html::text(if run.state == RunState::Undoing {
                    "Resume undo"
                } else {
                    "Undo import"
                }),
                ..Button::default()
            })?);
        }
        render(Card {
            id: "import-undo-card",
            title: "Undo",
            body,
            ..Card::default()
        })
    }
}
