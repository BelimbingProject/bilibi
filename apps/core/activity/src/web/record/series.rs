//! Change series and Delete for a repeating activity.
use super::*;

/// The Change series dialog: which occurrences, the values to give them,
/// and what the last save refused.
pub(super) struct SeriesForm {
    pub(super) clock: Clock,
    pub(super) values: HashMap<String, String>,
    pub(super) errors: Vec<String>,
}
impl SeriesForm {
    pub(super) fn new(a: &Activity, clock: &Clock) -> Self {
        let values = HashMap::from([
            ("apply".to_owned(), "following".to_owned()),
            ("title".to_owned(), a.title.clone()),
            ("starts_at".to_owned(), clock.local(a.starts_at)),
            ("ends_at".to_owned(), clock.local(a.ends_at)),
            ("due_at".to_owned(), clock.local(a.due_at)),
            (
                "location".to_owned(),
                a.location.clone().unwrap_or_default(),
            ),
            (
                "description".to_owned(),
                a.description.clone().unwrap_or_default(),
            ),
        ]);
        Self {
            clock: clock.clone(),
            values,
            errors: Vec::new(),
        }
    }
    fn value(&self, key: &str) -> &str {
        self.values.get(key).map_or("", String::as_str)
    }
    /// The patch: only the values that differ from this occurrence's.
    fn patch(&self, a: &Activity) -> std::result::Result<Value, Vec<String>> {
        let mut patch = json!({});
        let mut errors = Vec::new();
        let title = self.value("title").trim();
        if title != a.title {
            patch["title"] = json!(title);
        }
        let keys: &[&str] = match a.shape() {
            Shape::Call | Shape::Meeting => &["starts_at", "ends_at"],
            Shape::Task => &["due_at"],
            Shape::Note => &[],
        };
        for key in keys {
            let stored = match *key {
                "starts_at" => a.starts_at,
                "ends_at" => a.ends_at,
                _ => a.due_at,
            };
            match self.clock.parse(self.value(key)) {
                Ok(at) if at != stored => {
                    patch[*key] = json!(at.map(|t| t.to_string()).unwrap_or_default())
                }
                Ok(_) => {}
                Err(()) => errors.push(bilibi_ui::error_sentence(
                    label(key),
                    "is not a date and time",
                )),
            }
        }
        for (key, stored) in [
            ("location", a.location.as_deref()),
            ("description", a.description.as_deref()),
        ] {
            if key == "location" && a.shape() != Shape::Meeting {
                continue;
            }
            let value = self.value(key).trim();
            if value != stored.unwrap_or_default() {
                patch[key] = json!(value);
            }
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        if patch.as_object().is_none_or(|p| p.is_empty()) {
            return Err(vec!["Change at least one value first.".to_owned()]);
        }
        Ok(patch)
    }
}

impl Detail {
    /// Change series: the dialog's values to this occurrence and the later
    /// ones, or to all of them.
    pub(super) async fn update_series(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let form = params::form_values_checked(value, "series", LIMIT).map_err(Error::refused)?;
        let Some(dialog) = &mut self.series_form else {
            return Ok(());
        };
        for (key, value) in form {
            dialog.values.insert(key, value);
        }
        let a = self.pages.activities.get(db, scope, self.id).await?;
        let patch = match dialog.patch(&a) {
            Ok(patch) => patch,
            Err(errors) => {
                dialog.errors = errors;
                return Ok(());
            }
        };
        let apply = match dialog.value("apply") {
            "all" => "all",
            _ => "following",
        };
        let input = json!({"id": self.id, "version": a.version, "apply": apply, "patch": patch});
        match self
            .submit(
                db,
                scope,
                credential,
                "update_series",
                "core.activity.update_series",
                input,
            )
            .await?
        {
            Ok(result) => {
                let count = result["result"]["updated"].as_array().map_or(0, Vec::len);
                self.series_form = None;
                self.flash = Some((
                    StatusKind::Success,
                    match count {
                        1 => "1 occurrence changed.".to_owned(),
                        n => format!("{n} occurrences changed."),
                    },
                ));
            }
            Err(refusal) => {
                if let Some(dialog) = &mut self.series_form {
                    dialog.errors = vec![Self::refused(refusal)];
                }
            }
        }
        Ok(())
    }

