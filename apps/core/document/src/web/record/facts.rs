//! The document's facts, each edited in place.
use super::*;

impl Detail {
    fn inline(
        &self,
        words: &bilibi_grid::RecordWords,
        d: &Document,
        key: &str,
        value: impl Into<String>,
        editable: bool,
    ) -> InlineField {
        let mut field = InlineField::new(
            format!("document-{}", key.replace('_', "-")),
            key,
            format!("Edit {}", words.field(key, label(key)).to_lowercase()),
            value,
        )
        .version(d.version)
        .status(self.statuses.get(key));
        field.id_value = d.id.to_string();
        if !editable {
            field = field.readonly();
        }
        field
    }
    /// Status is required; other selects offer None to clear the value.
    fn choice(
        &self,
        words: &bilibi_grid::RecordWords,
        d: &Document,
        key: &str,
        current: (&str, &str),
        mut options: Vec<Choice>,
        editable: bool,
    ) -> Result<Html> {
        let empty = key != "status";
        if empty {
            options.insert(0, Choice::new("None", ""));
        }
        if !current.0.is_empty() && !options.iter().any(|c| c.value == current.0) {
            // A retired code the document keeps.
            options.push(Choice::new(current.1, current.0));
        }
        let mut field = self.inline(words, d, key, current.0, editable);
        if empty {
            field = field.allow_empty();
        }
        let editor = render(
            Field::named(key)
                .id(format!("document-{}-editor", key.replace('_', "-")))
                .label_class("sr-only")
                .label(words.field(key, label(key)))
                .kind(InputKind::Select)
                .value(current.0)
                .options(options),
        )?;
        render(InlineChoice {
            field,
            display: Html::text(if current.1.is_empty() {
                "—"
            } else {
                current.1
            }),
            editor,
        })
    }
    fn date(
        &self,
        words: &bilibi_grid::RecordWords,
        clock: &Clock,
        d: &Document,
        key: &str,
        value: Option<jiff::civil::Date>,
        editable: bool,
    ) -> Result<Html> {
        let mut field = self
            .inline(
                words,
                d,
                key,
                value.map(|v| v.to_string()).unwrap_or_default(),
                editable,
            )
            .allow_empty()
            .input_type("date");
        if let Some(value) = value {
            field = field.display_value(clock.date(value));
        }
        render(InlineEdit { field })
    }

