//! The activity's facts, each edited in place, and its related record.
use super::*;

impl Detail {
    pub(super) fn inline(
        &self,
        words: &bilibi_grid::RecordWords,
        a: &Activity,
        key: &str,
        value: impl Into<String>,
        editable: bool,
    ) -> InlineField {
        let mut field = InlineField::new(
            format!("activity-{}", key.replace('_', "-")),
            key,
            format!(
                "Edit {}",
                words
                    .field(
                        match key {
                            "title" => "subject",
                            "outcome" => "call_outcome",
                            "assignee" => "assignee_user_id",
                            _ => key,
                        },
                        label(key)
                    )
                    .to_lowercase()
            ),
            value,
        )
        .version(a.version)
        .status(self.statuses.get(key));
        field.id_value = a.id.to_string();
        if !editable {
            field = field.readonly();
        }
        field
    }
    fn choice(
        &self,
        words: &bilibi_grid::RecordWords,
        a: &Activity,
        key: &str,
        current: (&str, &str),
        options: &[(&str, &str)],
        editable: bool,
    ) -> Result<Html> {
        let mut field = self.inline(words, a, key, current.0, editable);
        if key == "shared" && a.shape().timed() {
            field = field.hint(crate::diary::activity_sharing_hint(a.related.is_some()));
        }
        let editor = render(
            Field::named(key)
                .id(format!("activity-{}-editor", key.replace('_', "-")))
                .label_class("sr-only")
                .label(words.field(
                    match key {
                        "title" => "subject",
                        "outcome" => "call_outcome",
                        "assignee" => "assignee_user_id",
                        _ => key,
                    },
                    label(key),
                ))
                .kind(InputKind::Select)
                .value(current.0)
                .options(choices(options)),
        )?;
        render(InlineChoice {
            field,
            display: Html::text(current.1),
            editor,
        })
    }
    fn time(
        &self,
        words: &bilibi_grid::RecordWords,
        clock: &Clock,
        a: &Activity,
        key: &str,
        at: Option<jiff::Timestamp>,
        editable: bool,
    ) -> Result<Html> {
        let mut field = self
            .inline(words, a, key, clock.local(at), editable)
            .input_type("datetime-local");
        field.comparison_value = Some(at.map(|at| at.to_string()).unwrap_or_default());
        field.timezone = if clock.ready {
            clock.zone.clone()
        } else {
            String::new()
        };
        field.display_html = Some(match at {
            Some(at) => clock.time("", at)?,
            None => Html::text(field.display()),
        });
        if matches!(key, "due_at" | "start_at") {
            field = field.allow_empty();
        }
        render(InlineEdit { field })
    }

