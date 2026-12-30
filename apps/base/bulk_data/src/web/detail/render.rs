//! The page, its facts and its confirm dialog.
use super::*;

impl Detail {
    pub(in crate::web) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let pages = self.pages.clone();
        let object = db.get_mut_to_read().await?;
        let client: &tokio_postgres::Client = object;
        let mut run = pages.bulk.run(client, scope, self.id).await?;
        // The start message is about work in progress; once the run ends it
        // would sit on the finished page as if nothing had happened.
        let finished_message = self.flash.as_ref().is_some_and(|(kind, message)| {
            *kind == StatusKind::Success
                && (message.starts_with("Importing ") || message.starts_with("Checking "))
        });
        if finished_message
            && matches!(
                run.state,
                RunState::Previewed | RunState::Completed | RunState::Cancelled | RunState::Undone
            )
        {
            self.flash = None;
        }
        let at = pages.bulk.run_scope(client, scope, &run).await?;
        let viewer = at.as_ref().unwrap_or(scope);
        let company = pages
            .bulk
            .run_companies(client, scope, std::slice::from_ref(&run))
            .await?
            .remove(&run.id);
        let info = match pages
            .bulk
            .record_type(client, viewer, &run.record_type)
            .await
        {
            Ok(info) => Some(info),
            Err(Error::Forbidden | Error::NotFound) => None,
            Err(error) => return Err(error),
        };
        let may_create = effective_capabilities(client, scope)
            .await?
            .contains(CREATE);
        self.saved.clear();
        self.parents.clear();
        if info.is_some() && run.state.open() && !run.erased {
            match pages
                .bulk
                .mappings(client, viewer, &run.record_type, Some(&run.header))
                .await
            {
                Ok(mappings) => {
                    self.saved = mappings
                        .into_iter()
                        .map(|saved| (saved.name, saved.id.to_string()))
                        .collect();
                    self.parents = pages.bulk.parents(client, viewer, &run.record_type).await?;
                }
                Err(Error::Forbidden | Error::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        let display = pages.display(client, scope).await?;
        let undo = pages.bulk.undo_availability(client, scope, &run).await?;
        let pass = match self.state.filters["pass"].as_str() {
            "preview" => Pass::Preview,
            "run" => Pass::Run,
            _ if run.pass == Some(Pass::Run) || run.run.done() > 0 => Pass::Run,
            _ => Pass::Preview,
        };
        let outcome = Outcome::parse(&self.state.filters["outcome"]);
        let undo_shown = self.state.filters["undo"].clone();
        let undo_filter = match undo_shown.as_str() {
            "all" => None,
            value => Some(value),
        };
        let live_stream = run.state.working() || run.state == RunState::Paused;
        let limit = self.state.page_size as i64;
        let query = |offset: u64| RowQuery {
            pass,
            outcome,
            undo: undo_filter,
            offset: offset as i64,
            limit,
            newest_first: live_stream,
        };
        let (mut results, total) = pages
            .bulk
            .rows_query(client, scope, run.id, query(self.state.offset()))
            .await?;
        // A page past the end, from a stale link or Back, moves to the last.
        let last = (total.max(0) as u64).div_ceil(self.state.page_size);
        if self.state.clamp_to_last_page(last, true) {
            results = pages
                .bulk
                .rows_query(client, scope, run.id, query(self.state.offset()))
                .await?
                .0;
        }
        self.sample = None;
        if info.is_some() && run.state.open() && run.source.is_some() {
            let sample = pages
                .bulk
                .sample_rows(db, scope, &run, SAMPLE_ROWS_LIMIT)
                .await?;
            if matches!(sample, SampleRows::None) {
                run.source = None;
            } else {
                self.sample = Some(sample);
            }
        }
        db.release();
        let own = run.started_by == scope.user();
        let stored_mapping = run.mapping.take();
        if run.source.is_none() {
            self.draft = None;
        } else if !own {
            self.draft = stored_mapping;
        } else if let Some(info) = &info {
            if let Some(draft) = &mut self.draft {
                redact_draft(draft, info, self.info.as_ref());
            } else {
                self.draft = Some(match stored_mapping {
                    Some(mut mapping) => {
                        redact_draft(&mut mapping, info, None);
                        mapping
                    }
                    None => auto_mapping(&info.fields, &run.header, Policy::Skip, None),
                });
            }
        }
        let label = pages.bulk.label(&run.record_type).to_owned();
        let back = render(BackLink {
            href: INDEX,
            id: "import-back",
            title: "Back to imports",
            class: "",
        })?;
        let header_actions = match pages.bulk.record_list(&run.record_type) {
            Some((href, list_label)) => render(Cluster {
                parts: vec![
                    render(ActionLink {
                        id: "import-open-list",
                        icon: "",
                        title: &format!("Open {}", list_label.to_lowercase()),
                        href,
                        method: "",
                        body: Html::text(&format!("Open {}", list_label.to_lowercase())),
                    })?,
                    back,
                ],
            })?,
            None => back,
        };
        let mut parts = Vec::new();
        parts.push(render(Header {
            title: Html::text(&run.file_name),
            subtitle: "",
            title_actions: status(&run)?,
            actions: header_actions,
        })?);
        parts.push(self.facts(&run, &label, company.as_deref(), &display)?);
        if run.erased {
            parts.push(render(Alert {
                kind: StatusKind::Info,
                id: "import-erased",
                class: "",
                body: Html::text(
                    "The uploaded file and row data were removed because a person's data was erased. Upload the file again to re-import.",
                ),
            })?);
        }
        if run.state.open() && may_create && !run.erased {
            match &info {
                _ if run.source.is_none() => parts.push(render(Alert {
                    kind: StatusKind::Info,
                    id: "import-source-unavailable",
                    class: "",
                    body: Html::text("The uploaded file is unavailable. Upload it again to check or import its rows."),
                })?),
                Some(info) if !own => parts.push(self.shared_ready_section(&run, info)?),
                Some(info) if run.format == Format::Jsonl => {
                    parts.push(self.structured_ready_section(&run, info)?)
                }
                Some(info) => parts.push(self.mapping_section(&run, info)?),
                None => parts.push(render(Alert {
                    kind: StatusKind::Info,
                    id: "import-no-access",
                    class: "",
                    body: Html::text(&format!(
                        "You no longer have permission to import {}.",
                        label.to_lowercase()
                    )),
                })?),
            }
        }
        if show_working(&run) {
            parts.push(self.working(&run, may_create)?);
        }
        if undo.supported
            && (matches!(
                run.state,
                RunState::Completed | RunState::Undoing | RunState::Undone
            ) || (run.state == RunState::Cancelled
                && run.pass == Some(Pass::Run)
                && run.run.create > 0))
        {
            parts.push(self.undo_section(&run, undo, may_create, &display)?);
        }
        let counts = if pass == Pass::Run {
            run.run
        } else {
            run.preview
        };
        // Rows of either step keep the section: it holds the filter that
        // switches back from a step with none.
        if run.preview.done() > 0 || run.run.done() > 0 || live_stream {
            let readable = info.as_ref().filter(|_| own || at.is_some());
            parts.push(
                self.results(db, scope, &run, readable, pass, &results, total, counts)
                    .await?,
            );
        }
        if self.confirm.is_some() {
            if let Some(dialog) = self.dialog(&run)? {
                parts.push(dialog);
            }
        }
        self.run = Some(run);
        self.info = info;
        view("import-detail", &self.flash, parts)
    }

    fn facts(
        &self,
        run: &Run,
        label: &str,
        company: Option<&str>,
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Html> {
        let progress = if run.state == RunState::Undoing {
            format!("{} of {} created records", run.undo.done(), run.run.create)
        } else if run.state.working() {
            format!("{} of {}", run.progress(), row_count_text(run.row_count))
        } else {
            run.row_count.to_string()
        };
        let mut items = vec![
            Fact {
                title: "Records",
                id: "import-records",
                value: Html::text(label),
            },
            Fact {
                title: if run.state.working() {
                    "Progress"
                } else {
                    "Rows"
                },
                id: "import-rows-count",
                value: Html::text(&progress),
            },
            Fact {
                title: "Format",
                id: "import-format",
                value: Html::text(match run.format {
                    Format::Csv => "CSV",
                    Format::Jsonl => "JSONL",
                }),
            },
            Fact {
                title: "Columns",
                id: "import-columns",
                value: Html::text(&run.header.join(", ")),
            },
            Fact {
                title: "Uploaded",
                id: "import-uploaded",
                value: when(display, "import-uploaded-at", run.created_at)?,
            },
        ];
        if let Some(company) = company {
            items.insert(
                1,
                Fact {
                    title: "Company",
                    id: "import-company",
                    value: Html::text(company),
                },
            );
        }
        if let Some(finished) = run.finished_at {
            items.push(Fact {
                title: "Finished",
                id: "import-finished",
                value: when(display, "import-finished-at", finished)?,
            });
        }
        if let (Some(trace), Some(Pass::Run)) = (&run.trace_id, run.pass) {
            items.push(Fact {
                title: "Trace ID",
                id: "import-trace",
                value: Html::text(trace),
            });
        }
        render(Card {
            id: "import-facts",
            body: render(Facts {
                id: "import-facts-list",
                items,
            })?,
            ..Card::default()
        })
    }

    fn dialog(&self, run: &Run) -> Result<Option<Html>> {
        let Some(confirm) = &self.confirm else {
            return Ok(None);
        };
        Ok(Some(match confirm {
            Confirm::Cancel => render(Confirmation {
                id: "import-cancel-confirm",
                consequence: &format!("Stop importing {}?", run.file_name),
                detail: "Changes already saved will remain.",
                confirm: "Stop import",
                working: "Stopping…",
                confirm_event: "cancel",
                cancel_event: "dismiss_confirm",
            })?,
            Confirm::Undo => render(Confirmation {
                id: "import-undo-confirm",
                consequence: "Undo this import?",
                detail: "Removes untouched records created by this import. Edited or referenced records stay in place.",
                confirm: "Undo import",
                working: "Starting…",
                confirm_event: "undo",
                cancel_event: "dismiss_confirm",
            })?,
        }))
    }
}
