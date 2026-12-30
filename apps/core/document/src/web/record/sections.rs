//! The reader's marks, duplicates, revisions and related records.
use super::*;

impl Detail {
    /// The reader's own marks on this document.
    pub(super) async fn marks(&self, db: &Db, scope: &Scope) -> Result<Marks> {
        Ok(self
            .pages
            .documents
            .marks(db, scope, &[self.id])
            .await?
            .get(&self.id)
            .copied()
            .unwrap_or_default())
    }

    /// Possible duplicates, each with Merge when the reader may merge.
    pub(super) fn duplicates(&self, duplicates: &[Duplicate], may_merge: bool) -> Result<Html> {
        let mut body = render(SectionHeading {
            id: "document-duplicates-heading",
            title: "Possible duplicates",
            description: if may_merge {
                "Documents with the same file, link or name."
            } else {
                "To merge documents, ask an administrator for merge permission and the owner for full access to both documents."
            },
            ..SectionHeading::default()
        })?;
        let mut ids = Vec::with_capacity(duplicates.len());
        let mut items = Vec::with_capacity(duplicates.len());
        for duplicate in duplicates {
            let d = &duplicate.document;
            let id = d.id.to_string();
            let reasons = duplicate
                .reasons
                .iter()
                .map(|reason| reason.text())
                .collect::<Vec<_>>()
                .join(" · ");
            let mut value = render(bilibi_ui::lists::RecordLink {
                workspace: self.framed,
                kind: crate::MODULE,
                record_id: &id,
                href: &path(d.id),
                class: "font-medium text-ink-strong hover:underline",
                body: Html::text(&d.name),
            })?;
            if may_merge {
                value.push(&render(Button {
                    id: &format!("document-duplicate-{id}-merge"),
                    button_type: "button",
                    event: "request_merge",
                    name: "duplicate",
                    value: &id,
                    body: Html::text("Merge into this document"),
                    ..Button::default()
                })?);
            }
            ids.push(format!("document-duplicate-{id}"));
            items.push((reasons, value));
        }
        body.push(&render(Facts {
            id: "document-duplicate-list",
            items: items
                .iter()
                .zip(&ids)
                .map(|((title, value), id)| Fact {
                    title,
                    id,
                    value: value.clone(),
                })
                .collect(),
        })?);
        render(Card {
            id: "document-duplicates",
            class: "ui-before",
            role: "region",
            labelledby: "document-duplicates-heading",
            body,
            ..Card::default()
        })
    }

    pub(super) async fn revisions(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        clock: &Clock,
        d: &Document,
        revisions: &[Revision],
        retention: &HashMap<i32, bilibi_artifacts::RetentionStatus>,
        editable: bool,
    ) -> Result<Html> {
        let may_download = self.pages.documents.may_download(db, scope).await?
            && self
                .pages
                .documents
                .granted(db, scope, &[d.id], "download")
                .await?
                .contains(&d.id);
        let users: Vec<i64> = revisions.iter().map(|r| r.created_by).collect();
        let names = self.pages.names(db, scope, &users).await?;
        let _ = self.revisions.load(revisions, |r| r.revision.to_string());
        let mut rows = Vec::with_capacity(revisions.len());
        let numbers: std::collections::HashMap<i64, i32> =
            revisions.iter().map(|r| (r.id, r.revision)).collect();
        for r in revisions {
            let number = r.revision.to_string();
            let file = match (&r.file_name, &r.external_url) {
                (Some(name), _) if r.scan_status != crate::ScanStatus::Clean => {
                    Html::text(&format!("{name} ({})", r.scan_status.label()))
                }
                (Some(name), _) if may_download => render(ActionLink {
                    id: &format!("document-revision-{number}-file"),
                    href: &file_path(d.id, r.revision),
                    body: Html::text(name),
                    ..ActionLink::default()
                })?,
                (Some(name), _) => Html::text(name),
                (None, Some(url)) => render(ActionLink {
                    id: &format!("document-revision-{number}-link"),
                    href: url,
                    body: Html::text(url),
                    ..ActionLink::default()
                })?,
                _ => Html::text("—"),
            };
            let retained = if let Some(state) = retention.get(&r.revision) {
                let at = state
                    .retain_until
                    .and_then(|at| jiff::Timestamp::try_from(at).ok());
                let label = if state.legal_hold {
                    if at.is_some() {
                        "Legal hold · retention date "
                    } else {
                        "Legal hold"
                    }
                } else if state.due {
                    "Retention window ended "
                } else if at.is_some() {
                    "Keep until "
                } else {
                    "No retention lock"
                };
                let mut value = Html::text(label);
                if let Some(at) = at {
                    value.push(&clock.html(&format!("document-revision-{number}-retention"), at)?);
                }
                value
            } else {
                Html::EMPTY
            };
            let mut row = FlexRow::new(&number)
                .slot("revision", Html::text(&number))
                .slot("label", Html::text(r.label.as_deref().unwrap_or("")))
                .slot(
                    "replaces",
                    Html::text(
                        &r.replaces_revision_id
                            .and_then(|id| numbers.get(&id).copied())
                            .map(|n| n.to_string())
                            .unwrap_or_default(),
                    ),
                )
                .slot("file", file)
                .slot(
                    "size",
                    Html::text(&r.byte_size.map(size).unwrap_or_default()),
                )
                .slot("change_log", Html::text(&r.change_log))
                .slot("retention", retained)
                .slot(
                    "by",
                    Html::text(
                        match &r.created_by_principal {
                            Some(principal) => format!("System · {principal}"),
                            None => names
                                .get(&r.created_by)
                                .cloned()
                                .unwrap_or_else(|| "—".to_owned()),
                        }
                        .as_str(),
                    ),
                );
            row.cells.insert(
                "at".into(),
                bilibi_ui::flex_table::Cell::instant(clock.instant(r.created_at)),
            );
            row.dom_id = Some(format!("document-revision-{number}"));
            rows.push(row);
        }
        let actions =
            if editable && (d.source == Source::External || scope.current_company().is_some()) {
                render(Button {
                    id: "document-new-revision",
                    button_type: "button",
                    event: "new_revision",
                    variant: ButtonVariant::Primary,
                    body: Html::text("New revision"),
                    ..Button::default()
                })?
            } else {
                Html::EMPTY
            };
        let mut body = render(SectionHeading {
            id: "document-revisions-heading",
            title: "Revisions",
            actions,
            ..SectionHeading::default()
        })?;
        let keys = revisions
            .iter()
            .map(|revision| (revision.revision.to_string(), revision.id.to_string()));
        REVISIONS
            .load_keyed(db, scope, &mut self.revisions, keys)
            .await?;
        let mut table = FlexTable::new("document-revisions", self.revisions.flex_columns(), rows)
            .phone_columns(&["revision", "file", "label", "at"]);
        table.event = "grid";
        self.revisions.apply_to(&mut table);
        table.caption = "Revisions";
        table.framed = false;
        table.empty = Some(TableEmpty::Content(Html::text("No revisions.")));
        body.push(&render(table)?);
        render(Card {
            id: "document-revisions",
            class: "ui-before",
            role: "region",
            labelledby: "document-revisions-heading",
            body,
            ..Card::default()
        })
    }