    pub(super) async fn facts(
        &self,
        db: &Db,
        scope: &Scope,
        words: &bilibi_grid::RecordWords,
        clock: &Clock,
        a: &Activity,
        series: Option<&crate::Series>,
        editable: bool,
    ) -> Result<Html> {
        let names = self
            .pages
            .names(db, scope, &[a.assignee_user_id, a.created_by])
            .await?;
        let name = |id: i64| names.get(&id).cloned().unwrap_or_default();
        let soon = self.pages.activities.imminent_window(db, scope).await?;
        let mut items: Vec<(&str, String, Html)> = Vec::new();
        items.push((
            "Subject",
            "title".into(),
            render(InlineEdit {
                field: self.inline(words, a, "title", a.title.clone(), editable),
            })?,
        ));
        let mut kind = render(Icon {
            name: icon(a.shape()),
            class: "size-4",
        })?;
        kind.push(&Html::text(&format!(" {}", a.shape().label())));
        items.push(("Kind", "kind".into(), kind));
        if let Some(status) = a.status {
            let options: Vec<(&str, &str)> = a
                .shape()
                .statuses()
                .iter()
                .map(|s| (s.label(), s.code()))
                .collect();
            let field = self.inline(words, a, "status", status.code(), editable);
            let editor = render(
                Field::named("status")
                    .id("activity-status-editor")
                    .label_class("sr-only")
                    .label(words.field("status", "Status"))
                    .kind(InputKind::Select)
                    .value(status.code())
                    .options(choices(&options)),
            )?;
            items.push((
                "Status",
                "status".into(),
                render(InlineChoice {
                    field,
                    display: status_badge(a, soon)?,
                    editor,
                })?,
            ));
        }
        if let Some(priority) = a.priority {
            let options: Vec<(&str, &str)> = Priority::ALL
                .iter()
                .map(|p| (p.label(), p.code()))
                .collect();
            items.push((
                "Priority",
                "priority".into(),
                self.choice(
                    words,
                    a,
                    "priority",
                    (priority.code(), priority.label()),
                    &options,
                    editable,
                )?,
            ));
        }
        if let Some(direction) = a.direction {
            let options: Vec<(&str, &str)> = Direction::ALL
                .iter()
                .map(|d| (d.label(), d.code()))
                .collect();
            items.push((
                "Direction",
                "direction".into(),
                self.choice(
                    words,
                    a,
                    "direction",
                    (direction.code(), direction.label()),
                    &options,
                    editable,
                )?,
            ));
        }
        match a.shape() {
            Shape::Call | Shape::Meeting => {
                items.push((
                    "Starts",
                    "starts_at".into(),
                    self.time(words, clock, a, "starts_at", a.starts_at, editable)?,
                ));
                items.push((
                    "Ends",
                    "ends_at".into(),
                    self.time(words, clock, a, "ends_at", a.ends_at, editable)?,
                ));
            }
            Shape::Task => {
                items.push((
                    "Due",
                    "due_at".into(),
                    self.time(words, clock, a, "due_at", a.due_at, editable)?,
                ));
                items.push((
                    "Start",
                    "start_at".into(),
                    self.time(words, clock, a, "start_at", a.start_at, editable)?,
                ));
            }
            Shape::Note => {}
        }
        if a.shape() == Shape::Meeting {
            for (title, key, value) in [
                ("Location", "location", a.location.clone()),
                ("Join link", "join_url", a.join_url.clone()),
                ("Meeting type", "meeting_type", a.meeting_type.clone()),
            ] {
                let mut field = self
                    .inline(words, a, key, value.unwrap_or_default(), editable)
                    .allow_empty();
                if key == "join_url" {
                    field = field.input_type("url");
                }
                items.push((title, key.replace('_', "-"), render(InlineEdit { field })?));
            }
        }
        if a.shape() == Shape::Call {
            items.push((
                "Outcome",
                "outcome".into(),
                render(InlineEdit {
                    field: self
                        .inline(
                            words,
                            a,
                            "outcome",
                            a.outcome.clone().unwrap_or_default(),
                            editable,
                        )
                        .allow_empty(),
                })?,
            ));
        }
        let hits = match &self.assignee_search {
            Some(query) if editable => {
                self.pages
                    .users
                    .search_staff(db, scope, crate::MANAGE, query)
                    .await?
            }
            _ => Vec::new(),
        };
        items.push((
            "Assigned to",
            "assignee".into(),
            render(
                bilibi_user::StaffInlinePicker {
                    id: "activity-assignee",
                    label: words.field("assignee_user_id", "Assigned to"),
                    selected: Some(&bilibi_user::StaffChoice {
                        id: a.assignee_user_id,
                        name: name(a.assignee_user_id),
                    }),
                    editable,
                    editing: self.assignee_search.is_some(),
                    query: self.assignee_search.as_deref().unwrap_or_default(),
                    hits: &hits,
                    open_event: "open_assignee",
                    search_event: "search_assignee",
                    pick_event: "save_field",
                    clear_event: "",
                    cancel_event: "cancel_assignee",
                    status: self.statuses.get("assignee"),
                }
                .inline(),
            )?,
        ));
        // Sharing needs a related record whose readers it is shared with.
        let (visibility, visibility_label) = if a.shared {
            ("shared", SHARED)
        } else {
            ("private", PRIVATE)
        };
        items.push((
            "Who can see it",
            "shared".into(),
            self.choice(
                words,
                a,
                "shared",
                (visibility, visibility_label),
                &[(PRIVATE, "private"), (SHARED, "shared")],
                editable && a.related.is_some(),
            )?,
        ));
        if a.shape() != Shape::Note {
            let own = a.reminder_minutes.as_deref();
            let offered = reminder_choices::options(own, "Default");
            let offered: Vec<(&str, &str)> = offered
                .iter()
                .map(|(label, code)| (label.as_str(), code.as_str()))
                .collect();
            items.push((
                "Reminders",
                "reminders".into(),
                self.choice(
                    words,
                    a,
                    "reminders",
                    (&reminder_choices::code(own), &reminder_choices::label(own)),
                    &offered,
                    editable,
                )?,
            ));
            items.push((
                "Email reminders",
                "reminder-email".into(),
                self.choice(
                    words,
                    a,
                    "reminder_email",
                    (
                        reminder_choices::email_code(a.reminder_email),
                        reminder_choices::email_label(a.reminder_email),
                    ),
                    reminder_choices::EMAIL,
                    editable,
                )?,
            ));
        }
        if let (Some(series), Some(index)) = (series, a.series_index) {
            let mut repeats = Html::text(&format!(
                "{}. This is occurrence {index}; {} in the series now. ",
                series.describe(),
                match series.live {
                    1 => "1 remains".to_owned(),
                    n => format!("{n} remain"),
                }
            ));
            repeats.push(&render(ActionLink {
                id: "activity-series-all",
                title: "See every occurrence of this series",
                href: &format!("/activities?display=list&series={}&state=all", series.id),
                body: Html::text("See all"),
                ..ActionLink::default()
            })?);
            items.push(("Repeats", "repeats".into(), repeats));
        }
        if let (Some(reminded), false) = (a.reminded_at, a.is_closed()) {
            items.push((
                "Reminded",
                "reminded".into(),
                clock.time("activity-reminded-at", reminded)?,
            ));
        }
        if !a.tags.is_empty() {
            // The labels of the codes it holds, each marked when retired.
            let client = db.get().await?;
            let mut listed = Html::EMPTY;
            for code in &a.tags {
                let label = self
                    .pages
                    .picklists
                    .label(&**client, scope, crate::TAGS, code)
                    .await?
                    .map_or_else(
                        || code.clone(),
                        |label| {
                            if label.retired {
                                format!("{} (retired)", label.text)
                            } else {
                                label.text
                            }
                        },
                    );
                if !listed.is_empty() {
                    listed.push(&Html::text(", "));
                }
                listed.push(&Html::text(&label));
            }
            items.push(("Tags", "tags".into(), listed));
        }
        let mut created = Html::text(&format!("{} · ", name(a.created_by)));
        created.push(&clock.time("activity-created-at", a.created_at)?);
        items.push(("Created by", "created-by".into(), created));
        if let Some(closed) = a.closed_at {
            items.push((
                "Closed",
                "closed".into(),
                clock.time("activity-closed-at", closed)?,
            ));
        }
        let ids: Vec<String> = items
            .iter()
            .map(|(_, key, _)| format!("activity-fact-{key}"))
            .collect();
        let facts: Vec<Fact> = items
            .into_iter()
            .zip(&ids)
            .map(|((title, key, value), id)| Fact {
                title: words.field(
                    match key.as_str() {
                        "title" => "subject",
                        "outcome" => "call_outcome",
                        "assignee" => "assignee_user_id",
                        "created-by" => "created_by",
                        "closed" => "closed_at",
                        _ => key.as_str(),
                    },
                    title,
                ),
                id,
                value,
            })
            .collect();
        render(Facts {
            id: "activity-facts",
            items: facts,
        })
    }