    /// Delete on an occurrence: only it, it and the later ones, or all.
    pub(super) async fn delete_series(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        // The version the dialog opened with: an edit made since is refused.
        let Some((version, _)) = self.delete_dialog else {
            return Ok(None);
        };
        let form = params::form_values_checked(value, "delete", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        let apply = form.get("apply").map_or("one", String::as_str);
        let outcome = match apply {
            "following" | "all" => self
                .submit(
                    db,
                    scope,
                    credential,
                    "delete_series",
                    "core.activity.delete_series",
                    json!({"id": self.id, "version": version, "apply": apply}),
                )
                .await?
                .map(|result| result["result"]["deleted"].as_array().map_or(0, Vec::len)),
            _ => self
                .submit(
                    db,
                    scope,
                    credential,
                    "delete_series",
                    "core.activity.delete",
                    json!({"id": self.id, "version": version}),
                )
                .await?
                .map(|_| 1),
        };
        match outcome {
            Ok(count) => Ok(Some(LiveBody {
                redirect: Some("/activities".into()),
                flash: Some((StatusKind::Success, series_delete::deleted(count))),
                ..LiveBody::default()
            })),
            Err(refusal) => {
                let message = series_delete::refused(Self::refused(refusal));
                self.delete_dialog = Some((version, vec![message]));
                Ok(None)
            }
        }
    }
}

/// Change series: which occurrences, and the values to give them.
pub(super) fn series_dialog(a: &Activity, form: &SeriesForm) -> Result<Html> {
    let field = |key: &str, title: &str| {
        Field::in_form("series", key)
            .id(format!("activity-series-{}", key.replace('_', "-")))
            .label(title)
            .value(form.value(key))
    };
    let mut fields = vec![
        field("apply", "Change")
            .kind(InputKind::Select)
            .options(choices(&[
                ("This occurrence and the later ones", "following"),
                ("Every occurrence", "all"),
            ])),
        field("title", "Subject")
            .required()
            .attr("maxlength", "160"),
    ];
    match a.shape() {
        Shape::Call | Shape::Meeting => {
            fields.push(
                field("starts_at", "Starts")
                    .kind(InputKind::DatetimeLocal)
                    .hint(form.clock.hint()),
            );
            fields.push(field("ends_at", "Ends").kind(InputKind::DatetimeLocal));
        }
        Shape::Task => fields.push(
            field("due_at", "Due")
                .kind(InputKind::DatetimeLocal)
                .hint(form.clock.hint()),
        ),
        Shape::Note => {}
    }
    if a.shape() == Shape::Meeting {
        fields.push(field("location", "Location").attr("maxlength", "255"));
    }
    fields.push(
        field("description", "Description")
            .kind(InputKind::Textarea)
            .attr("rows", "3"),
    );
    let mut body = dialog_errors("activity-series-errors", &form.errors)?;
    for field in fields {
        body.push(&render(field)?);
    }
    let mut actions = render(Button {
        id: "activity-series-cancel",
        button_type: "button",
        event: "cancel_series",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(Button {
        id: "activity-series-save",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text("Change series"),
        ..Button::default()
    })?);
    let form = render(Form {
        id: "activity-series-form",
        event: "update_series",
        change: false,
        body,
        actions,
        ..Form::default()
    })?;
    render(Modal {
        id: "activity-series-dialog",
        title: "Change the series",
        cancel_event: "cancel_series",
        width: ModalWidth::Wide,
        description:
            "New times shift open occurrences only, while status changes one occurrence at a time.",
        body: form,
        ..Modal::default()
    })
}
