//! The page's events and the writes behind them.
use super::*;

impl Detail {
    async fn save_field(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let field = value["field"].as_str().ok_or(Error::Invalid)?;
        if !FIELDS.iter().any(|(key, _)| *key == field)
            || value["id"].as_str() != Some(&self.id.to_string())
        {
            return Err(Error::Invalid);
        }
        let submitted = value["value"].as_str().ok_or(Error::Invalid)?;
        let version = value["version"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or(Error::Invalid)?;
        let mut patch = json!({});
        patch[field] = match (field, submitted.trim()) {
            ("related_document_id" | "related_revision_id", "") => Value::Null,
            ("related_document_id", id) => match id.parse::<i64>() {
                Ok(id) if id > 0 => json!(id),
                _ => {
                    self.statuses.put(
                        field,
                        CommitStatus::Error(
                            "Related document needs a positive document ID.".into(),
                        ),
                    );
                    return Ok(());
                }
            },
            ("related_revision_id", id) => {
                id.parse::<i64>().map_or_else(|_| json!(id), |id| json!(id))
            }
            _ => json!(submitted),
        };
        if field == "related_document_id" && !patch[field].is_null() {
            let current = self.pages.documents.get(db, scope, self.id).await?;
            if current.related_document_id.is_none() {
                patch["relation"] = json!("supersedes");
            }
        }
        let status = match self
            .pages
            .submit(
                db,
                scope,
                credential,
                "save_field",
                "core.document.update",
                json!({"id": self.id, "version": version, "patch": patch}),
                "The change was not saved. Try again.",
            )
            .await?
        {
            Ok(result) => {
                if field == "expires_on"
                    && !submitted.trim().is_empty()
                    && result["result"]["expiry_reminder"]["status"] == "missing"
                {
                    let reason = result["result"]["expiry_reminder"]["reason"].as_str();
                    let note = match reason {
                        Some(crate::REASON_NO_ACTIVITY_ACCESS) => {
                            "Expiry date saved without a reminder. Ask someone with Activities access to set one."
                        }
                        _ => "Expiry date saved without a reminder.",
                    };
                    self.flash = Some((StatusKind::Info, note.into()));
                }
                CommitStatus::Saved
            }
            Err(Refusal::Fields(fields)) => {
                let reasons: Vec<&str> = fields.values().flatten().map(String::as_str).collect();
                CommitStatus::refusal(label(field), submitted, &reasons)
            }
            Err(Refusal::Message(message)) => CommitStatus::Error(message),
        };
        self.statuses.put(field, status);
        Ok(())
    }

    pub(super) async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        let name = event(value)?;
        if let Some(dialog) = &mut self.dialog {
            if dialog
                .event(db, &self.pages, scope, name, value, &mut self.uploads)
                .await?
            {
                return Ok(None);
            }
        }
        match self
            .cover
            .handle(db, &self.pages, scope, credential, self.id, name, value)
            .await?
        {
            reminder::Outcome::NotMine => {}
            reminder::Outcome::Handled(flash) => {
                if flash.is_some() {
                    self.flash = flash;
                }
                return Ok(None);
            }
            reminder::Outcome::OpenShare => {
                let _ = self
                    .staff_sharing
                    .handle(
                        db,
                        &self.pages,
                        scope,
                        credential,
                        self.id,
                        "open_share",
                        &json!({}),
                    )
                    .await?;
                return Ok(None);
            }
        }
        if let customers::Outcome::Handled(flash) = self
            .staff_sharing
            .handle(db, &self.pages, scope, credential, self.id, name, value)
            .await?
        {
            if flash.is_some() {
                self.flash = flash;
            }
            return Ok(None);
        }
        if let customers::Outcome::Handled(flash) = self
            .customers
            .handle(db, &self.pages, scope, credential, self.id, name, value)
            .await?
        {
            if flash.is_some() {
                self.flash = flash;
            }
            return Ok(None);
        }
        match name {
            "save_field" => self.save_field(db, scope, credential, value).await?,
            "save_custom_field" => self.save_custom_field(db, scope, credential, value).await?,
            "custom_reference_change" => self.search_custom_reference(db, scope, value).await?,
            PICK_CUSTOM => {
                let record = value["record"].as_str().ok_or(Error::Invalid)?;
                let key = value["key"].as_str().ok_or(Error::Invalid)?;
                self.save_custom_reference(db, scope, credential, key, Some(record))
                    .await?
            }
            CLEAR_CUSTOM => {
                let key = value["key"].as_str().ok_or(Error::Invalid)?;
                self.save_custom_reference(db, scope, credential, key, None)
                    .await?
            }
            "related_change" => self.search(db, scope, value).await?,
            "link" => {
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|v| v.split_once(':'))
                    .ok_or(Error::Invalid)?;
                let input = json!({"id": self.id, "record": {"kind": kind, "id": id}});
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "link",
                        "core.document.link",
                        input,
                        "The record was not linked. Try again.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.query.clear();
                        self.hits.clear();
                        self.statuses.put("related", CommitStatus::Saved);
                    }
                    Err(refusal) => self.statuses.put(
                        "related",
                        CommitStatus::Error(bilibi_ui::error_sentence(
                            "Related record",
                            &refusal.text(),
                        )),
                    ),
                }
            }
            "clear_pick" => {
                self.query.clear();
                self.hits.clear();
            }
            "request_unlink" => {
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|v| v.split_once(':'))
                    .ok_or(Error::Invalid)?;
                self.confirm = Some(Confirm::Unlink(Reference::new(kind, id)));
            }
            "request_delete" => self.confirm = Some(Confirm::Delete),
            "request_unshare" => {
                let grant = value["grant"]
                    .as_str()
                    .and_then(|value| value.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                self.confirm = Some(Confirm::Unshare(grant));
            }
            "mark" => {
                let mark = value["mark"].as_str().ok_or(Error::Invalid)?;
                let current = self.marks(db, scope).await?;
                let input = match mark {
                    "favourite" => json!({"id": self.id, "favourite": !current.favourite}),
                    "following" => json!({"id": self.id, "following": !current.following}),
                    _ => return Err(Error::Invalid),
                };
                if let Err(refusal) = self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "mark",
                        "core.document.mark",
                        input,
                        "The mark was not saved. Try again.",
                    )
                    .await?
                {
                    self.flash = Some((StatusKind::Error, refusal.text()));
                }
            }
            "copy" => {
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "copy",
                        "core.document.copy",
                        json!({"id": self.id}),
                        "The document was not copied. Try again.",
                    )
                    .await?
                {
                    Ok(created) => {
                        if let Some(id) = created["result"]["id"].as_i64() {
                            return Ok(Some(LiveBody {
                                redirect: Some(path(id)),
                                flash: Some((
                                    StatusKind::Success,
                                    "Document copied. Only you can see the copy until you share it."
                                        .into(),
                                )),
                                ..LiveBody::default()
                            }));
                        }
                    }
                    Err(refusal) => self.flash = Some((StatusKind::Error, refusal.text())),
                }
            }
            "request_merge" => {
                let duplicate = value["duplicate"]
                    .as_str()
                    .and_then(|value| value.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                self.confirm = Some(Confirm::Merge(duplicate));
            }
            "merge" => {
                let Some(Confirm::Merge(duplicate)) = self.confirm.take() else {
                    return Ok(None);
                };
                let survivor = self.pages.documents.get(db, scope, self.id).await?;
                let source = self.pages.documents.get(db, scope, duplicate).await?;
                let input = json!({
                    "id": self.id,
                    "version": survivor.version,
                    "merge": [{"id": duplicate, "version": source.version}],
                });
                self.flash = Some(
                    match self
                        .pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "merge",
                            "core.document.merge",
                            input,
                            "The documents were not merged. Try again.",
                        )
                        .await?
                    {
                        Ok(merged) => (
                            StatusKind::Success,
                            format!(
                                "Merged “{}” into this document: {} revisions moved, and the duplicate was removed.",
                                source.name,
                                merged["result"]["revisions_moved"].as_i64().unwrap_or(0)
                            ),
                        ),
                        Err(refusal) => (StatusKind::Error, refusal.text()),
                    },
                );
            }
            "cancel_confirm" => self.confirm = None,
            "unlink" => {
                let Some(Confirm::Unlink(record)) = self.confirm.take() else {
                    return Ok(None);
                };
                let input =
                    json!({"id": self.id, "record": {"kind": record.kind, "id": record.id}});
                self.flash = Some(
                    match self
                        .pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "unlink",
                            "core.document.unlink",
                            input,
                            "The link was not removed. Try again.",
                        )
                        .await?
                    {
                        Ok(_) => (StatusKind::Success, "Link removed.".into()),
                        Err(refusal) => (StatusKind::Error, refusal.text()),
                    },
                );
            }
            "delete" => {
                if self.confirm.take() != Some(Confirm::Delete) {
                    return Ok(None);
                }
                let document = self.pages.documents.get(db, scope, self.id).await?;
                let input = json!({"id": self.id, "version": document.version});
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "delete",
                        "core.document.delete",
                        input,
                        "The document was not deleted. Try again.",
                    )
                    .await?
                {
                    Ok(_) => {
                        return Ok(Some(LiveBody {
                            redirect: Some(INDEX.into()),
                            flash: Some((StatusKind::Success, "Document deleted.".into())),
                            ..LiveBody::default()
                        }));
                    }
                    Err(refusal) => self.flash = Some((StatusKind::Error, refusal.text())),
                }
            }
            "unshare" => {
                let Some(Confirm::Unshare(grant)) = self.confirm.take() else {
                    return Ok(None);
                };
                self.flash = Some(
                    match self
                        .pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "unshare",
                            "core.document.unshare",
                            json!({"id": self.id, "grant": grant}),
                            "Access was not removed. Try again.",
                        )
                        .await?
                    {
                        Ok(_) => (StatusKind::Success, "Access removed.".into()),
                        Err(refusal) => (StatusKind::Error, refusal.text()),
                    },
                );
            }
            "new_revision" => {
                let document = self.pages.documents.get(db, scope, self.id).await?;
                if document.source == Source::Internal && scope.current_company().is_none() {
                    self.flash = Some((StatusKind::Error, crate::model::NO_DESK.into()));
                } else if self
                    .pages
                    .documents
                    .may_change(db, scope, &document)
                    .await?
                {
                    let revisions = self.pages.documents.revisions(db, scope, self.id).await?;
                    self.uploads.clear(dialog::UPLOAD);
                    self.dialog = Some(NewRevision::new(
                        document.source,
                        document.revision,
                        &revisions,
                    ));
                }
            }
            "close_modal" => {
                if let Some(mut dialog) = self.dialog.take() {
                    dialog.discard(db, &self.pages, scope).await;
                }
            }
            "add_revision" => {
                let document = self.pages.documents.get(db, scope, self.id).await?;
                let pages = self.pages.shared();
                let Some(dialog) = &mut self.dialog else {
                    return Ok(None);
                };
                if dialog
                    .submit(
                        db,
                        &pages,
                        scope,
                        credential,
                        self.id,
                        document.version,
                        value,
                    )
                    .await?
                {
                    self.dialog = None;
                    self.flash = Some((StatusKind::Success, "Revision added.".into()));
                }
            }
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.revisions.handle(db, scope, &values).await;
            }
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
