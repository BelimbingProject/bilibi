use super::*;

impl State {
    pub(super) async fn body(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let (table, ids): (&'static bilibi_table_columns::TableColumns, Vec<i64>) = match self.mode
        {
            "cover" => {
                let ids = self.cover.iter().filter_map(|cover| cover["id"].as_i64());
                (&COVER, ids.collect())
            }
            "exceptions" => {
                let ids = self.exceptions.iter().map(|item| item.id);
                (&EXCEPTIONS, ids.collect())
            }
            _ => {
                let ids = self.items.iter().map(|item| item.request.id);
                (&REQUESTS, ids.collect())
            }
        };
        table.load(db, scope, &mut self.columns, ids).await?;
        let tabs = render(Tabs {
            id: "approval-tabs",
            label: "Approval pages",
            tabs: [
                ("Waiting for me", "/workflow/approvals", "inbox"),
                ("Approval rules", "/workflow/approval-rules", "rules"),
                ("Approval cover", "/workflow/approval-cover", "cover"),
                (
                    "Approval exceptions",
                    "/workflow/approval-exceptions",
                    "exceptions",
                ),
            ]
            .into_iter()
            .map(|(label, href, mode)| Tab::link(href, label, self.mode == mode))
            .collect(),
            ..Tabs::default()
        })?;
        let mut parts = Vec::new();
        if !self.error.is_empty() && self.dialog.is_none() {
            parts.push(render(Alert {
                kind: StatusKind::Error,
                id: "approval-error",
                body: Html::text(&self.error),
                ..Alert::default()
            })?);
            if self.mode == "detail" && self.history.is_none() {
                parts.push(link("Open Waiting for me", "/workflow/approvals")?);
            }
        }
        match self.mode {
            "rules" => parts.extend(self.policy_parts()?),
            "cover" => {
                let client = db.get().await?;
                let locale = self
                    .pages
                    .locales
                    .resolve(&**client, scope, None)
                    .await?
                    .locale;
                let display = self
                    .pages
                    .display
                    .display(&**client, scope, None, locale)
                    .await?;
                if self.cover_zone.is_none() {
                    self.cover_zone = self.cover_timezone(&display);
                }
                if !self.cases.is_empty() {
                    if let Some(zone) = &self.cover_zone {
                        parts.push(form(
                            "cover-form",
                            "cover_review",
                            vec![
                                self.company_field(),
                                self.case_field(),
                                select(
                                    "delegate",
                                    "Cover account",
                                    &self.cover_draft.delegate,
                                    std::iter::once(Choice::from(("Choose a person", "")))
                                        .chain(
                                            self.routes
                                                .iter()
                                                .filter(|c| {
                                                    c.value.starts_with("person:")
                                                        && c.value
                                                            != format!("person:{}", scope.user())
                                                })
                                                .map(|c| {
                                                    Choice::from((
                                                        c.label.clone(),
                                                        c.value
                                                            .trim_start_matches("person:")
                                                            .to_owned(),
                                                    ))
                                                }),
                                        )
                                        .collect(),
                                ),
                                field(
                                    "starts",
                                    &format!("From ({zone})"),
                                    &self.cover_draft.starts,
                                )
                                .kind(InputKind::DatetimeLocal),
                                field("ends", &format!("Until ({zone})"), &self.cover_draft.ends)
                                    .kind(InputKind::DatetimeLocal),
                            ],
                            button("Review cover", "", "", "")?,
                            false,
                        )?);
                    } else {
                        parts.push(Html::text(
                            "Reload the page if your time zone does not appear.",
                        ));
                    }
                }
                let principals = self
                    .cover
                    .iter()
                    .filter_map(|c| c["delegate"].as_i64())
                    .map(|id| {
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            id,
                        )
                        .map_err(|_| Error::Invalid)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let names = self
                    .pages
                    .directory
                    .rank(
                        &**client,
                        scope,
                        &principals,
                        &bilibi_principal_directory::Query::default(),
                    )
                    .await
                    .map_err(|_| Error::Internal)?;
                let mut rows = Vec::new();
                for cover in &self.cover {
                    let id = cover["id"].as_i64().ok_or(Error::Invalid)?;
                    let mut row = FlexRow::new(id.to_string())
                        .cell("request", Cell::text(format!("Cover #{id}")))
                        .cell(
                            "requester",
                            Cell::text(
                                names.label(
                                    bilibi_principal_directory::PrincipalRef::new(
                                        bilibi_principal_directory::PrincipalKind::User,
                                        cover["delegate"].as_i64().ok_or(Error::Invalid)?,
                                    )
                                    .map_err(|_| Error::Invalid)?,
                                ),
                            ),
                        );
                    row = row.cell(
                        "stage",
                        Cell::text(if cover["revoked"] == true {
                            "Ended"
                        } else {
                            "Scheduled or active"
                        }),
                    );
                    for (key, column) in [("starts", "submitted"), ("ends", "due")] {
                        if let Some(at) = cover[key]
                            .as_str()
                            .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                        {
                            let r = display.render(
                                at,
                                bilibi_datetime::Format::DateTime,
                                bilibi_datetime::Precision::Minute,
                            );
                            row = row.cell(
                                column,
                                Cell::instant(Instant::new(
                                    &r.iso,
                                    &r.text,
                                    &r.company,
                                    &r.utc,
                                    r.mode.as_str(),
                                )),
                            );
                        }
                    }
                    if cover["revoked"] != true {
                        row.actions =
                            button("End cover", "cover_end", "delegation", &id.to_string())?;
                    }
                    rows.push(row);
                }
                parts.push(self.table(rows, "Approval cover")?);
            }
            "detail" => {
                if let Some(history) = &self.history {
                    let request = &history.request;
                    let mut record = vec![Html::text(&format!(
                        "{} · Revision {}",
                        approval_state(&request.state),
                        request.revision
                    ))];
                    if let Some(prior) = request.prior_request {
                        record.push(link(
                            "Previous approval",
                            &format!("/workflow/approvals/{prior}"),
                        )?);
                    }
                    record.push(link("Request details", &history.owner_url)?);
                    parts.push(render(Cluster { parts: record })?);
                    if let Some(rejection) = &history.rejection {
                        // The history below names this same decision's actor through
                        // the same reader-scoped directory, so this adds no access.
                        let rejecter = bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            rejection.actor,
                        )
                        .map_err(|_| Error::Internal)?;
                        let client = db.get().await?;
                        let names = self
                            .pages
                            .directory
                            .rank(
                                &**client,
                                scope,
                                &[rejecter],
                                &bilibi_principal_directory::Query::default(),
                            )
                            .await
                            .map_err(|_| Error::Internal)?;
                        let name = names.label(rejecter);
                        let reason = rejection.reason.trim();
                        let text = if reason.is_empty() {
                            format!("Rejected by {name}.")
                        } else {
                            format!("Rejected by {name}. Reason: {reason}")
                        };
                        parts.push(render(Alert {
                            kind: StatusKind::Error,
                            id: "approval-rejection",
                            body: Html::text(&text),
                            ..Alert::default()
                        })?);
                    }
                    if let Some(replaced_by) = history.replaced_by {
                        let mut body = Html::text(&format!(
                            "Revision {} was replaced. ",
                            history.request.revision
                        ));
                        body.push(&render(ActionLink {
                            id: "approval-replaced-link",
                            href: &format!("/workflow/approvals/{replaced_by}"),
                            body: Html::text(&format!("Open request {replaced_by}")),
                            ..ActionLink::default()
                        })?);
                        parts.push(render(Alert {
                            kind: StatusKind::Info,
                            id: "approval-replaced",
                            body,
                            ..Alert::default()
                        })?);
                    }
                    if let Some(deletion) = &history.deletion {
                        let (kind, line) = match deletion {
                            DeletionProgress::Started(line) => (StatusKind::Info, line),
                            DeletionProgress::Finished(line) => (StatusKind::Success, line),
                            DeletionProgress::Stopped(line) => (StatusKind::Error, line),
                        };
                        parts.push(render(Alert {
                            kind,
                            id: "approval-deletion",
                            body: Html::text(line),
                            ..Alert::default()
                        })?);
                    }
                    let has_facts = !history.summary.is_empty()
                        || !history.page_facts.is_empty()
                        || history
                            .page_sections
                            .iter()
                            .any(|section| matches!(section, ApprovalPageSection::Fact(_)));
                    let has_tables = history
                        .page_sections
                        .iter()
                        .any(|section| matches!(section, ApprovalPageSection::Table(_)));
                    if has_facts || has_tables {
                        if request.decided() {
                            parts.push(render(SectionHeading {
                                title: "Current record",
                                ..SectionHeading::default()
                            })?);
                        }
                        let client = db.get().await?;
                        let locale = self
                            .pages
                            .locales
                            .resolve(&**client, scope, None)
                            .await?
                            .locale;
                        let display = self
                            .pages
                            .display
                            .display(&**client, scope, None, locale)
                            .await?;
                        let mut blocks = Vec::new();
                        let mut pending = Vec::new();
                        let mut fact_blocks = 0usize;
                        let mut table_index = 0usize;
                        let mut index = 0usize;
                        for item in history.summary.iter().chain(&history.page_facts) {
                            pending.push(approval_fact(
                                &display,
                                &format!("approval-summary-{index}"),
                                item,
                            )?);
                            index += 1;
                        }
                        for section in &history.page_sections {
                            match section {
                                ApprovalPageSection::Fact(item) => {
                                    pending.push(approval_fact(
                                        &display,
                                        &format!("approval-summary-{index}"),
                                        item,
                                    )?);
                                    index += 1;
                                }
                                ApprovalPageSection::Table(table) => {
                                    if !pending.is_empty() {
                                        let id = if fact_blocks == 0 {
                                            "approval-proposal".to_owned()
                                        } else {
                                            format!("approval-facts-{fact_blocks}")
                                        };
                                        blocks.push(render(Facts {
                                            id: &id,
                                            items: std::mem::take(&mut pending),
                                        })?);
                                        fact_blocks += 1;
                                    }
                                    blocks.push(approval_table_card(table_index, table, &display)?);
                                    table_index += 1;
                                }
                            }
                        }
                        if !pending.is_empty() {
                            let id = if fact_blocks == 0 {
                                "approval-proposal".to_owned()
                            } else {
                                format!("approval-facts-{fact_blocks}")
                            };
                            blocks.push(render(Facts {
                                id: &id,
                                items: pending,
                            })?);
                        }
                        parts.extend(blocks);
                    }
                    let mut actions = Vec::new();
                    if let Some(item) = &self.detail {
                        if let Some(block) = &item.blocked {
                            let mut body = Html::text(&format!("{} ", block.reason));
                            if let Some(href) = &block.href {
                                body.push(&render(ActionLink {
                                    id: "approval-blocked-next",
                                    href,
                                    body: Html::text(&block.next),
                                    ..ActionLink::default()
                                })?);
                            } else {
                                body.push(&Html::text(&format!("{}.", block.next)));
                            }
                            parts.push(render(Alert {
                                kind: StatusKind::Warning,
                                id: "approval-blocked",
                                body,
                                ..Alert::default()
                            })?);
                        }
                        let multiple_seats = item.seats.len() > 1;
                        for seat in &item.seats {
                            let (approve_label, reject_label) = if multiple_seats {
                                let seat_label = item.request.stages[item.request.stage_index]
                                    .seats
                                    .iter()
                                    .find(|s| &s.key == seat)
                                    .map_or(seat.as_str(), |s| s.label.as_str());
                                (
                                    format!("Approve · {seat_label}"),
                                    format!("Reject · {seat_label}"),
                                )
                            } else {
                                ("Approve".to_owned(), "Reject".to_owned())
                            };
                            if item.blocked.is_none() {
                                actions.push(button_variant(
                                    ButtonVariant::Primary,
                                    &approve_label,
                                    "decision",
                                    "seat",
                                    seat,
                                )?);
                            }
                            actions.push(button(&reject_label, "rejection", "seat", seat)?);
                        }
                    }
                    if history.can_recall {
                        actions.push(Html::text("Waiting for approval. Recall ends this request; a corrected request needs fresh approval."));
                        actions.push(button("Recall", "recall", "", " ")?);
                    }
                    if let Some(warning) = self
                        .detail
                        .as_ref()
                        .filter(|item| item.blocked.is_none())
                        .and_then(|item| item.warning.as_deref())
                    {
                        actions.push(Html::text(warning));
                    }
                    // The rule reads with the buttons it is about, in its own
                    // element so the stack can space it from them. A request
                    // that is no longer waiting has no rule left to meet.
                    let mut decision = Vec::new();
                    if history.request.state == "awaiting" {
                        decision.push(render(Cluster {
                            parts: vec![Html::text(&detail_rule_summary(&history.request.stages))],
                        })?);
                    }
                    if !actions.is_empty() {
                        decision.push(render(Cluster { parts: actions })?);
                    }
                    if !decision.is_empty() {
                        parts.push(render(Stack { parts: decision })?);
                    }
                    parts.push(
                        crate::approval_history_view::render_history(
                            &self.pages,
                            db,
                            scope,
                            history,
                        )
                        .await?,
                    );
                    if history.next_cursor.is_some() {
                        parts.push(button("More history", "more", "", "")?);
                    }
                }
            }
            "exceptions" => {
                let client = db.get().await?;
                let principals = self
                    .exceptions
                    .iter()
                    .flat_map(|e| [Some(e.actor), e.reviewer, e.impersonator])
                    .flatten()
                    .filter(|id| *id > 0)
                    .map(|id| {
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            id,
                        )
                        .map_err(|_| Error::Invalid)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let names = self
                    .pages
                    .directory
                    .rank(
                        &**client,
                        scope,
                        &principals,
                        &bilibi_principal_directory::Query::default(),
                    )
                    .await
                    .map_err(|_| Error::Internal)?;
                let locale = self
                    .pages
                    .locales
                    .resolve(&**client, scope, None)
                    .await?
                    .locale;
                let display = self
                    .pages
                    .display
                    .display(&**client, scope, None, locale)
                    .await?;
                let name = |id| -> Result<String> {
                    Ok(names.label(
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            id,
                        )
                        .map_err(|_| Error::Invalid)?,
                    ))
                };
                let mut rows = Vec::new();
                for item in &self.exceptions {
                    let mut row = FlexRow::new(item.id.to_string())
                        .cell("request", Cell::text(format!("Exception #{}", item.id)))
                        .cell("company", Cell::text(self.company_label(item.company)))
                        .slot(
                            "record",
                            render(RecordLink {
                                workspace: self.workspace,
                                kind: if item.request.is_some() {
                                    "base/workflow"
                                } else {
                                    self.pages
                                        .engine
                                        .registry
                                        .approval_cases
                                        .get(item.case.as_str())
                                        .ok_or(Error::NotFound)?
                                        .0
                                },
                                record_id: &item.request.unwrap_or(item.subject_id).to_string(),
                                href: &item
                                    .request
                                    .map(|id| format!("/workflow/approvals/{id}"))
                                    .unwrap_or_else(|| item.owner_url.clone()),
                                class: "",
                                body: Html::text(&item.label),
                            })?,
                        )
                        .cell("actor", Cell::text(name(item.actor)?))
                        .cell("control", Cell::text(&item.control_reference))
                        .cell(
                            "reviewer",
                            Cell::text(item.reviewer.map(name).transpose()?.unwrap_or_default()),
                        )
                        .cell(
                            "review_note",
                            Cell::text(item.review_note.as_deref().unwrap_or_default()),
                        )
                        .cell("requester", Cell::text(humanize_kind(&item.kind)))
                        .slot(
                            "reviewed",
                            bilibi_ui::status_badge(
                                if item.reviewed {
                                    BadgeKind::Success
                                } else {
                                    BadgeKind::Warning
                                },
                                if item.reviewed {
                                    "Reviewed"
                                } else {
                                    "Waiting for review"
                                },
                            ),
                        )
                        .cell("stage", Cell::text(&item.reason));
                    if let Ok(at) = item.created_at.parse::<jiff::Timestamp>() {
                        let r = display.render(
                            at,
                            bilibi_datetime::Format::DateTime,
                            bilibi_datetime::Precision::Minute,
                        );
                        row = row.cell(
                            "created",
                            Cell::instant(Instant::new(
                                &r.iso,
                                &r.text,
                                &r.company,
                                &r.utc,
                                r.mode.as_str(),
                            )),
                        );
                    }
                    if item.reviewable {
                        row.actions = button(
                            "Review",
                            "exception_review",
                            "exception",
                            &item.id.to_string(),
                        )?;
                    }
                    rows.push(row);
                }
                parts.push(self.table(rows, "Approval exceptions")?);
                if self.exception_next.is_some() {
                    parts.push(button("More exceptions", "more", "", "")?);
                }
            }
            _ => {
                let filter_value =
                    |key: &str| self.list.filters.get(key).map(String::as_str).unwrap_or("");
                parts.push(render(FilterToolbar::new(
                    "approval-filters",
                    vec![
                        bilibi_ui::lists::ToolbarControl::select(
                            "approval-company",
                            "company",
                            "Company",
                            filter_value("company"),
                            self.companies.clone(),
                        ),
                        bilibi_ui::lists::ToolbarControl::select(
                            "approval-type",
                            "case",
                            "Type",
                            filter_value("case"),
                            std::iter::once(Choice::from(("All types", "")))
                                .chain(self.cases.iter().map(|c| Choice::from((c.label, c.key))))
                                .collect(),
                        ),
                        bilibi_ui::lists::ToolbarControl::select(
                            "approval-due",
                            "overdue",
                            "Due",
                            filter_value("overdue"),
                            choices(&[("All waiting", ""), ("Overdue", "true")]),
                        ),
                    ],
                ))?);
                let client = db.get().await?;
                let mut principals = Vec::new();
                for item in &self.items {
                    principals.push(
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            item.request.initiator,
                        )
                        .map_err(|_| Error::Invalid)?,
                    );
                    if let Some(id) = item.covering_for {
                        principals.push(
                            bilibi_principal_directory::PrincipalRef::new(
                                bilibi_principal_directory::PrincipalKind::User,
                                id,
                            )
                            .map_err(|_| Error::Invalid)?,
                        );
                    }
                }
                let names = self
                    .pages
                    .directory
                    .rank(
                        &**client,
                        scope,
                        &principals,
                        &bilibi_principal_directory::Query::default(),
                    )
                    .await
                    .map_err(|_| Error::Internal)?;
                let locale = self
                    .pages
                    .locales
                    .resolve(&**client, scope, None)
                    .await?
                    .locale;
                let display = self
                    .pages
                    .display
                    .display(&**client, scope, None, locale)
                    .await?;
                let label = |id| {
                    names.label(
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            id,
                        )
                        .expect("stored account"),
                    )
                };
                let mut rows = Vec::new();
                for item in &self.items {
                    let stage = &item.request.stages[item.request.stage_index];
                    let mut row = FlexRow::new(item.request.id.to_string())
                        .slot(
                            "request",
                            render(RecordLink {
                                workspace: self.workspace,
                                kind: "base/workflow",
                                record_id: &item.request.id.to_string(),
                                href: &format!("/workflow/approvals/{}", item.request.id),
                                class: "",
                                body: Html::text(item.waiting_label()),
                            })?,
                        )
                        .cell(
                            "company",
                            Cell::text(self.company_label(item.request.company)),
                        )
                        .cell("requester", Cell::text(label(item.request.initiator)))
                        .cell("amount", Cell::text(item.amount_text().unwrap_or_default()))
                        .cell("stage", Cell::text(&stage.label))
                        .cell(
                            "cover",
                            Cell::text(item.covering_for.map(label).unwrap_or_default()),
                        );
                    for (key, time) in [
                        ("submitted", Some(item.submitted_at.as_str())),
                        ("due", item.due_at.as_deref()),
                    ] {
                        if let Some(time) = time {
                            if let Ok(at) = time.parse::<jiff::Timestamp>() {
                                let r = display.render(
                                    at,
                                    bilibi_datetime::Format::DateTime,
                                    bilibi_datetime::Precision::Minute,
                                );
                                row = row.cell(
                                    key,
                                    Cell::instant(Instant::new(
                                        &r.iso,
                                        &r.text,
                                        &r.company,
                                        &r.utc,
                                        r.mode.as_str(),
                                    )),
                                );
                            }
                        }
                    }
                    rows.push(row);
                }
                parts.push(self.table(rows, "Waiting for me")?);
                if self.next.is_some() {
                    parts.push(button("More requests", "more", "", "")?);
                }
                if let Some(pref) = &self.email_pref {
                    let default_label = if pref.workspace_default {
                        "Follow workspace default (On)"
                    } else if pref.every_notification {
                        "Follow my notification settings (On)"
                    } else {
                        "Follow workspace default (Off)"
                    };
                    let mut pref_field = select(
                        "email_mode",
                        "Approval notification emails",
                        &pref.mode,
                        choices(&[
                            (default_label, "default"),
                            ("Always email me", "on"),
                            ("Never email me", "off"),
                        ]),
                    );
                    if scope.impersonator().is_some() {
                        pref_field = pref_field
                            .hint(
                                "Personal email preferences cannot be changed while impersonating.",
                            )
                            .disabled();
                    }
                    parts.push(render(Card {
                        id: "approval-email-card",
                        title: "Email notifications",
                        class: "max-w-xl",
                        body: form(
                            "approval-email-preference",
                            "email_preference",
                            vec![pref_field],
                            Html::EMPTY,
                            true,
                        )?,
                        ..Card::default()
                    })?);
                }
            }
        }
        self.leaves_page = false;
        let dialog = if let Some(dialog) = &self.dialog {
            let code = dialog
                .code(
                    self.pages.engine.approval.step_up.as_deref(),
                    scope,
                    self.id.unwrap_or_default(),
                    &self.step_up_error,
                )
                .await?;
            self.leaves_page = code.leaves_page;
            dialog.render(
                &self.reason,
                &self.error,
                &self.phrase_error,
                code,
                self.detail.as_ref(),
            )?
        } else {
            Html::EMPTY
        };
        // A request's page is named by its record, not by the approval's number.
        let title = self
            .history
            .as_ref()
            .filter(|_| self.mode == "detail")
            .map_or(self.heading(), |history| history.label.as_str());
        View {
            variant: self.variant(),
            title,
            tabs,
            timezone_request: (self.mode == "cover" && !self.cases.is_empty())
                .then_some(self.timezone_request.as_str()),
            record: if self.mode == "detail" {
                self.id.map(|id| id.to_string())
            } else {
                None
            },
            parts,
            dialog,
            flash: match &self.flash {
                Some((StatusKind::Success, message)) => FlashMap {
                    success: message,
                    ..NO_FLASH
                },
                Some((_, message)) => FlashMap {
                    error: message,
                    ..NO_FLASH
                },
                None => NO_FLASH,
            },
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

fn approval_fact<'a>(
    display: &bilibi_datetime::DisplayContext,
    id: &str,
    item: &'a ApprovalSummary,
) -> Result<Fact<'a>> {
    Ok(Fact {
        title: &item.label,
        value: approval_value(display, id, &item.value)?,
        ..Fact::default()
    })
}

