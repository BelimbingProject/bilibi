//! The events of the relationships page and what their writes refuse.
use super::*;

impl LinksPage {
    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let kind = get(value, "type");
        if !matches!(kind, "grid" | "validate") {
            self.flash.clear();
        }
        if paginate(&mut self.list, kind, value)? {
            return Ok(());
        }
        match kind {
            "grid" => {
                self.columns.handle(db, scope, &values_of(value)?).await;
            }
            "new" => {
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                // The form opens with today as the start.
                let today = bilibi_datetime::company_today(&**client, scope, Some(self.company))
                    .await?
                    .to_string();
                db.release();
                let roles = self.roles(db, scope).await?;
                self.modal = Some(LinkModal {
                    editing: None,
                    ending: false,
                    values: HashMap::from([
                        ("target_kind".to_owned(), "organisation".to_owned()),
                        ("effective_from".to_owned(), today),
                    ]),
                    errors: Vec::new(),
                    roles,
                    query: String::new(),
                    hits: Vec::new(),
                    chosen: None,
                });
            }
            "edit" | "end" => {
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                db.release();
                match self.find(db, scope, link_id(value)?).await? {
                    Some(entry) => {
                        let client = db.get().await?;
                        if let Err(error) =
                            crate::relationships::authorize_role(&**client, scope, &entry.role.code)
                                .await
                        {
                            return access(error, &mut self.flash);
                        }
                        let dates = &entry.relationship.dates;
                        let mut values = HashMap::from([
                            (
                                "effective_from".to_owned(),
                                dates
                                    .from()
                                    .map_or(String::new(), |d| d.as_str().to_owned()),
                            ),
                            (
                                "effective_to".to_owned(),
                                dates.to().map_or(String::new(), |d| d.as_str().to_owned()),
                            ),
                        ]);
                        if kind == "end" {
                            let source = entry.relationship.source_organisation_id;
                            let today =
                                bilibi_datetime::company_today(&**client, scope, Some(source))
                                    .await?;
                            values.insert("effective_to".into(), today.to_string());
                        }
                        self.modal = Some(LinkModal {
                            editing: Some(entry),
                            ending: kind == "end",
                            values,
                            errors: Vec::new(),
                            roles: Vec::new(),
                            query: String::new(),
                            hits: Vec::new(),
                            chosen: None,
                        });
                    }
                    None => self.flash.error("Relationship not found."),
                }
            }
            "close_modal" => self.modal = None,
            "validate" => {
                if let Some(modal) = self.modal.as_mut() {
                    let kind = modal.kind();
                    modal.values = values_of(value)?;
                    let query: String = modal
                        .values
                        .get(PARTY_SEARCH)
                        .map(|text| text.chars().take(100).collect())
                        .unwrap_or_default();
                    if kind != modal.kind() {
                        // The picker the radio replaced keeps nothing it showed.
                        modal.errors.retain(|e| e.field != "target");
                        modal.chosen = None;
                        modal.query.clear();
                        modal.hits.clear();
                    } else if query != modal.query {
                        modal.query = query;
                        modal.hits = if modal.query.trim().is_empty() {
                            Vec::new()
                        } else {
                            let own = self.company.get().to_string();
                            let mut hits = self
                                .shared
                                .records
                                .search(db, scope, &[kind], &modal.query)
                                .await?;
                            // A company cannot relate to itself.
                            hits.retain(|hit| !(hit.kind == "company" && hit.id == own));
                            hits
                        };
                    }
                }
            }
            "pick_party" => {
                let Some(modal) = self.modal.as_mut() else {
                    return Ok(());
                };
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|record| record.split_once(':'))
                    .filter(|(kind, _)| *kind == modal.kind())
                    .ok_or(Error::Invalid)?;
                modal.chosen = self
                    .shared
                    .records
                    .resolve(db, scope, &[Reference::new(kind, id)])
                    .await?
                    .into_iter()
                    .next()
                    .filter(|chosen| chosen.label.is_some());
                modal.errors.retain(|e| e.field != "target");
                modal.query.clear();
                modal.hits.clear();
            }
            "clear_party" => {
                if let Some(modal) = self.modal.as_mut() {
                    modal.chosen = None;
                }
            }
            "save_relationship" => {
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                db.release();
                let Some(modal) = self.modal.as_mut() else {
                    return Ok(());
                };
                modal.values = values_of(value)?;
                if modal.ending {
                    let Some(entry) = modal.editing.as_ref() else {
                        return Err(Error::Internal);
                    };
                    let date = modal
                        .values
                        .get("effective_to")
                        .cloned()
                        .unwrap_or_default();
                    let Ok(date) = CalendarDate::try_from(date) else {
                        modal.errors =
                            vec![FieldError::new("effective_to", "choose a valid end date")];
                        return Ok(());
                    };
                    let input = json!({"relationship_id": entry.relationship.id.get(), "version": entry.relationship.version, "effective_to": date.as_str()});
                    match self
                        .shared
                        .write(
                            db,
                            scope,
                            credential,
                            "save_relationship",
                            "core.company.relationship.end",
                            input,
                        )
                        .await?
                    {
                        Ok(()) => {
                            self.modal = None;
                            self.flash
                                .success("Relationship ended. Its history is kept.");
                        }
                        Err(error) => self.write_error(error, true),
                    }
                    return Ok(());
                }
                let mut errors = Vec::new();
                let dates = parse_dates(&modal.values, &mut errors);
                match modal.editing.clone() {
                    Some(entry) => {
                        let Some(dates) = dates else {
                            modal.errors = errors;
                            return Ok(());
                        };
                        let mut input = json!({"relationship_id": entry.relationship.id.get(), "version": entry.relationship.version});
                        days(&mut input, &dates);
                        match self
                            .shared
                            .write(
                                db,
                                scope,
                                credential,
                                "save_relationship",
                                "core.company.relationship.update",
                                input,
                            )
                            .await?
                        {
                            Ok(()) => {
                                self.modal = None;
                                self.flash.success("Relationship updated.");
                            }
                            Err(error) => self.write_error(error, true),
                        }
                    }
                    None => {
                        let text = |key: &str| modal.values.get(key).cloned().unwrap_or_default();
                        let chosen = modal
                            .chosen
                            .as_ref()
                            .filter(|chosen| chosen.reference.kind == modal.kind())
                            .and_then(|chosen| chosen.id.parse::<i64>().ok());
                        let target = match (modal.kind(), chosen) {
                            ("person", Some(id)) => PersonId::new(id).ok().map(PartyId::Person),
                            (_, Some(id)) => {
                                OrganisationId::new(id).ok().map(PartyId::Organisation)
                            }
                            _ => None,
                        };
                        if target.is_none() {
                            errors.push(FieldError::new("target", "can't be blank"));
                        }
                        let role_id = text("role_id")
                            .parse()
                            .ok()
                            .and_then(|id| RelationshipRoleId::new(id).ok());
                        if role_id.is_none() {
                            errors.push(FieldError::new("role_id", "can't be blank"));
                        }
                        let (Some(target), Some(role_id), Some(dates)) = (target, role_id, dates)
                        else {
                            modal.errors = errors;
                            return Ok(());
                        };
                        let (target_kind, target_id) = match target {
                            PartyId::Organisation(id) => ("organisation", id.get()),
                            PartyId::Person(id) => ("person", id.get()),
                        };
                        let mut input = json!({"source_organisation_id": self.company.get(), "target_kind": target_kind, "target_id": target_id, "role_id": role_id.get()});
                        days(&mut input, &dates);
                        match self
                            .shared
                            .write(
                                db,
                                scope,
                                credential,
                                "save_relationship",
                                "core.company.relationship.assign",
                                input,
                            )
                            .await?
                        {
                            Ok(()) => {
                                self.modal = None;
                                self.flash.success("Relationship established.");
                            }
                            Err(error) => self.write_error(error, false),
                        }
                    }
                }
            }
            "request_unlink" => {
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                db.release();
                match self.find(db, scope, link_id(value)?).await? {
                    Some(entry) => {
                        let client = db.get().await?;
                        if let Err(error) =
                            crate::relationships::authorize_role(&**client, scope, &entry.role.code)
                                .await
                        {
                            return access(error, &mut self.flash);
                        }
                        self.pending_unlink = Some(entry);
                    }
                    None => self.flash.error("Relationship not found."),
                }
            }
            "cancel_unlink" => self.pending_unlink = None,
            "unlink" => {
                let Some(entry) = self.pending_unlink.take() else {
                    return Ok(());
                };
                let client = db.get().await?;
                if !self.guard(&**client, scope).await? {
                    return Ok(());
                }
                db.release();
                let input = json!({"relationship_id": entry.relationship.id.get(), "version": entry.relationship.version});
                match self
                    .shared
                    .write(
                        db,
                        scope,
                        credential,
                        "unlink",
                        "core.company.relationship.unlink",
                        input,
                    )
                    .await?
                {
                    Ok(()) => self
                        .flash
                        .success("Relationship unlinked. It stays in the history."),
                    Err(error) => self.write_error(error, true),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    /// A refused or failed write, as a message. `existing` is a write to
    /// a link that already exists, whose `Invalid` can only name the other
    /// company; a new link's field errors go back to its form.
    fn write_error(&mut self, error: WriteError, existing: bool) {
        match error {
            WriteError::Access(Error::Forbidden) => self.flash.error(admin_denied()),
            WriteError::Access(Error::Refused(message)) => self.flash.error(message),
            WriteError::Access(_) => self
                .flash
                .error("The relationship was not saved. Reload the page and try again."),
            WriteError::Archived => self.flash.error(ARCHIVED),
            WriteError::Stale => self.flash.error(bilibi_ui::stale_record()),
            WriteError::NotFound => {
                self.modal = None;
                self.flash
                    .error("That relationship had already been unlinked.");
            }
            WriteError::InUse => self.flash.error("Could not change the relationship."),
            WriteError::Invalid(errors) => {
                if let Some(modal) = self
                    .modal
                    .as_mut()
                    .filter(|_| !existing || errors.iter().any(|e| e.field != "target"))
                {
                    modal.errors = errors;
                } else if errors.iter().any(|e| e.field == "target") {
                    self.flash.error(OTHER_ARCHIVED);
                } else {
                    self.flash.error("Could not change the relationship.");
                }
            }
        }
    }
}

/// The form's two optional calendar days; a bad day or a reversed pair is a
/// field error in the source's words.
fn parse_dates(
    values: &HashMap<String, String>,
    errors: &mut Vec<FieldError>,
) -> Option<EffectiveDates> {
    let mut date =
        |key: &'static str| match values.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
            None => Ok(None),
            Some(text) => match CalendarDate::try_from(text.to_owned()) {
                Ok(date) => Ok(Some(date)),
                Err(_) => {
                    errors.push(FieldError::new(key, "is not a valid date"));
                    Err(())
                }
            },
        };
    let from = date("effective_from");
    let to = date("effective_to");
    let (Ok(from), Ok(to)) = (from, to) else {
        return None;
    };
    match EffectiveDates::new(from, to) {
        Ok(dates) => Some(dates),
        Err(_) => {
            errors.push(FieldError::new(
                "effective_to",
                "must be on or after effective from date",
            ));
            None
        }
    }
}
