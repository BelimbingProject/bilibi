use super::*;

// ------------------------------------------------------------------- holds

fn hold_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("id", "Hold"),
        BuiltinColumn::new("target", "Holds"),
        BuiltinColumn::new("reason", "Reason"),
        BuiltinColumn::new("placed", "Placed"),
        BuiltinColumn::new("status", "Status"),
    ]
}
enum HoldDialog {
    Place {
        values: HashMap<String, String>,
        errors: BTreeMap<String, Vec<String>>,
        person: PersonChoice,
        record: Box<RecordChoice>,
    },
    Release {
        hold: i64,
        /// What the hold keeps, as the list names it.
        target: String,
        values: HashMap<String, String>,
        errors: BTreeMap<String, Vec<String>>,
    },
}
pub(super) struct Holds {
    pages: Pages,
    pub(super) state: ListState,
    columns: KeptColumns,
    pub(super) rows_changed: bool,
    pub(super) rows: Vec<Hold>,
    /// What each listed hold keeps, as the list names it, by hold ID.
    targets: HashMap<i64, String>,
    dialog: Option<HoldDialog>,
    flash: Option<(StatusKind, String)>,
}
/// What a hold keeps, named as the hold's pickers name it: a person with
/// "(everything)", one record by its name and the noun of its kind ("John
/// Smith (contact)"). A record the reader cannot see, or that was removed,
/// is named by its kind alone.
fn target_text(
    target: &HoldTarget,
    names: &Names,
    records: &Records,
    resolved: &HashMap<(String, String), Resolved>,
) -> String {
    match target {
        HoldTarget::Person { person } => format!("{} (everything)", names.person(person.get())),
        HoldTarget::Record { kind, id } => {
            let noun = records.kind_nouns(kind).0;
            match resolved
                .get(&(kind.clone(), id.to_string()))
                .and_then(|record| record.label.as_deref())
            {
                Some(label) => format!("{label} ({noun})"),
                None => {
                    let mut chars = noun.chars();
                    let noun = chars
                        .next()
                        .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                        .unwrap_or_default();
                    format!("{noun} not available to you")
                }
            }
        }
    }
}
impl Holds {
    pub(super) fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            state: parse(query)?,
            // columns: HOLDS
            columns: KeptColumns::later(
                views.clone(),
                "base-privacy-holds",
                ListColumns::mount("privacy-holds", hold_columns()).map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows_changed: true,
            rows: Vec::new(),
            targets: HashMap::new(),
            dialog: None,
            flash: None,
        })
    }
    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match value
            .get("type")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?
        {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self
                .state
                .put_page(value.get("page").and_then(Value::as_str)),
            "grid" => match self
                .columns
                .handle(
                    db,
                    scope,
                    &params::string_values_checked(value, params::FIELD_LIMIT)
                        .map_err(Error::refused)?,
                )
                .await
            {
                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "clear-flash" => clear_flash(&mut self.flash, value),
            "new_hold" => {
                self.flash = None;
                self.dialog = Some(HoldDialog::Place {
                    values: HashMap::new(),
                    errors: BTreeMap::new(),
                    person: PersonChoice::default(),
                    record: Box::default(),
                });
            }
            "open_release" => {
                let hold = value
                    .get("value")
                    .and_then(Value::as_str)
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0);
                // Released or gone since the list was drawn: the redraw shows that.
                if self
                    .rows
                    .iter()
                    .any(|h| h.id == hold && h.released_at.is_none())
                {
                    self.flash = None;
                    self.dialog = Some(HoldDialog::Release {
                        hold,
                        target: self.targets.get(&hold).cloned().unwrap_or_default(),
                        values: HashMap::new(),
                        errors: BTreeMap::new(),
                    });
                }
            }
            "close_modal" => self.dialog = None,
            "hold_change" => {
                let kinds = self.pages.privacy.held_record_kinds();
                let Some(HoldDialog::Place {
                    values,
                    errors,
                    person,
                    record,
                }) = self.dialog.as_mut()
                else {
                    return Ok(());
                };
                let changed = params::form_values_checked(value, HOLD_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                drop_changed(errors, values, &changed);
                *values = changed;
                let query = values.get("person_id_search").cloned().unwrap_or_default();
                person
                    .search(&self.pages.records, db, scope, &query)
                    .await?;
                let query = values.get("record_search").cloned().unwrap_or_default();
                record
                    .search(&self.pages.records, db, scope, &kinds, &query)
                    .await?;
            }
            "pick_hold_record" => {
                let kinds = self.pages.privacy.held_record_kinds();
                if let Some(HoldDialog::Place { errors, record, .. }) = self.dialog.as_mut() {
                    record
                        .pick(&self.pages.records, db, scope, &kinds, value)
                        .await?;
                    if record.is_chosen() {
                        errors.remove("record");
                    }
                }
            }
            "change_hold_record" => {
                if let Some(HoldDialog::Place { record, .. }) = self.dialog.as_mut() {
                    record.clear();
                }
            }
            "pick_hold_person" => {
                if let Some(HoldDialog::Place { errors, person, .. }) = self.dialog.as_mut() {
                    person.pick(&self.pages.records, db, scope, value).await?;
                    if person.is_chosen() {
                        errors.remove("person_id");
                    }
                }
            }
            "change_hold_person" => {
                if let Some(HoldDialog::Place { person, .. }) = self.dialog.as_mut() {
                    person.clear();
                }
            }
            "place" => {
                let Some(HoldDialog::Place {
                    values,
                    errors,
                    person,
                    record,
                }) = self.dialog.as_mut()
                else {
                    return Ok(());
                };
                *values = params::form_values_checked(value, HOLD_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let text = |key: &str| {
                    values
                        .get(key)
                        .map(|v| v.trim().to_owned())
                        .unwrap_or_default()
                };
                let held = record.target();
                let reason = text("reason");
                let on_record = text("target") == "record";
                // Every missing value is named at once, under its own box.
                errors.clear();
                for (key, missing, message) in [
                    (
                        "person_id",
                        !on_record && !person.is_chosen(),
                        "Choose the person whose data the hold keeps.",
                    ),
                    (
                        "record",
                        on_record && held.is_none(),
                        "Choose the record the hold keeps.",
                    ),
                    ("reason", reason.is_empty(), "Enter a case reference."),
                ] {
                    if missing {
                        errors.insert(key.into(), vec![message.into()]);
                    }
                }
                if !errors.is_empty() {
                    self.flash = None;
                    return Ok(());
                }
                let input = if let (true, Some((kind, id))) = (on_record, &held) {
                    json!({"record_kind": kind, "record_id": id, "reason": reason})
                } else {
                    json!({"person_id": person.id(), "reason": reason})
                };
                match self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call(scope, credential, "place", "base.privacy.hold.place"),
                        input,
                    )
                    .await
                {
                    Ok(_) => {
                        self.dialog = None;
                        self.flash = Some((
                            StatusKind::Success,
                            "Legal hold placed. Erasure and sweeps now keep what it names.".into(),
                        ));
                    }
                    Err(error) => {
                        if let Some(HoldDialog::Place { errors, .. }) = self.dialog.as_mut() {
                            *errors = field_errors(&error);
                            // A person or record holds one active hold at a
                            // time: say so under the field that names it.
                            if errors.remove("version").is_some() {
                                let (key, message) = if on_record {
                                    ("record", "This record is already on hold. Release that hold to place a new one.")
                                } else {
                                    ("person_id", "This person is already on hold. Release that hold to place a new one.")
                                };
                                errors.insert(key.into(), vec![message.into()]);
                            }
                            // Removed since it was chosen: say so under Record.
                            if errors.remove("record_id").is_some()
                                | errors.remove("record_kind").is_some()
                            {
                                errors.insert(
                                    "record".into(),
                                    vec!["This record no longer exists. Choose another.".into()],
                                );
                            }
                        }
                        self.flash = Some(refusal(
                            error,
                            "place legal holds",
                            "The hold could not be placed.",
                        )?);
                    }
                }
            }
            "release" => {
                let Some(HoldDialog::Release { hold, target, .. }) = &self.dialog else {
                    return Ok(());
                };
                let (hold, target) = (*hold, target.clone());
                let values = params::form_values_checked(value, NOTE_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let note = values.get("note").cloned().unwrap_or_default();
                if note.trim().is_empty() {
                    self.flash = None;
                    self.dialog = Some(HoldDialog::Release {
                        hold,
                        target,
                        values,
                        errors: BTreeMap::from([(
                            "note".to_owned(),
                            vec!["Enter why the hold is released.".to_owned()],
                        )]),
                    });
                    return Ok(());
                }
                let input = json!({"id": hold, "reason": note});
                match self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call(scope, credential, "release", "base.privacy.hold.release"),
                        input,
                    )
                    .await
                {
                    Ok(_) => {
                        self.dialog = None;
                        self.flash = Some((StatusKind::Success, format!("Hold {hold} released. The next erasure or sweep acts on what it kept.")));
                    }
                    Err(error) => {
                        let mut errors = field_errors(&error);
                        if let Some(message) = errors.remove("reason") {
                            errors.insert("note".into(), message);
                        }
                        self.flash = Some(refusal(
                            error,
                            "release legal holds",
                            "The hold could not be released.",
                        )?);
                        self.dialog = Some(HoldDialog::Release {
                            hold,
                            target,
                            values,
                            errors,
                        });
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let search = self.state.search.trim().to_lowercase();
        let size = self.state.page_size as i64;
        let mut page = pages
            .privacy
            .holds_shown(db, scope, &search, self.state.offset() as i64, size)
            .await?;
        if self
            .state
            .clamp_to_last_page((page.total as u64).div_ceil(self.state.page_size), true)
        {
            page = pages
                .privacy
                .holds_shown(db, scope, &search, self.state.offset() as i64, size)
                .await?;
        }
        let client = db.get().await?;
        let display = display(&pages, client, scope).await?;
        let can_manage = effective_capabilities(&**client, scope)
            .await?
            .contains(HOLD_MANAGE);
        let counts = PageCounts::new(self.state.page, self.state.page_size, page.total as u64);
        self.rows = page.holds;
        let names = Names::read(
            &pages.directory,
            &**client,
            scope,
            self.rows.iter().flat_map(|hold| {
                let mut ids = vec![(Who::User, hold.placed_by)];
                if let HoldTarget::Person { person } = &hold.target {
                    ids.push((Who::Person, person.get()));
                }
                ids
            }),
        )
        .await;
        // Held records are named with the reader's permissions, as the
        // picker that chose them named them.
        let references: Vec<Reference> = self
            .rows
            .iter()
            .filter_map(|hold| match &hold.target {
                HoldTarget::Record { kind, id } => {
                    Some(Reference::new(kind.as_str(), id.to_string()))
                }
                HoldTarget::Person { .. } => None,
            })
            .collect();
        let resolved: HashMap<(String, String), Resolved> = if references.is_empty() {
            HashMap::new()
        } else {
            pages
                .records
                .resolve(db, scope, &references)
                .await?
                .into_iter()
                .map(|record| {
                    (
                        (record.reference.kind.clone(), record.reference.id.clone()),
                        record,
                    )
                })
                .collect()
        };
        self.targets = self
            .rows
            .iter()
            .map(|hold| {
                (
                    hold.id,
                    target_text(&hold.target, &names, &pages.records, &resolved),
                )
            })
            .collect();
        if self.rows_changed {
            self.columns.load(&self.rows, |row| row.id.to_string());
        }
        let actions = if can_manage {
            render(CreateButton {
                noun: "Hold",
                id: "privacy-new-hold",
                event: "new_hold",
                button_type: "button",
                ..CreateButton::default()
            })?
        } else {
            Html::EMPTY
        };
        let header = render(Header {
            title: Html::text("Legal holds"),
            subtitle: HOLDS_DESCRIPTION,
            actions,
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let mut body = render(FilterToolbar::new(
            "privacy-holds-filters",
            vec![ToolbarControl::search(
                "privacy-holds-search",
                "search",
                "Search holds",
                &form["search"],
                "Search by hold, target or reason...",
            )],
        ))?;
        let mut rows = Vec::with_capacity(self.rows.len());
        for hold in &self.rows {
            let key = hold.id.to_string();
            let status = match &hold.released_at {
                None => render(Badge::status(BadgeKind::Warning, "Active"))?,
                Some(at) => {
                    let mut body = Html::text("Released ");
                    body.push(&when(
                        &display,
                        &format!("privacy-hold-{key}-released"),
                        Some(at),
                    )?);
                    render(Badge {
                        kind: BadgeKind::Neutral,
                        dot: true,
                        class: "",
                        body,
                    })?
                }
            };
            let mut row = FlexRow::new(key.clone())
                .slot(
                    "id",
                    render(Mono {
                        text: &format!("#{key}"),
                    })?,
                )
                .slot(
                    "target",
                    Html::text(self.targets.get(&hold.id).map_or("", String::as_str)),
                )
                .slot("reason", Html::text(&hold.reason))
                .slot("placed", {
                    let mut v = when(
                        &display,
                        &format!("privacy-hold-{key}-placed"),
                        Some(&hold.placed_at),
                    )?;
                    v.push(&Html::text(&format!(" by {}", names.user(hold.placed_by))));
                    v
                })
                .slot("status", status);
            row.dom_id = Some(format!("privacy-hold-{key}"));
            if can_manage && hold.released_at.is_none() {
                let id = format!("privacy-hold-release-{key}");
                row.actions = render(IconButton {
                    id: &id,
                    kind: IconKind::Neutral,
                    event: "open_release",
                    name: "value",
                    value: &key,
                    ..IconButton::new("lock-open", "Release hold")
                })?;
            }
            rows.push(row);
        }
        HOLDS
            .load(
                db,
                scope,
                &mut self.columns,
                self.rows.iter().map(|hold| hold.id),
            )
            .await?;
        let mut table =
            FlexTable::new("privacy-holds", self.columns.flex_columns(), rows).pagination(
                Pagination::new("privacy-holds-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
        table.caption = "Legal holds";
        table.framed = false;
        table.actions = can_manage;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if search.is_empty() {
                "No legal holds."
            } else {
                "No holds match this search."
            })));
        }
        body.push(&render(Card {
            id: "privacy-holds-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        let cancel = || {
            render(Button {
                button_type: "button",
                event: "close_modal",
                body: Html::text("Cancel"),
                ..Button::default()
            })
        };
        let dialog = match &self.dialog {
            Some(HoldDialog::Place {
                values,
                errors,
                person,
                record,
            }) => {
                let field = |key: &str, label: &str| {
                    Field::in_form(HOLD_FORM, key)
                        .id(format!("privacy-hold-{}", key.replace('_', "-")))
                        .label(label)
                        .value(values.get(key).cloned().unwrap_or_default())
                        .errors(sentences(errors, key, label))
                };
                let mut fields = render(
                    field("target", "Hold")
                        .kind(InputKind::Select)
                        .options(vec![
                            Choice::new("Everything about a person", "person"),
                            Choice::new("One record", "record"),
                        ])
                        .required(),
                )?;
                if values.get("target").map(String::as_str) == Some("record") {
                    fields.push(&render(record.picker(
                        &self.pages.records,
                        "privacy-hold-record",
                        HOLD_FORM,
                        ("pick_hold_record", "change_hold_record"),
                        sentences(errors, "record", "Record"),
                    ))?);
                } else {
                    fields.push(&render(person.picker(
                        "privacy-hold-person-id",
                        HOLD_FORM,
                        ("pick_hold_person", "change_hold_person"),
                        sentences(errors, "person_id", "Person"),
                    ))?);
                }
                fields.push(&render(
                    field("reason", "Reason")
                        .hint("A case reference, never personal data.")
                        .required(),
                )?);
                let mut actions = cancel()?;
                actions.push(&render(Button {
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    body: Html::text("Place hold"),
                    ..Button::default()
                })?);
                let form = Form {
                    id: "privacy-hold-form",
                    event: "hold_change",
                    change: true,
                    body: fields,
                    actions,
                    ..Form::default()
                }
                .submit_event_unvalidated("place")
                .map_err(|_| Error::Internal)?;
                render(Modal {
                    id: "privacy-hold-modal",
                    title: "Place a legal hold",
                    cancel_event: "close_modal",
                    description:
                        "Erasure and retention sweeps keep what a hold names until it is released.",
                    flash: Some(flash_map(&self.flash)),
                    body: form,
                    ..Modal::default()
                })?
            }
            Some(HoldDialog::Release {
                target,
                values,
                errors,
                ..
            }) => {
                let field = Field::in_form(NOTE_FORM, "note")
                    .id("privacy-release-note")
                    .label("Why it is released")
                    .kind(InputKind::Textarea)
                    .value(values.get("note").cloned().unwrap_or_default())
                    .errors(sentences(errors, "note", "Why it is released"))
                    .required();
                let mut actions = cancel()?;
                actions.push(&render(Button {
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    body: Html::text("Release hold"),
                    ..Button::default()
                })?);
                let title = format!("Release hold on {target}");
                render(Modal {
                    id: "privacy-release-modal",
                    title: &title,
                    cancel_event: "close_modal",
                    description: "The next erasure or sweep acts on what the hold kept.",
                    flash: Some(flash_map(&self.flash)),
                    body: Form {
                        id: "privacy-release-form",
                        event: "release",
                        body: render(field)?,
                        actions,
                        ..Form::default()
                    }
                    .submit_event_unvalidated("")
                    .map_err(|_| Error::Internal)?,
                    ..Modal::default()
                })?
            }
            None => Html::EMPTY,
        };
        PageView {
            id: "privacy-holds",
            flash: if self.dialog.is_some() {
                NO_FLASH
            } else {
                flash_map(&self.flash)
            },
            header,
            body,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}