fn approval_value(
    display: &bilibi_datetime::DisplayContext,
    id: &str,
    value: &str,
) -> Result<Html> {
    if let Ok(at) = value.parse::<jiff::Timestamp>() {
        let rendered = display.render(
            at,
            bilibi_datetime::Format::DateTime,
            bilibi_datetime::Precision::Minute,
        );
        let instant = Instant::new(
            &rendered.iso,
            &rendered.text,
            &rendered.company,
            &rendered.utc,
            rendered.mode.as_str(),
        );
        return render(bilibi_ui::flex_table::InstantView {
            id,
            instant: &instant,
        });
    }
    Ok(Html::text(value))
}

fn approval_table_card(
    index: usize,
    table: &ApprovalTable,
    display: &bilibi_datetime::DisplayContext,
) -> Result<Html> {
    let table_id = format!("approval-table-{index}");
    let rows_id = format!("{table_id}-rows");
    let card_id = format!("approval-table-card-{index}");
    let columns = table
        .columns
        .iter()
        .map(|column| {
            let view = Column::new(column.label.as_str());
            if column.figure {
                view.right()
            } else {
                view
            }
        })
        .collect();
    let rows = table
        .rows
        .iter()
        .enumerate()
        .map(|(row_index, cells)| -> Result<Row> {
            let cells = cells
                .iter()
                .enumerate()
                .map(|(cell_index, value)| {
                    approval_value(
                        display,
                        &format!("{table_id}-{row_index}-{cell_index}"),
                        value,
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Row {
                id: format!("{table_id}-row-{row_index}"),
                cells,
                actions: Html::EMPTY,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut view = bilibi_ui::Table::new(&rows_id, columns);
    view.caption = &table.label;
    view.rows = rows;
    view.framed = false;
    render(Card {
        id: &card_id,
        title: &table.label,
        inner_class: "p-0",
        body: render(bilibi_ui::StackedTable::new(&view))?,
        ..Card::default()
    })
}
