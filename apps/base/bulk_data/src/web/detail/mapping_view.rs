//! The column mapping, saved mappings and sample preview.
use super::*;

impl Detail {
    pub(super) fn mapping_section(&self, run: &Run, info: &TypeInfo) -> Result<Html> {
        let draft = self.draft.clone().unwrap_or_default();
        let column_choices = |extra: &[(String, String)]| {
            let mut options = extra.to_vec();
            options.extend(
                run.header
                    .iter()
                    .enumerate()
                    .map(|(index, name)| (name.clone(), format!("c{index}"))),
            );
            choices(&options)
        };
        let errors = |key: &str| self.errors.get(key).cloned().unwrap_or_default();
        let mut controls: Vec<(String, String, Html)> = Vec::new();
        for field in &info.fields {
            let entry = draft.fields.iter().find(|entry| entry.field == field.name);
            let choice = match entry {
                Some(FieldMap { value: Some(_), .. }) => FIXED.to_owned(),
                Some(FieldMap {
                    column: Some(column),
                    ..
                }) => run
                    .header
                    .iter()
                    .position(|name| name == column)
                    .map_or(String::new(), |index| format!("c{index}")),
                _ => String::new(),
            };
            let id = format!("import-map-{}", dom(&field.name));
            let mut html = render(
                bilibi_ui::Field::in_form("map", &format!("f_{}", field.name))
                    .id(id.clone())
                    .kind(InputKind::Select)
                    .label("Source")
                    .options(column_choices(&[
                        ("Not imported".into(), String::new()),
                        ("Fixed value".into(), FIXED.into()),
                    ]))
                    .value(choice.clone())
                    .errors(errors(&format!("fields.{}", field.name))),
            )?;
            if choice == FIXED {
                let value = entry
                    .and_then(|entry| entry.value.clone())
                    .unwrap_or_default();
                let value = if matches!(
                    field.kind,
                    Kind::Custom(bilibi_custom_fields::Kind::Boolean)
                ) {
                    crate::mapping::convert(field, &value)
                        .ok()
                        .flatten()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or(value)
                } else {
                    value
                };
                let mut input = bilibi_ui::Field::in_form("map", &format!("v_{}", field.name))
                    .id(format!("{id}-value"))
                    .label("Value")
                    .value(value);
                let several = matches!(
                    field.kind,
                    Kind::Custom(bilibi_custom_fields::Kind::Choices)
                );
                input = if several {
                    input.hint(if field.choices.is_empty() {
                        "Pick-list codes, separated by ;".to_owned()
                    } else {
                        format!(
                            "Pick-list codes, separated by ;: {}",
                            field.choices.join(", ")
                        )
                    })
                } else if !field.choices.is_empty() {
                    let options: Vec<(String, String)> = field
                        .choices
                        .iter()
                        .map(|choice| (field.choice_label(choice), choice.clone()))
                        .collect();
                    input
                        .kind(InputKind::Select)
                        .prompt("Choose")
                        .options(choices(&options))
                } else if matches!(
                    field.kind,
                    Kind::Custom(bilibi_custom_fields::Kind::Boolean)
                ) {
                    input.kind(InputKind::Switch)
                } else if field.kind == Kind::Boolean {
                    input
                        .kind(InputKind::Select)
                        .prompt("Choose")
                        .options(choices(&[("Yes", "yes"), ("No", "no")]))
                } else if matches!(
                    field.kind,
                    Kind::Date | Kind::Custom(bilibi_custom_fields::Kind::Date)
                ) {
                    input.kind(InputKind::Date)
                } else if matches!(
                    field.kind,
                    Kind::Custom(bilibi_custom_fields::Kind::Reference)
                ) {
                    input.hint("The record's number, as on its page address.")
                } else if field.structure == Some(crate::Structure::Object) {
                    input
                        .kind(InputKind::Textarea)
                        .hint("Enter a JSON object, such as {}.")
                } else if field.structure == Some(crate::Structure::Array) {
                    input
                        .kind(InputKind::Textarea)
                        .hint("Enter a JSON array, such as [].")
                } else {
                    input
                };
                html.push(&render(input)?);
            } else if let (Some(reference), false) = (field.reference, choice.is_empty()) {
                if reference.parent.is_some() {
                    let mut options: Vec<(String, String)> = Vec::new();
                    if let Some(lookup) = &reference.lookup {
                        options.push((
                            format!(
                                "Look up the {} by {}",
                                lookup.noun,
                                lookup.by.replace('_', " ")
                            ),
                            String::new(),
                        ));
                    }
                    for parent in self.parents.get(field.name.as_str()).into_iter().flatten() {
                        options.push((
                            format!("Key of import {}: {}", parent.id, parent.file_name),
                            parent.id.to_string(),
                        ));
                    }
                    let selected = entry.and_then(|entry| entry.parent_run);
                    if let Some(parent) = selected {
                        let key = parent.to_string();
                        if !options.iter().any(|(_, value)| value == &key) {
                            options.push((format!("Key of import {parent}"), key));
                        }
                    }
                    let mut select = bilibi_ui::Field::in_form("map", &format!("p_{}", field.name))
                        .id(format!("{id}-parent"))
                        .kind(InputKind::Select)
                        .label("Find it by")
                        .options(choices(&options))
                        .value(selected.map(|run| run.to_string()).unwrap_or_default());
                    if reference.lookup.is_none() {
                        select = select.prompt("Choose the parent import");
                    }
                    html.push(&render(select)?);
                }
            }
            let title = if field.required {
                format!("{} (required)", field.label)
            } else {
                field.label.clone()
            };
            controls.push((title, format!("{id}-fact"), html));
        }
        for entry in &draft.fields {
            if info.fields.iter().any(|field| field.name == entry.field) {
                continue;
            }
            let id = format!("import-map-{}", dom(&entry.field));
            controls.push((
                format!("{} (unavailable)", entry.field),
                format!("{id}-fact"),
                render(
                    bilibi_ui::Field::in_form("map", &format!("f_{}", entry.field))
                        .id(id)
                        .kind(InputKind::Select)
                        .label("Source")
                        .options(choices(&[
                            ("Keep mapping (unavailable)", "keep"),
                            ("Not imported", ""),
                        ]))
                        .value("keep")
                        .hint("Field unavailable, so pick Not imported to remove the mapping or restore access before importing.")
                        .errors(errors(&format!("fields.{}", entry.field))),
                )?,
            ));
        }
        let source = run
            .header
            .iter()
            .position(|name| Some(name) == draft.source_key.as_ref())
            .map_or(String::new(), |index| format!("c{index}"));
        controls.push((
            "Source key".into(),
            "import-map-source-key-fact".into(),
            render(
                bilibi_ui::Field::in_form("map", "source_key")
                    .id("import-map-source-key")
                    .kind(InputKind::Select)
                    .label("Column")
                    .options(column_choices(&[("None".into(), String::new())]))
                    .value(source)
                    .hint("The column a later import of child records uses to name these rows.")
                    .errors(errors("source_key")),
            )?,
        ));
        if !info.matches.is_empty() {
            controls.push((
                "Existing records".into(),
                "import-map-duplicates-fact".into(),
                duplicate_choices(info, draft.duplicates)?,
            ));
        }
        let items = controls
            .iter()
            .map(|(title, id, value)| Fact {
                title,
                id,
                value: value.clone(),
            })
            .collect();
        let mut body = render(Form {
            id: "import-map-form",
            event: "map",
            change: true,
            class: "",
            body: render(Facts {
                id: "import-map-fields",
                items,
            })?,
            actions: Html::EMPTY,
        })?;
        let actions = render(Cluster {
            parts: vec![
                render(Button {
                    id: "import-check",
                    button_type: "button",
                    event: "preview",
                    working: "Starting…",
                    body: Html::text("Check file"),
                    ..Button::default()
                })?,
                render(Button {
                    variant: ButtonVariant::Primary,
                    id: "import-start",
                    button_type: "button",
                    event: "start",
                    working: "Starting…",
                    body: Html::text(&format!("Import {}", row_count_text(run.row_count))),
                    ..Button::default()
                })?,
            ],
        })?;
        body.push(&actions);
        let mut section = render(SectionHeading {
            title: "Columns",
            id: "import-mapping-heading",
            description: "Map each field to a column or fixed value.",
            ..SectionHeading::default()
        })?;
        section.push(&render(Card {
            id: "import-mapping",
            body,
            ..Card::default()
        })?);
        if let Some(preview) = self.sample_preview(run, info)? {
            section.push(&preview);
        }
        section.push(&self.saved_mappings()?);
        Ok(section)
    }