    pub(super) async fn related(
        &self,
        db: &mut Db,
        scope: &Scope,
        links: &[Link],
        editable: bool,
    ) -> Result<Html> {
        let references: Vec<Reference> = links.iter().map(|l| l.record.clone()).collect();
        let named = self.pages.records.resolve(db, scope, &references).await?;
        let mut body = render(SectionHeading {
            id: "document-related-heading",
            title: "Related records",
            description: if links.is_empty() {
                "This document is not linked to a record."
            } else {
                ""
            },
            ..SectionHeading::default()
        })?;
        let mut items: Vec<(String, Html)> = Vec::new();
        for (link, resolved) in links.iter().zip(&named) {
            let key = format!("{}:{}", link.record.kind, link.record.id);
            let mut value =
                render(resolved.pill(format!("document-related-{}", link.id), self.framed))?;
            if editable {
                value.push(&render(IconButton {
                    id: &format!("document-unlink-{}", link.id),
                    event: "request_unlink",
                    name: "record",
                    value: &key,
                    ..IconButton::new("x-mark", "Unlink")
                })?);
            }
            items.push((format!("document-related-item-{}", link.id), value));
        }
        let kinds: Vec<&'static str> = links
            .iter()
            .map(|l| self.pages.records.kind_label(&l.record.kind))
            .collect();
        body.push(&render(Facts {
            id: "document-related-facts",
            items: items
                .iter()
                .zip(&kinds)
                .map(|((id, value), title)| Fact {
                    title,
                    id,
                    value: value.clone(),
                })
                .collect(),
        })?);
        if editable {
            let errors = match self.statuses.get("related") {
                CommitStatus::Error(message) => vec![message],
                _ => Vec::new(),
            };
            let hits: Vec<Hit> = self
                .hits
                .iter()
                .filter(|h| !(h.kind == RECORD && h.id == self.id.to_string()))
                .cloned()
                .collect();
            let picker = render(RecordPicker::new(
                "document-related",
                "related",
                "record",
                "Link a record",
                &self.query,
                &self.pages.records.picker_hits(&hits),
                None,
                ("link", "clear_pick"),
                errors,
            ))?;
            body.push(&render(Form {
                id: "document-related-form",
                event: "related_change",
                change: true,
                body: picker,
                ..Form::default()
            })?);
            body.push(&render(CommitOutcome::saved(
                "document-related-status",
                self.statuses.get("related"),
            ))?);
        }
        render(Card {
            id: "document-related",
            class: "ui-before",
            role: "region",
            labelledby: "document-related-heading",
            body,
            ..Card::default()
        })
    }
}
