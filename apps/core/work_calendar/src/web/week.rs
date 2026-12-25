//! The week editor of the create and set-week dialogs (a type per weekday,
//! plus structured `Opens` / `Closes` time pairs when the day is working), and
//! how a day reads elsewhere on the pages.
use super::*;
use crate::{DayType, Period, Week, WeekDay};
use bilibi_ui::{Choice, DayKind, Field, InputKind};
use serde_json::json;

/// Each weekday as the forms name it and as people read it, Monday first.
pub(super) const DAYS: [(&str, &str); 7] = [
    ("monday", "Monday"),
    ("tuesday", "Tuesday"),
    ("wednesday", "Wednesday"),
    ("thursday", "Thursday"),
    ("friday", "Friday"),
    ("saturday", "Saturday"),
    ("sunday", "Sunday"),
];
/// What each day type means, wherever a person picks or reads one.
pub(super) const TYPES_EXPLAINED: &str =
    "Off is a non-working day, Rest is the weekly rest day, and Holiday closes the day.";
/// The week editor's line: what each type means and how overnight hours work.
pub(super) fn description() -> String {
    format!("{TYPES_EXPLAINED} Closing at or before opening runs past midnight.")
}
/// The type choices, in the order a person meets them.
pub(super) fn types() -> Vec<Choice> {
    [
        DayType::Working,
        DayType::Off,
        DayType::Rest,
        DayType::Holiday,
    ]
    .into_iter()
    .map(|t| Choice::new(kind(t).label(), t.as_str()))
    .collect()
}
pub(super) fn is_day(name: &str) -> bool {
    DAYS.iter().any(|(day, _)| *day == name)
}
/// Whether a form key is one of the editor's fields (`monday_periods`).
pub(super) fn is_field(key: &str) -> bool {
    key.split_once('_').is_some_and(|(day, part)| {
        is_day(day)
            && (matches!(part, "type" | "periods" | "period_count")
                || part.starts_with("open_")
                || part.starts_with("close_"))
    })
}
/// A weekday field's words: `monday_type` is "Monday", `monday_periods`
/// "Monday hours".
pub(super) fn label(key: &str) -> Option<String> {
    let (day, part) = key.split_once('_')?;
    let (_, name) = DAYS.iter().find(|(d, _)| *d == day)?;
    Some(match part {
        "periods" => format!("{name} hours"),
        _ => (*name).to_owned(),
    })
}
pub(super) fn kind(day_type: DayType) -> DayKind {
    match day_type {
        DayType::Working => DayKind::Working,
        DayType::Rest => DayKind::Rest,
        DayType::Off => DayKind::Off,
        DayType::Holiday => DayKind::Holiday,
    }
}
/// A period as people read it: `09:00–13:00`.
pub(super) fn period(period: &Period) -> String {
    period.text().replacen('-', "–", 1)
}
/// A day as a table cell reads it: its hours, or its type.
pub(super) fn summary(day: &WeekDay) -> String {
    if day.day_type == DayType::Working {
        day.periods
            .iter()
            .map(period)
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        kind(day.day_type).label().to_owned()
    }
}

/// A new calendar's week: Monday to Friday 09:00–18:00, Saturday off, Sunday
/// rest.
pub(super) fn defaults() -> HashMap<String, String> {
    let mut values = HashMap::new();
    for (index, (day, _)) in DAYS.iter().enumerate() {
        let day_type = match index {
            5 => "off",
            6 => "rest",
            _ => "working",
        };
        values.insert(format!("{day}_type"), day_type.into());
        if index < 5 {
            periods::seed_default(&mut values, day);
        }
    }
    values
}
/// The editor's values for a stored week.
pub(super) fn values(week: &Week) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for ((day, _), weekday) in DAYS.iter().zip(&week.0) {
        values.insert(format!("{day}_type"), weekday.day_type.as_str().into());
        periods::seed(&mut values, day, &weekday.periods);
    }
    values
}
/// The `week` a contract takes. Non-working days hide hours inputs and send an
/// empty period list.
pub(super) fn input(posted: &HashMap<String, String>) -> Value {
    let get = |key: String| posted.get(&key).map_or("", String::as_str);
    let mut week = serde_json::Map::new();
    for (day, _) in DAYS {
        let day_type = get(format!("{day}_type"));
        let hours = periods::collect(posted, day, day_type);
        week.insert(day.into(), json!({"type": day_type, "periods": hours}));
    }
    Value::Object(week)
}

/// Seven weekday rows: each day's type, plus `Opens` / `Closes` time inputs
/// only when the day is working.
pub(super) fn editor(
    form: &str,
    values: &HashMap<String, String>,
    errors: &BTreeMap<String, Vec<String>>,
) -> Result<Html> {
    let value = |key: &str| values.get(key).cloned().unwrap_or_default();
    let errors = |key: &str| errors.get(key).cloned().unwrap_or_default();
    let mut parts = Vec::new();
    for (day, name) in DAYS {
        let (type_key, hours_key) = (format!("{day}_type"), format!("{day}_periods"));
        let day_type = value(&type_key);
        let id_prefix = format!("{form}-{day}");
        let type_field = render(
            Field::in_form(form, &type_key)
                .id(format!("{id_prefix}-type"))
                .label(name)
                .kind(InputKind::Select)
                .options(types())
                .value(day_type.clone())
                .errors(errors(&type_key)),
        )?;
        if day_type != "working" {
            parts.push(render(periods::PeriodGridRow {
                fields: vec![type_field],
                columns: 3,
                controls: Vec::new(),
            })?);
            continue;
        }
        let n = periods::count(values, day);
        parts.push(periods::hidden_count(form, &id_prefix, day, n)?);
        if n == 1 {
            let (open, close) =
                periods::pair_fields(form, &id_prefix, day, 0, 1, values, errors(&hours_key), "")?;
            parts.push(render(periods::PeriodGridRow {
                fields: vec![type_field, open, close],
                columns: 3,
                controls: Vec::new(),
            })?);
        } else {
            parts.push(render(periods::PeriodGridRow {
                fields: vec![type_field],
                columns: 3,
                controls: Vec::new(),
            })?);
            for i in 0..n {
                let first_err = if i == 0 {
                    errors(&hours_key)
                } else {
                    Vec::new()
                };
                let (open, close) =
                    periods::pair_fields(form, &id_prefix, day, i, n, values, first_err, "")?;
                let remove = periods::remove_button(&id_prefix, day, i, name)?;
                parts.push(render(periods::PeriodGridRow {
                    fields: vec![open, close],
                    columns: 3,
                    controls: vec![remove],
                })?);
            }
        }
        if n < periods::MAX_PERIODS {
            parts.push(periods::add_button(&id_prefix, day)?);
        }
    }
    render(Stack { parts, wide: false })
}