    fn saved_mappings(&self) -> Result<Html> {
        let mut body = Html::EMPTY;
        if !self.saved.is_empty() {
            body.push(&render(Form {
                id: "import-apply-form",
                event: "apply_mapping",
                change: false,
                class: "",
                body: render(
                    bilibi_ui::Field::in_form("saved", "id")
                        .id("import-saved-mapping")
                        .kind(InputKind::Select)
                        .label("Saved mapping")
                        .prompt("Choose a mapping saved for these columns")
                        .options(choices(&self.saved)),
                )?,
                actions: render(Button {
                    id: "import-apply",
                    button_type: "submit",
                    working: "Applying…",
                    body: Html::text("Apply"),
                    ..Button::default()
                })?,
            })?);
        }
        body.push(&render(Form {
            id: "import-save-form",
            event: "save_mapping",
            change: false,
            class: "",
            body: render(
                bilibi_ui::Field::in_form("save", "name")
                    .id("import-save-name")
                    .label("Save this mapping as")
                    .hint("Shared with everyone in the tenant for matching columns (reusing a name replaces it).")
                    .errors(self.errors.get("name").cloned().unwrap_or_default()),
            )?,
            actions: render(Button {
                id: "import-save",
                button_type: "submit",
                working: "Saving…",
                body: Html::text("Save mapping"),
                ..Button::default()
            })?,
        })?);
        render(Card {
            id: "import-saved",
            title: "Saved mappings",
            body,
            ..Card::default()
        })
    }

