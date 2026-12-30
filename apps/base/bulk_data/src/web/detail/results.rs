//! The results of a run.
use super::*;

impl Detail {
    pub(super) async fn results(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        run: &Run,
        info: Option<&TypeInfo>,
        pass: Pass,
        results: &[crate::RowResult],
        total: i64,
        counts: crate::Counts,
    ) -> Result<Html> {
        let data_cols = choose_data_columns(info, results.iter().filter_map(|r| r.data.as_ref()));
        let show_key = run.mapping.as_ref().is_some_and(|m| m.source_key.is_some())
            || results.iter().any(|r| r.source_key.is_some());
        let show_undo =
            run.undo_started_at.is_some() || results.iter().any(|r| r.undo_outcome.is_some());
        if data_cols != self.data_cols || show_key != self.show_key || show_undo != self.show_undo {
            self.columns =
                // columns: ROWS
                ListColumns::mount("import-rows", row_builtins(&data_cols, show_key, show_undo))
                    .map_err(|_| Error::Internal)?;
            self.data_cols = data_cols;
            self.show_key = show_key;
            self.show_undo = show_undo;
            self.rows_changed = true;
        }
        if self.rows_changed {
            self.columns
                .load(results, |row: &crate::RowResult| row.row.to_string());
        }
        let preview = pass == Pass::Preview;
        let download = if counts.error > 0 && run.source.is_some() && info.is_some() {
            let href = format!(
                "/imports/{}/failed-rows{}",
                run.id,
                if preview { "?pass=preview" } else { "" }
            );
            render(ActionLink {
                id: "import-failed-rows",
                icon: "arrow-down-tray",
                title: "Download failed rows",
                href: &href,
                method: "",
                body: Html::text("Download failed rows"),
            })?
        } else {
            Html::EMPTY
        };
        let mut html = render(SectionHeading {
            title: if preview {
                "Check results"
            } else {
                "Import results"
            },
            id: "import-results-heading",
            actions: download,
            ..SectionHeading::default()
        })?;
        let actions = self.pages.bulk.reports_actions(&run.record_type) || counts.action > 0;
        let active_pass = if is_run(run) {
            Pass::Run
        } else {
            Pass::Preview
        };
        if !(show_working(run) && pass == active_pass) {
            let would = |done: &str, will: &str| {
                if preview {
                    will.to_owned()
                } else {
                    done.to_owned()
                }
            };
            let (created, updated, skipped, failed) = (
                would("Created", "To create"),
                would("Updated", "To update"),
                would("Skipped", "To skip"),
                would("Not imported", "With errors"),
            );
            let count = |n: i64| Html::text(&n.to_string());
            let mut items = vec![
                Fact {
                    title: &created,
                    id: "import-count-create",
                    value: count(counts.create),
                },
                Fact {
                    title: &updated,
                    id: "import-count-update",
                    value: count(counts.update),
                },
            ];
            if actions {
                items.push(Fact {
                    title: if preview {
                        "Actions to complete"
                    } else {
                        "Actions completed"
                    },
                    id: "import-count-action",
                    value: count(counts.action),
                });
            }
            items.extend([
                Fact {
                    title: &skipped,
                    id: "import-count-skip",
                    value: count(counts.skip),
                },
                Fact {
                    title: &failed,
                    id: "import-count-error",
                    value: count(counts.error),
                },
            ]);
            html.push(&render(Card {
                id: "import-counts",
                body: render(Facts {
                    id: "import-counts-list",
                    items,
                })?,
                ..Card::default()
            })?);
        }
        if preview && counts.skip > 0 {
            html.push(&render(Alert {
                kind: StatusKind::Warning,
                id: "import-duplicates-warning",
                class: "",
                body: Html::text(&format!(
                    "{} {} an existing record or an earlier row and would be skipped. To change this, choose another option for matching rows, then check again.",
                    row_count_text(counts.skip as i32),
                    if counts.skip == 1 { "matches" } else { "each match" }
                )),
            })?);
        }
        let mut outcomes = vec![
            ("All results", "all"),
            ("Errors", "error"),
            ("Create", "create"),
            ("Update", "update"),
        ];
        if actions {
            outcomes.push(("Action", "action"));
        }
        outcomes.push(("Skip", "skip"));
        let form = self.state.filters_form();
        let mut filter_controls = vec![
            ToolbarControl::select(
                "import-results-pass",
                "pass",
                "Which pass",
                &form["pass"],
                choices(&[
                    ("Latest pass", "latest"),
                    ("Check pass", "preview"),
                    ("Import pass", "run"),
                ]),
            ),
            ToolbarControl::select(
                "import-results-outcome",
                "outcome",
                "Filter by result",
                &form["outcome"],
                choices(&outcomes),
            ),
        ];
        if self.show_undo || self.state.filters["undo"] != "all" {
            filter_controls.insert(
                1,
                ToolbarControl::select(
                    "import-results-undo",
                    "undo",
                    "Filter by undo result",
                    &form["undo"],
                    choices(&[
                        ("All undo results", "all"),
                        ("Left in place", "left"),
                        ("Removed", "removed"),
                        ("Changed", "edited"),
                        ("Could not remove", "error"),
                    ]),
                ),
            );
        }
        html.push(&render(FilterToolbar::new(
            "import-results-filters",
            filter_controls,
        ))?);
        let compact = self.columns.mode() == RowMode::Compact;
        let path = info.and_then(|info| info.path);
        let mut rows = Vec::with_capacity(results.len());
        for result in results {
            let key = result.row.to_string();
            let badge = match (result.outcome, preview) {
                (Outcome::Create, true) => Badge::status(BadgeKind::Plain, "Would create"),
                (Outcome::Update, true) => Badge::status(BadgeKind::Plain, "Would update"),
                (Outcome::Action, true) => Badge::status(BadgeKind::Plain, "Would complete action"),
                (Outcome::Action, false) => Badge::status(BadgeKind::Success, "Action completed"),
                (Outcome::Skip, true) => Badge::status(BadgeKind::Neutral, "Would skip"),
                (Outcome::Create, false) => Badge::status(BadgeKind::Success, "Created"),
                (Outcome::Update, false) => Badge::status(BadgeKind::Success, "Updated"),
                (Outcome::Skip, false) => Badge::status(BadgeKind::Neutral, "Skipped"),
                (Outcome::Error, true) => Badge::status(BadgeKind::Danger, "Error"),
                (Outcome::Error, false) => Badge::status(BadgeKind::Danger, "Not imported"),
            };
            let mut record = match (&result.record_id, path) {
                (Some(id), Some(path)) => render(ActionLink {
                    id: &format!("import-row-record-{key}"),
                    icon: "",
                    title: "Open the record",
                    href: &path.replace("{id}", id),
                    method: "",
                    body: Html::text(id),
                })?,
                (Some(id), None) => Html::text(id),
                (None, _) => Html::text("—"),
            };
            for (index, link) in result.links.iter().enumerate() {
                if result.record_id.is_some() || index > 0 {
                    record.push(&Html::text(" · "));
                } else {
                    record = Html::EMPTY;
                }
                record.push(&render(ActionLink {
                    id: &format!("import-row-link-{key}-{index}"),
                    icon: "",
                    title: &link.label,
                    href: &link.path,
                    method: "",
                    body: Html::text(&link.label),
                })?);
            }
            let message = result.message.clone().unwrap_or_default();
            let undo = match result.undo_outcome {
                Some(crate::UndoOutcome::Removed) => {
                    render(Badge::status(BadgeKind::Success, "Removed"))?
                }
                Some(crate::UndoOutcome::Edited) => {
                    render(Badge::status(BadgeKind::Warning, "Changed; left in place"))?
                }
                Some(crate::UndoOutcome::Error) => {
                    render(Badge::status(BadgeKind::Danger, "Could not remove"))?
                }
                None => Html::text("—"),
            };
            let message = result.undo_message.clone().unwrap_or(message);
            let mut row = FlexRow::new(key.clone()).slot("row", Html::text(&key));
            for (index, (field_key, _)) in self.data_cols.iter().enumerate() {
                let value = result.data.as_ref().and_then(|map| map.get(field_key));
                row = row.slot(
                    &format!("d_{index}"),
                    Html::text(&cell_text(value, compact)),
                );
            }
            row = row
                .slot("outcome", render(badge)?)
                .slot("record", record)
                .slot("message", Html::text(&message));
            if self.show_key {
                row = row.slot(
                    "key",
                    Html::text(result.source_key.as_deref().unwrap_or("—")),
                );
            }
            if self.show_undo {
                row = row.slot("undo", undo);
            }
            row.dom_id = Some(format!("import-row-{key}"));
            rows.push(row);
        }
        let step_has_rows = counts.done() > 0;
        let counts = PageCounts::new(self.state.page, self.state.page_size, total as u64);
        let keys = results.iter().map(|result| {
            let stored = bilibi_table_columns::composite(&[&run.id, &pass.as_str(), &result.row]);
            (result.row.to_string(), stored)
        });
        ROWS.load_keyed(db, scope, &mut self.columns, keys).await?;
        let mut table = FlexTable::new("import-rows", self.columns.flex_columns(), rows)
            .phone_columns(&["row", "outcome", "message", "d_0", "d_1", "record"])
            .pagination(Pagination::new(
                "import-rows-pagination",
                counts,
                &PAGE_SIZES,
            ));
        self.columns.apply_to(&mut table);
        table.caption = "Row results";
        table.framed = false;
        if total == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if run.state.working() {
                "No rows done yet."
            } else if step_has_rows {
                "No rows with this result."
            } else if preview {
                "No rows checked."
            } else {
                "No rows imported."
            })));
        }
        html.push(&render(Card {
            id: "import-results",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(html)
    }
}
