//! Structured `Opens` / `Closes` time-input pairs (`InputKind::Time`) for
//! working days in the week editor and exception dialog. Non-working days hide
//! opening-hours fields completely.
use super::*;
use crate::Period;
use bilibi_ui::{Button, Field, IconButton, InputKind};

pub(super) const MAX_PERIODS: usize = 4;

fn count_key(prefix: &str) -> String {
    format!("{prefix}_period_count")
}
fn open_key(prefix: &str, index: usize) -> String {
    format!("{prefix}_open_{index}")
}
fn close_key(prefix: &str, index: usize) -> String {
    format!("{prefix}_close_{index}")
}

fn valid_prefix(prefix: &str) -> bool {
    prefix == "periods" || week::is_day(prefix)
}

pub(super) fn seed_default(values: &mut HashMap<String, String>, prefix: &str) {
    values.insert(count_key(prefix), "1".into());
    values.insert(open_key(prefix, 0), "09:00".into());
    values.insert(close_key(prefix, 0), "18:00".into());
}

pub(super) fn seed(values: &mut HashMap<String, String>, prefix: &str, periods: &[Period]) {
    if periods.is_empty() {
        return;
    }
    let count = periods.len().min(MAX_PERIODS);
    values.insert(count_key(prefix), count.to_string());
    for (index, period) in periods.iter().take(count).enumerate() {
        let text = period.text();
        let (open, close) = text.split_once('-').unwrap_or((&text, ""));
        values.insert(open_key(prefix, index), open.to_owned());
        let close = if close == "24:00" { "00:00" } else { close };
        values.insert(close_key(prefix, index), close.to_owned());
    }
}

pub(super) fn count(values: &HashMap<String, String>, prefix: &str) -> usize {
    values
        .get(&count_key(prefix))
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(1)
        .min(MAX_PERIODS)
}

pub(super) fn ensure_working_defaults(
    values: &mut HashMap<String, String>,
    prefix: &str,
    day_type: &str,
) {
    if day_type == "working" && !values.contains_key(&count_key(prefix)) {
        seed_default(values, prefix);
    }
}

pub(super) fn restore(
    values: &mut HashMap<String, String>,
    previous: &HashMap<String, String>,
    prefix: &str,
    day_type: &str,
) {
    let count_field = count_key(prefix);
    if !values.contains_key(&count_field) {
        if let Some(saved_count) = previous.get(&count_field) {
            values.insert(count_field, saved_count.clone());
            for index in 0..count(previous, prefix) {
                for key in [open_key(prefix, index), close_key(prefix, index)] {
                    if let Some(value) = previous.get(&key) {
                        values.insert(key, value.clone());
                    }
                }
            }
        }
    }
    ensure_working_defaults(values, prefix, day_type);
}

pub(super) fn sync_week(
    values: &mut HashMap<String, String>,
    previous: &HashMap<String, String>,
) {
    for (day, _) in week::DAYS {
        let day_type = values
            .get(&format!("{day}_type"))
            .cloned()
            .unwrap_or_default();
        restore(values, previous, day, &day_type);
    }
}

pub(super) fn mutate(
    values: &mut HashMap<String, String>,
    event_name: &str,
    payload: &Value,
) -> Result<()> {
    match event_name {
        "add_period" => {
            let prefix = text(payload, "prefix");
            if !valid_prefix(prefix) {
                return Err(Error::Invalid);
            }
            let current = count(values, prefix);
            if current < MAX_PERIODS {
                values.insert(count_key(prefix), (current + 1).to_string());
            }
            Ok(())
        }
        "remove_period" => {
            let target = text(payload, "target");
            let Some((prefix, idx_str)) = target.split_once(':') else {
                return Err(Error::Invalid);
            };
            let index = idx_str.parse::<usize>().map_err(|_| Error::Invalid)?;
            if !valid_prefix(prefix) {
                return Err(Error::Invalid);
            }
            let current = count(values, prefix);
            if current <= 1 || index >= current {
                return Ok(());
            }
            for i in index..(current - 1) {
                for key_fn in [open_key, close_key] {
                    match values.get(&key_fn(prefix, i + 1)).cloned() {
                        Some(next) => {
                            values.insert(key_fn(prefix, i), next);
                        }
                        None => {
                            values.remove(&key_fn(prefix, i));
                        }
                    }
                }
            }
            values.remove(&open_key(prefix, current - 1));
            values.remove(&close_key(prefix, current - 1));
            values.insert(count_key(prefix), (current - 1).to_string());
            Ok(())
        }
        _ => Err(Error::Invalid),
    }
}

pub(super) fn collect(
    values: &HashMap<String, String>,
    prefix: &str,
    day_type: &str,
) -> Vec<String> {
    if day_type != "working" {
        return Vec::new();
    }
    let n = count(values, prefix);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let open = values
            .get(&open_key(prefix, i))
            .map_or("", String::as_str)
            .trim();
        let close = values
            .get(&close_key(prefix, i))
            .map_or("", String::as_str)
            .trim();
        if open.is_empty() && close.is_empty() {
            continue;
        }
        out.push(format!("{open}-{close}"));
    }
    out
}