    pub(super) fn sample_preview(&self, run: &Run, info: &TypeInfo) -> Result<Option<Html>> {
        let Some(sample) = &self.sample else {
            return Ok(None);
        };
        let mut row_col = FlexColumn::new("row", "row", "Row").typed(ColumnType::Integer);
        row_col.sortable = false;
        row_col.removable = false;
        let mut columns = vec![row_col];
        let mut rows = Vec::new();
        match sample {
            SampleRows::None => return Ok(None),
            SampleRows::Csv(csv_rows) => {
                if csv_rows.is_empty() {
                    return Ok(None);
                }
                let Some(draft) = &self.draft else {
                    return Ok(None);
                };
                let mut mapped = Vec::new();
                for field in &info.fields {
                    if let Some(entry) = draft.fields.iter().find(|e| e.field == field.name) {
                        let col_idx = entry
                            .column
                            .as_ref()
                            .and_then(|c| run.header.iter().position(|h| h == c));
                        if col_idx.is_some() || entry.value.is_some() {
                            mapped.push((field, col_idx, entry.value.as_deref()));
                        }
                    }
                    if mapped.len() >= MAX_DATA_COLUMNS {
                        break;
                    }
                }
                if mapped.is_empty() {
                    return Ok(None);
                }
                for (index, (field, _, _)) in mapped.iter().enumerate() {
                    let id = format!("s_{index}");
                    let mut col = FlexColumn::new(&id, &id, &field.label);
                    col.sortable = false;
                    col.removable = false;
                    columns.push(col);
                }
                for (row_idx, raw) in csv_rows.iter().enumerate() {
                    let row_num = (row_idx + 1).to_string();
                    let mut row = FlexRow::new(row_num.clone()).slot("row", Html::text(&row_num));
                    for (col_pos, (_, header_idx, fixed)) in mapped.iter().enumerate() {
                        let value = if let Some(fixed) = fixed {
                            fixed
                        } else if let Some(idx) = header_idx {
                            raw.get(*idx).map(String::as_str).unwrap_or("")
                        } else {
                            ""
                        };
                        let shown = if value.trim().is_empty() {
                            "—"
                        } else {
                            value.trim()
                        };
                        row = row.slot(&format!("s_{col_pos}"), Html::text(shown));
                    }
                    rows.push(row);
                }
            }
            SampleRows::Jsonl(json_rows) => {
                if json_rows.is_empty() {
                    return Ok(None);
                }
                let data_cols = choose_data_columns(Some(info), json_rows.iter());
                for (index, (_, label)) in data_cols.iter().enumerate() {
                    let id = format!("s_{index}");
                    let mut col = FlexColumn::new(&id, &id, label);
                    col.sortable = false;
                    col.removable = false;
                    columns.push(col);
                }
                for (row_idx, map) in json_rows.iter().enumerate() {
                    let row_num = (row_idx + 1).to_string();
                    let mut row = FlexRow::new(row_num.clone()).slot("row", Html::text(&row_num));
                    for (col_pos, (key, _)) in data_cols.iter().enumerate() {
                        row = row.slot(
                            &format!("s_{col_pos}"),
                            Html::text(&cell_text(map.get(key), true)),
                        );
                    }
                    rows.push(row);
                }
            }
        }
        let mut table = FlexTable::new("import-sample", columns, rows);
        table.caption = "Sample rows";
        table.framed = false;
        let title = if (run.row_count as usize) <= SAMPLE_ROWS_LIMIT {
            format!("Sample rows ({})", run.row_count)
        } else {
            format!(
                "Sample rows (first {} of {})",
                SAMPLE_ROWS_LIMIT, run.row_count
            )
        };
        Ok(Some(render(Card {
            id: "import-sample-card",
            title: &title,
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?))
    }
}