    pub(super) async fn related(
        &self,
        db: &mut Db,
        scope: &Scope,
        words: &bilibi_grid::RecordWords,
        a: &Activity,
        editable: bool,
    ) -> Result<Html> {
        let label = words.field("related_id", "Related to");
        let resolved: Option<Resolved> = match &a.related {
            Some(r) => self
                .pages
                .records
                .resolve(db, scope, std::slice::from_ref(r))
                .await?
                .into_iter()
                .next(),
            None => None,
        };
        let mut body = render(SectionHeading {
            id: "activity-related-heading",
            title: label,
            description: if a.related.is_none() {
                "This activity is not about a record."
            } else {
                ""
            },
            ..SectionHeading::default()
        })?;
        let errors = match self.statuses.get("related") {
            CommitStatus::Error(message) => vec![message],
            _ => Vec::new(),
        };
        if editable {
            let selected = resolved.as_ref().map(|r| {
                (
                    format!("{}:{}", r.reference.kind, r.id),
                    r.pill("activity-related-pill", self.framed),
                )
            });
            let picker = render(RecordPicker::new(
                "activity-related",
                "related",
                "record",
                label,
                &self.query,
                &self.pages.records.picker_hits(&self.hits),
                selected
                    .as_ref()
                    .map(|(value, pill)| (value.as_str(), pill.clone())),
                ("pick_related", "clear_related"),
                errors,
            ))?;
            body.push(&render(Form {
                id: "activity-related-form",
                event: "related_change",
                change: true,
                body: picker,
                ..Form::default()
            })?);
            body.push(&render(CommitOutcome::saved(
                "activity-related-status",
                self.statuses.get("related"),
            ))?);
        } else if let Some(resolved) = &resolved {
            body.push(&render(
                resolved.pill("activity-related-pill", self.framed),
            )?);
        }
        render(Card {
            id: "activity-related-card",
            class: "ui-before",
            role: "region",
            labelledby: "activity-related-heading",
            body,
            ..Card::default()
        })
    }
}