    pub(super) async fn facts(
        &self,
        db: &mut Db,
        scope: &Scope,
        words: &bilibi_grid::RecordWords,
        clock: &Clock,
        d: &Document,
        editable: bool,
    ) -> Result<Html> {
        let pages = &self.pages;
        let names = pages.names(db, scope, &[d.created_by]).await?;
        let name = |id: i64| names.get(&id).cloned().unwrap_or_default();
        let category = pages
            .label(db, scope, LIST_CATEGORY, d.category.as_deref())
            .await?;
        let sub_category = pages
            .label(db, scope, LIST_SUB_CATEGORY, d.sub_category.as_deref())
            .await?;
        let document_type = pages
            .label(db, scope, LIST_TYPE, d.document_type.as_deref())
            .await?;
        let status = pages.label(db, scope, LIST_STATUS, Some(&d.status)).await?;
        let mut items: Vec<(&str, &str, Html)> = vec![
            (
                "Name",
                "name",
                render(InlineEdit {
                    field: self.inline(words, d, "name", d.name.clone(), editable),
                })?,
            ),
            (
                "Publish date",
                "publish-date",
                self.date(
                    words,
                    clock,
                    d,
                    "publish_date",
                    Some(d.publish_date),
                    editable,
                )?,
            ),
            (
                "Source",
                "source",
                Html::text(match d.source {
                    Source::Internal => "A file",
                    Source::External => "A link",
                }),
            ),
            (
                "Category",
                "category",
                self.choice(
                    words,
                    d,
                    "category",
                    (d.category.as_deref().unwrap_or_default(), &category),
                    pages.choices(db, scope, LIST_CATEGORY, None).await?,
                    editable,
                )?,
            ),
        ];
        if let Some(parent) = &d.category {
            items.push((
                "Sub-category",
                "sub-category",
                self.choice(
                    words,
                    d,
                    "sub_category",
                    (d.sub_category.as_deref().unwrap_or_default(), &sub_category),
                    pages
                        .choices(db, scope, LIST_SUB_CATEGORY, Some(parent))
                        .await?,
                    editable,
                )?,
            ));
        }
        items.push((
            "Type",
            "type",
            self.choice(
                words,
                d,
                "document_type",
                (
                    d.document_type.as_deref().unwrap_or_default(),
                    &document_type,
                ),
                pages.choices(db, scope, LIST_TYPE, None).await?,
                editable,
            )?,
        ));
        items.push((
            "Status",
            "status",
            self.choice(
                words,
                d,
                "status",
                (&d.status, &status),
                pages.choices(db, scope, LIST_STATUS, None).await?,
                editable,
            )?,
        ));
        let expiry = {
            let mut html = self.date(words, clock, d, "expires_on", d.expires_on, editable)?;
            let today = pages.filing_today(db, scope, d.company_id).await?;
            if d.expires_on.is_some_and(|on| on < today) {
                html.push(&Html::text(" · Expired"));
            }
            html
        };
        items.push(("Expires", "expires-on", expiry));
        let reminder_rows = if d.expires_on.is_some() {
            let map = pages
                .documents
                .reminders(db, scope, std::slice::from_ref(d))
                .await?;
            let state = map
                .get(&d.id)
                .cloned()
                .unwrap_or_else(crate::ExpiryReminder::none);
            let assignee_name = match state.assignee_user_id {
                Some(uid) => pages.names(db, scope, &[uid]).await?.remove(&uid),
                None => None,
            };
            let can_manage_activities = if editable {
                pages.documents.may_manage_activities(db, scope).await?
            } else {
                false
            };
            reminder::record_facts(
                clock,
                &state,
                assignee_name.as_deref(),
                editable,
                can_manage_activities,
            )?
        } else {
            Vec::new()
        };
        for (title, key, html) in reminder_rows {
            items.push((title, key, html));
        }
        let custom_rows = self.custom_rows(db, scope, d, editable).await?;
        for (title, key, html) in &custom_rows {
            items.push((title.as_str(), key.as_str(), html.clone()));
        }
        items.push((
            "Integration sync ID",
            "sync-id",
            render(InlineEdit {
                field: self
                    .inline(
                        words,
                        d,
                        "sync_id",
                        d.sync_id.clone().unwrap_or_default(),
                        editable,
                    )
                    .allow_empty(),
            })?,
        ));
        let related_id = d
            .related_document_id
            .map(|id| id.to_string())
            .unwrap_or_default();
        let revisions = if let Some(id) = d.related_document_id {
            pages.related_revision_choices(db, scope, id).await?
        } else {
            None
        };
        let mut related = render(InlineEdit {
            field: self
                .inline(words, d, "related_document_id", related_id, editable)
                .allow_empty()
                .input_type("number"),
        })?;
        if let (Some(id), Some(_)) = (d.related_document_id, &revisions) {
            related.push(&render(ActionLink {
                id: "document-related-document-link",
                href: &super::path(id),
                body: Html::text("Open"),
                ..ActionLink::default()
            })?);
        }
        items.push(("Related document", "related-document", related));
        let related_visible = revisions.is_some();
        let rev_choices = revisions.unwrap_or_default();
        let selected_revision = d.related_revision_id.map(|id| id.to_string());
        let selected = rev_choices
            .iter()
            .find(|choice| Some(choice.value.as_str()) == selected_revision.as_deref())
            .cloned();
        let current = selected.as_ref().map_or(
            (
                "",
                if selected_revision.is_some() {
                    "Unavailable"
                } else {
                    ""
                },
            ),
            |choice| (choice.value.as_str(), choice.label.as_str()),
        );
        items.push((
            "Related revision",
            "related-revision",
            self.choice(
                words,
                d,
                "related_revision_id",
                current,
                rev_choices,
                editable && related_visible,
            )?,
        ));
        items.push((
            "Relation",
            "relation",
            self.choice(
                words,
                d,
                "relation",
                (
                    d.relation.as_deref().unwrap_or_default(),
                    d.relation.as_deref().unwrap_or_default(),
                ),
                vec![
                    Choice::new("Supersedes", "supersedes"),
                    Choice::new("Replaces", "replaces"),
                ],
                editable && d.related_document_id.is_some(),
            )?,
        ));
        items.push(("Revision", "revision", {
            let mut value = Html::text(&format!("{} · ", d.revision));
            value.push(&clock.html("document-last-revision-at", d.last_revision_at)?);
            value
        }));
        if let Some(url) = &d.external_url {
            items.push((
                "Link",
                "link",
                render(ActionLink {
                    id: "document-link",
                    href: url,
                    body: Html::text(url),
                    ..ActionLink::default()
                })?,
            ));
        }
        items.push(("Created by", "created-by", {
            let creator = match &d.created_by_principal {
                Some(principal) => format!("System · {principal}"),
                None => name(d.created_by),
            };
            let mut value = Html::text(&format!("{creator} · "));
            value.push(&clock.html("document-created-at", d.created_at)?);
            value
        }));
        let ids: Vec<String> = items
            .iter()
            .map(|(_, key, _)| format!("document-fact-{key}"))
            .collect();
        render(Facts {
            id: "document-facts",
            items: items
                .into_iter()
                .zip(&ids)
                .map(|((title, key, value), id)| Fact {
                    title: words.field(
                        match key {
                            "link" => "external_url",
                            "created-by" => "created_by",
                            "type" => "document_type",
                            "publish-date" => "publish_date",
                            "sub-category" => "sub_category",
                            "expires-on" => "expires_on",
                            "sync-id" => "sync_id",
                            "related-document" => "related_document_id",
                            "related-revision" => "related_revision_id",
                            _ => key,
                        },
                        title,
                    ),
                    id,
                    value,
                })
                .collect(),
        })
    }
}