#[derive(Template)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::field_row(fields=fields, columns=3) %}{% if !controls.is_empty() %}{% call forms::control_group(controls=controls) %}{% endcall %}{% endif %}{% endcall %}"#,
    ext = "html"
)]
pub(super) struct PeriodGridRow {
    pub fields: Vec<Html>,
    pub controls: Vec<Html>,
}

pub(super) fn pair_fields(
    form: &str,
    id_prefix: &str,
    prefix: &str,
    index: usize,
    total: usize,
    values: &HashMap<String, String>,
    first_errors: Vec<String>,
    close_hint: &str,
) -> Result<(Html, Html)> {
    let (o_key, c_key) = (open_key(prefix, index), close_key(prefix, index));
    let open_label = if total > 1 {
        format!("Opens ({})", index + 1)
    } else {
        "Opens".into()
    };
    let close_label = if total > 1 {
        format!("Closes ({})", index + 1)
    } else {
        "Closes".into()
    };
    let mut open_field = Field::in_form(form, &o_key)
        .id(format!("{id_prefix}-open-{index}"))
        .label(open_label)
        .kind(InputKind::Time)
        .value(values.get(&o_key).cloned().unwrap_or_default())
        .required();
    if index == 0 && !first_errors.is_empty() {
        open_field = open_field.errors(first_errors);
    }
    let mut close_field = Field::in_form(form, &c_key)
        .id(format!("{id_prefix}-close-{index}"))
        .label(close_label)
        .kind(InputKind::Time)
        .value(values.get(&c_key).cloned().unwrap_or_default())
        .required();
    if index == 0 && !close_hint.is_empty() {
        close_field = close_field.hint(close_hint);
    }
    Ok((render(open_field)?, render(close_field)?))
}

pub(super) fn add_button(id_prefix: &str, prefix: &str) -> Result<Html> {
    render(Button {
        id: &format!("{id_prefix}-add-period"),
        button_type: "button",
        event: "add_period",
        name: "prefix",
        value: prefix,
        body: Html::text("Add hours"),
        ..Button::default()
    })
}

pub(super) fn remove_button(
    id_prefix: &str,
    prefix: &str,
    index: usize,
    noun: &str,
) -> Result<Html> {
    let target = format!("{prefix}:{index}");
    render(IconButton {
        id: &format!("{id_prefix}-remove-period-{index}"),
        event: "remove_period",
        name: "target",
        value: &target,
        ..IconButton::delete(&format!("Remove {noun} hours {}", index + 1))
    })
}

pub(super) fn hidden_count(form: &str, id_prefix: &str, prefix: &str, n: usize) -> Result<Html> {
    render(
        Field::in_form(form, &count_key(prefix))
            .id(format!("{id_prefix}-period-count"))
            .kind(InputKind::Hidden)
            .value(n.to_string()),
    )
}

pub(super) fn exception_rows(draft: &Draft) -> Result<Vec<Vec<Html>>> {
    let value = |key: &str| draft.values.get(key).cloned().unwrap_or_default();
    let errors = |key: &str| draft.errors.get(key).cloned().unwrap_or_default();
    let field = |key: &str, label: &str| {
        Field::in_form("exception", key)
            .id(format!("work-calendar-exception-{}", key.replace('_', "-")))
            .label(label)
            .value(value(key))
            .errors(errors(key))
    };
    let mut name = field("name", "Label")
        .hint("Example: Year-end shutdown")
        .attr("maxlength", "120")
        .required();
    name.attrs.autofocus = true;
    let day_type = value("type");
    let mut rows = vec![
        vec![render(name)?],
        vec![
            render(field("starts_on", "From").kind(InputKind::Date).required())?,
            render(
                field("ends_on", "To")
                    .kind(InputKind::Date)
                    .hint("Same date for one day (maximum 366 days)."),
            )?,
        ],
        vec![render(
            field("type", "Type")
                .kind(InputKind::Select)
                .options(week::types())
                .hint(week::TYPES_EXPLAINED),
        )?],
    ];
    if day_type == "working" {
        let n = count(&draft.values, "periods");
        let id_prefix = "work-calendar-exception";
        rows.push(vec![hidden_count("exception", id_prefix, "periods", n)?]);
        for i in 0..n {
            let (open, close) = pair_fields(
                "exception",
                id_prefix,
                "periods",
                i,
                n,
                &draft.values,
                errors("periods"),
                "Closing at or before opening runs past midnight.",
            )?;
            if n == 1 {
                rows.push(vec![open, close]);
            } else {
                let remove = remove_button(id_prefix, "periods", i, "exception")?;
                rows.push(vec![render(PeriodGridRow {
                    fields: vec![open, close],
                    controls: vec![remove],
                })?]);
            }
        }
        if n < MAX_PERIODS {
            rows.push(vec![add_button(id_prefix, "periods")?]);
        }
    }
    Ok(rows)
}
