//! Live event handlers and `LiveState` implementation for `/knowledge/articles/{id}`.
use super::{
    article::{
        can_edit_revision, field_label, format_questions, parse_questions, ArticlePage,
        LocalizeModal, HISTORY_ANCHOR, INLINE_FIELDS,
    },
    article_path, event, event_revision, parse_revision_key, Refusal, INDEX, UPLOAD_FILES,
};
use crate::{Revision, ARTICLE_RECORD};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{page::*, params, CommitStatus, StatusKind, Uploads};
use serde_json::{json, Value};
use std::collections::HashMap;

fn revision_action(value: &Value) -> Result<(&str, (i64, i64))> {
    let (action, key) = value["key"]
        .as_str()
        .and_then(|value| value.split_once(':'))
        .ok_or(Error::Invalid)?;
    Ok((action, parse_revision_key(key)?))
}

impl ArticlePage {
    pub(crate) async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        let kind = event(value)?;
        match kind {
            "browser_timezone" => {
                self.browser_zone = value["timezone"]
                    .as_str()
                    .filter(|zone| bilibi_datetime::valid_timezone(zone))
                    .map(str::to_owned);
            }
            "clear-flash" => {
                self.notice = None;
            }
            "save_field" => {
                self.save_inline_field(db, scope, credential, value).await?;
            }
            "toggle_support" => {
                let (support, (revision_id, version)) = revision_action(value)?;
                let for_support = support.parse::<bool>().map_err(|_| Error::Invalid)?;
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "toggle_support",
                        "core.knowledge.article.save",
                        json!({
                            "article_id": self.article_id,
                            "revision_id": revision_id,
                            "version": version,
                            "for_support": for_support,
                        }),
                        "The article could not be updated.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.selected_revision = None;
                        self.statuses.put("for_support", CommitStatus::Saved);
                    }
                    Err(err) => {
                        self.notice = Some((StatusKind::Error, err.text()));
                    }
                }
            }
            "open_edit_body" => {
                if self.editing_body {
                    return Ok(None);
                }
                let base = event_revision(value)?;
                let Some(rev) = self.open_revision(db, scope, base).await? else {
                    return Ok(None);
                };
                self.body_draft = rev.body_markdown.clone();
                self.questions_draft = format_questions(&rev.questions);
                self.body_error = None;
                self.edit_base = base;
                self.editing_body = true;
            }
            "edit_tags" | "cancel_tags" | "save_tags" | "tag_search" | "tag_pick"
            | "tag_remove" | "tag_create" => {
                self.handle_tags(db, scope, credential, value).await?;
            }
            "cancel_edit_body" => {
                self.editing_body = false;
                self.body_error = None;
            }
            "save_article" => {
                let form =
                    params::form_values_checked(value, "content", crate::MAX_BODY_CHARS + 4096)
                        .map_err(Error::refused)?;
                let body_md = form.get("body_markdown").cloned().unwrap_or_default();
                let questions_raw = form
                    .get("questions")
                    .cloned()
                    .unwrap_or_else(|| self.questions_draft.clone());
                let current = self
                    .pages
                    .knowledge
                    .revision(db, scope, self.article_id, None)
                    .await?;
                if !self.editing_body || self.edit_base != (current.id, current.version) {
                    self.body_draft = body_md;
                    self.questions_draft = questions_raw;
                    self.body_error =
                        Some("This article changed. Copy your edits before reopening it.".into());
                    return Ok(None);
                }
                let mut payload = json!({
                    "article_id": self.article_id,
                    "revision_id": self.edit_base.0,
                    "version": self.edit_base.1,
                    "submit_for_review": form.get("mode").is_some_and(|mode| mode == "in_review"),
                    "publish": form.get("mode").is_some_and(|mode| mode == "publish"),
                    "body_markdown": body_md,
                });
                if form.contains_key("questions") {
                    let Some(questions) = parse_questions(&questions_raw) else {
                        self.body_draft = body_md;
                        self.questions_draft = questions_raw;
                        self.body_error =
                            Some("Check the double quotes in Sample questions.".into());
                        return Ok(None);
                    };
                    if questions != current.questions {
                        payload["questions"] = json!(questions);
                    }
                }
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "save_article",
                        "core.knowledge.article.save",
                        payload,
                        "The article could not be saved.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.editing_body = false;
                        self.body_error = None;
                        self.selected_revision = None;
                        self.statuses.put("body_markdown", CommitStatus::Saved);
                    }
                    Err(err) => {
                        self.body_draft = body_md;
                        self.questions_draft = questions_raw;
                        self.body_error = Some(err.text());
                    }
                }
            }
            "transition_article" => {
                let (to, (revision_id, version)) = revision_action(value)?;
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "transition_article",
                        "core.knowledge.article.transition",
                        json!({
                            "article_id": self.article_id,
                            "revision_id": revision_id,
                            "version": version,
                            "to": to,
                            "recall": to == "draft",
                        }),
                        "The article status could not be changed.",
                    )
                    .await?
                {
                    Ok(out) => {
                        self.selected_revision = None;
                        let new_status = out["result"]["status"].as_str().ok_or(Error::Internal)?;
                        let msg = match (to, new_status) {
                            ("expired" | "unpublish", _) => "Article unpublished.",
                            (_, "published") => "Article published.",
                            (_, "in_review") => "Article sent for review.",
                            (_, "approved") => "Article approved.",
                            _ => "Returned to draft.",
                        };
                        self.notice = Some((StatusKind::Success, msg.into()));
                    }
                    Err(err) => {
                        self.notice = Some((StatusKind::Error, err.text()));
                    }
                }
            }
            "ask_delete_article" => {
                self.confirm_delete = Some(event_revision(value)?);
            }
            "cancel_delete_article" => {
                self.confirm_delete = None;
            }
            "delete_article" => {
                let (revision_id, version) = self.confirm_delete.take().ok_or(Error::Invalid)?;
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "delete_article",
                        "core.knowledge.article.delete",
                        json!({"article_id": self.article_id, "revision_id": revision_id, "version": version}),
                        "The draft could not be deleted.",
                    )
                    .await?
                {
                    Ok(out) => {
                        let gone = out["result"]["article_deleted"]
                            .as_bool()
                            .ok_or(Error::Internal)?;
                        if gone {
                            return Ok(Some(LiveBody {
                                redirect: Some(INDEX.into()),
                                flash: Some((StatusKind::Success, "Article deleted.".into())),
                                ..LiveBody::default()
                            }));
                        }
                        self.selected_revision = None;
                        self.notice = Some((StatusKind::Success, "Draft deleted.".into()));
                    }
                    Err(err) => {
                        self.notice = Some((StatusKind::Error, err.text()));
                    }
                }
            }
            "upload_files" => {
                let (revision_id, version) = event_revision(value)?;
                if self.uploads.ready(UPLOAD_FILES).is_empty() {
                    self.notice = Some((
                        StatusKind::Info,
                        "Choose at least one file before attaching.".into(),
                    ));
                    return Ok(None);
                }
                match self
                    .pages
                    .submit_with_uploads(
                        db,
                        scope,
                        credential,
                        "upload_files",
                        "core.knowledge.article.save",
                        json!({"article_id": self.article_id, "revision_id": revision_id, "version": version}),
                        &mut self.uploads,
                        "The files could not be attached.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.selected_revision = None;
                        self.notice = Some((StatusKind::Success, "Files attached.".into()));
                    }
                    Err(err) => {
                        self.notice = Some((StatusKind::Error, err.text()));
                    }
                }
            }
            "remove_file" => {
                let (public_id, (revision_id, version)) = revision_action(value)?;
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "remove_file",
                        "core.knowledge.article.save",
                        json!({
                            "article_id": self.article_id,
                            "revision_id": revision_id,
                            "version": version,
                            "remove_files": [public_id],
                        }),
                        "The file could not be removed.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.selected_revision = None;
                        self.notice = Some((StatusKind::Success, "Attachment removed.".into()));
                    }
                    Err(err) => {
                        self.notice = Some((StatusKind::Error, err.text()));
                    }
                }
            }
            "rate_article" => {
                let revision_id = value["key"]
                    .as_str()
                    .and_then(|id| id.parse::<i64>().ok())
                    .filter(|id| *id > 0)
                    .ok_or(Error::Invalid)?;
                let useful = match value["vote"].as_str().unwrap_or("") {
                    "yes" => Value::Bool(true),
                    "no" => Value::Bool(false),
                    "clear" => Value::Null,
                    _ => return Err(Error::Invalid),
                };
                if let Err(err) = self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "rate_article",
                        "core.knowledge.article.rate",
                        json!({"article_id": self.article_id, "revision_id": revision_id, "useful": useful}),
                        "Your vote could not be saved.",
                    )
                    .await?
                {
                    self.notice = Some((StatusKind::Error, err.text()));
                }
            }
            "search_records" => {
                let form = params::form_values_checked(value, "related", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.record_query = form
                    .get("record_search")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(100)
                    .collect();
            }
            "clear_record_search" => {
                self.record_query.clear();
            }
            "link_record" => {
                let raw = value["record"].as_str().ok_or(Error::Invalid)?;
                let (kind_key, rec_id) = raw.split_once(':').ok_or(Error::Invalid)?;
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "link_record",
                        "core.knowledge.article.link",
                        json!({
                            "article_id": self.article_id,
                            "record": {"kind": kind_key, "id": rec_id},
                        }),
                        "The record could not be linked.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.record_query.clear();
                        self.notice = Some((StatusKind::Success, "Record linked.".into()));
                    }
                    Err(err) => {
                        self.notice = Some((StatusKind::Error, err.text()));
                    }
                }
            }
            "unlink_record" => {
                let link_id =
                    params::positive_id(value["link_id"].as_str()).ok_or(Error::Invalid)?;
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "unlink_record",
                        "core.knowledge.article.unlink",
                        json!({
                            "article_id": self.article_id,
                            "link_id": link_id,
                        }),
                        "The record could not be unlinked.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.notice = Some((StatusKind::Success, "Link removed.".into()));
                    }
                    Err(err) => {
                        self.notice = Some((StatusKind::Error, err.text()));
                    }
                }
            }
            "open_localize" => {
                let rev = self
                    .pages
                    .knowledge
                    .revision(db, scope, self.article_id, None)
                    .await?;
                let langs = self.pages.knowledge.languages(db, scope).await?;
                let locs = self
                    .pages
                    .knowledge
                    .localizations(db, scope, self.article_id)
                    .await?;
                let Some(source_language) = locs.source_language.as_deref() else {
                    self.notice = Some((
                        StatusKind::Error,
                        "The source article is unavailable.".into(),
                    ));
                    return Ok(None);
                };
                let taken: Vec<&str> = std::iter::once(source_language)
                    .chain(std::iter::once(rev.language.as_str()))
                    .chain(locs.items.iter().map(|i| i.language.as_str()))
                    .collect();
                let first_lang = langs
                    .iter()
                    .find(|l| !taken.contains(&l.code.as_str()))
                    .map_or_else(String::new, |l| l.code.clone());
                self.localize_modal = Some(LocalizeModal {
                    language: first_lang,
                    title: rev.title.clone(),
                    error: None,
                });
            }
            "close_localize" => {
                self.localize_modal = None;
            }
            "localize_article" => {
                let form = params::form_values_checked(value, "localize", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let lang = form.get("language").cloned().unwrap_or_default();
                let title = form.get("title").cloned().unwrap_or_default();
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "localize_article",
                        "core.knowledge.article.localize",
                        json!({
                            "article_id": self.article_id,
                            "language": lang.trim(),
                            "title": title.trim(),
                        }),
                        "The translation could not be created.",
                    )
                    .await?
                {
                    Ok(out) => {
                        self.localize_modal = None;
                        let new_id = out["result"]["article_id"]
                            .as_i64()
                            .filter(|id| *id > 0)
                            .ok_or(Error::Internal)?;
                        return Ok(Some(LiveBody {
                            redirect: Some(article_path(new_id)),
                            flash: Some((StatusKind::Success, "Translation draft created.".into())),
                            ..LiveBody::default()
                        }));
                    }
                    Err(err) => {
                        if let Some(m) = &mut self.localize_modal {
                            m.language = lang;
                            m.title = title;
                            m.error = Some(err.text());
                        }
                    }
                }
            }
            "mark_current" => {
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "mark_current",
                        "core.knowledge.localization.mark_current",
                        super::translation_review(value, self.article_id)?,
                        "The translation could not be marked up to date.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.notice =
                            Some((StatusKind::Success, "Translation marked up to date.".into()));
                    }
                    Err(err) => {
                        self.notice = Some((StatusKind::Error, err.text()));
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }

    /// The revision an editor opens on, or `None` with a notice when the reader
    /// may not edit it or it is no longer the one shown.
    pub(super) async fn open_revision(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        base: (i64, i64),
    ) -> Result<Option<Revision>> {
        let (can_author, _, _, can_manage) = self.pages.capabilities(db, scope).await?;
        if !can_author {
            self.notice = Some((StatusKind::Error, bilibi_ui::forbidden("edit articles")));
            return Ok(None);
        }
        let rev = self
            .pages
            .knowledge
            .revision(db, scope, self.article_id, None)
            .await?;
        if base != self.shown
            || base != (rev.id, rev.version)
            || !can_edit_revision(&rev, scope.user(), can_author, can_manage)
        {
            self.notice = Some((StatusKind::Error, bilibi_ui::stale_record().into()));
            return Ok(None);
        }
        Ok(Some(rev))
    }

    async fn save_inline_field(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let field = value["field"].as_str().ok_or(Error::Invalid)?;
        if !INLINE_FIELDS.iter().any(|(k, _)| *k == field) {
            return Err(Error::Invalid);
        }
        let submitted = value["value"].as_str().ok_or(Error::Invalid)?;
        // The live host compares the original field value and supplies the
        // version it read. The owner checks this pair again under its lock.
        let revision_id = value["id"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or(Error::Invalid)?;
        let version = value["version"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or(Error::Invalid)?;
        if (revision_id, version) != self.shown {
            self.statuses
                .put(field, CommitStatus::stale(bilibi_ui::stale_record()));
            return Ok(());
        }

        let mut payload = json!({
            "article_id": self.article_id,
            "revision_id": revision_id,
            "version": version,
        });
        match field {
            "expires_at" if !submitted.trim().is_empty() => {
                let instant = value["timezone"]
                    .as_str()
                    .and_then(|name| jiff::tz::TimeZone::get(name).ok())
                    .and_then(|zone| {
                        submitted
                            .parse::<jiff::civil::DateTime>()
                            .ok()?
                            .to_zoned(zone)
                            .ok()
                    });
                let Some(at) = instant else {
                    self.statuses
                        .put(field, CommitStatus::Error("Choose a date and time.".into()));
                    return Ok(());
                };
                payload[field] = json!(at.timestamp().to_string());
            }
            "category_id" => {
                let trimmed = submitted.trim();
                payload["category_id"] = if trimmed.is_empty() {
                    Value::Null
                } else {
                    match trimmed.parse::<i64>().ok().filter(|n| *n > 0) {
                        Some(id) => json!(id),
                        None => {
                            self.statuses.put(
                                field,
                                CommitStatus::Error("Choose an existing category.".into()),
                            );
                            return Ok(());
                        }
                    }
                };
            }
            _ => {
                payload[field] = json!(submitted);
            }
        }

        let status = match self
            .pages
            .submit(
                db,
                scope,
                credential,
                "save_field",
                "core.knowledge.article.save",
                payload,
                "The change was not saved. Try again.",
            )
            .await?
        {
            Ok(_) => {
                self.selected_revision = None;
                CommitStatus::Saved
            }
            Err(Refusal::Fields(fields)) => {
                let reasons: Vec<&str> = fields.values().flatten().map(String::as_str).collect();
                CommitStatus::refusal(field_label(field), submitted, &reasons)
            }
            Err(Refusal::Message(msg)) => CommitStatus::Error(msg),
        };
        self.statuses.put(field, status);
        Ok(())
    }
}

impl LiveState<Scope, Error> for ArticlePage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(query) => self.apply_params(query)?,
                LiveInput::Event(value) => {
                    if let Some(body) = self
                        .handle(request.db, request.scope, request.credential, value)
                        .await?
                    {
                        return Ok(body);
                    }
                }
                LiveInput::Refresh => {}
            }
            self.view(request.db, request.scope).await
        })
    }

    fn panels(&self) -> Vec<PanelSpec> {
        vec![PanelSpec {
            id: HISTORY_ANCHOR.into(),
            embed: "audit.record-history".into(),
            path: HashMap::from([
                ("panel".into(), HISTORY_ANCHOR.into()),
                ("kinds".into(), ARTICLE_RECORD.into()),
                ("id".into(), self.article_id.to_string()),
            ]),
            query: HashMap::new(),
        }]
    }

    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
