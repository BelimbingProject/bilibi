//! One field for an IANA time zone, searched on the server: the browser sends
//! what was typed, the owner answers with `bilibi_datetime::timezone_hits`
//! (at most 20 zones, each with its UTC offset now), so a page never carries
//! the ~600 zones. It draws the shared server-searched pickers: a
//! `RecordPicker` with `form_choice` inside a form, an `InlinePicker` as a
//! record fact. A hit raises the bare zone name, which the owner still checks
//! with `bilibi_datetime::valid_timezone` on save.
use crate::{
    CommitStatus, Field, Html, InlinePicker, PickerHit, RecordPicker, RecordState, RelatedRecord,
};

/// The field's search and the zone it holds; draw it with [`Self::in_form`]
/// or [`Self::inline`].
#[derive(Clone, Debug)]
pub struct TimeZoneField {
    id: String,
    form: String,
    key: String,
    label: String,
    query: String,
    hits: Vec<PickerHit>,
    /// The zone held now and its UTC offset ("UTC+08:00").
    chosen: Option<(String, String)>,
}

/// How a [`TimeZoneField`] reads and saves as a record fact.
pub struct TimeZoneFact<'a> {
    /// What the fact reads, such as "Asia/Kuala_Lumpur (tenant default)".
    pub display: &'a str,
    pub editable: bool,
    /// The fact was opened: search instead of the read value.
    pub editing: bool,
    pub open_event: &'a str,
    pub search_event: &'a str,
    pub pick_event: &'a str,
    pub cancel_event: &'a str,
    /// Empty when there is nothing to clear.
    pub clear_event: &'a str,
    pub clear_label: &'a str,
    pub status: CommitStatus,
}

impl TimeZoneField {
    /// `form` and `key` name the posted fields: the typed text as
    /// `{form}[{key}_search]` and, inside a form, the chosen zone as
    /// `{form}[{key}]`. `hits` are `bilibi_datetime::timezone_hits` for
    /// `query`.
    pub fn new(
        id: &str,
        form: &str,
        key: &str,
        label: &str,
        query: &str,
        hits: Vec<PickerHit>,
    ) -> Self {
        Self {
            id: id.into(),
            form: form.into(),
            key: key.into(),
            label: label.into(),
            query: query.into(),
            hits,
            chosen: None,
        }
    }

    /// The zone the field holds now, with its offset
    /// (`bilibi_datetime::utc_offset_label`). An empty zone holds none.
    pub fn chosen(mut self, zone: &str, offset: &str) -> Self {
        self.chosen = (!zone.is_empty()).then(|| (zone.into(), offset.into()));
        self
    }

    /// Inside a `data-change` form, such as a create dialog: typing posts the
    /// search with the form's change, a pick fills the hidden `{form}[{key}]`
    /// and shows the zone with its offset beside Change, which empties it.
    /// Add `hint` and `required` on the picker it returns.
    pub fn in_form(self, errors: Vec<String>) -> RecordPicker {
        let value = self
            .chosen
            .as_ref()
            .map_or_else(String::new, |(zone, _)| zone.clone());
        let pill = self.chosen.as_ref().map(|(zone, offset)| {
            let label = if offset.is_empty() {
                zone.clone()
            } else {
                format!("{zone} ({offset})")
            };
            RelatedRecord::new(
                format!("{}-pill", self.id),
                "",
                zone.as_str(),
                RecordState::Named { label, href: None },
            )
        });
        RecordPicker::new(
            &self.id,
            &self.form,
            &self.key,
            &self.label,
            &self.query,
            &self.hits,
            pill.map(|pill| (value.as_str(), pill)),
            ("", ""),
            errors,
        )
        .form_choice(Field::in_form(&self.form, &self.key).value(&value))
    }

    /// A record fact that saves at once: clicking it opens the search in its
    /// place with the held zone marked, a pick raises `pick_event` with
    /// `record=<zone>`, the clear icon `clear_event`, Escape `cancel_event`.
    pub fn inline(self, fact: TimeZoneFact<'_>) -> InlinePicker {
        InlinePicker {
            form_id: format!("{}-form", self.id),
            search_name: format!("{}[{}_search]", self.form, self.key),
            id: self.id,
            label: self.label,
            display: Html::text(fact.display),
            editable: fact.editable,
            editing: fact.editing,
            query: self.query,
            placeholder: fact.display.into(),
            selected: self.chosen.map(|(zone, _)| zone).unwrap_or_default(),
            hits: self.hits,
            open_event: fact.open_event.into(),
            search_event: fact.search_event.into(),
            pick_event: fact.pick_event.into(),
            clear_event: fact.clear_event.into(),
            clear_label: fact.clear_label.into(),
            cancel_event: fact.cancel_event.into(),
            key: String::new(),
            status: fact.status,
        }
    }
}

/// The Design Library's rows (`src/specimen.rs`, Record references): the
/// field in a form with hits, then with a zone chosen.
pub(crate) fn specimen() -> askama::Result<Html> {
    let zones = [
        ("Asia/Kuala_Lumpur", "UTC+08:00"),
        ("Australia/Adelaide", "UTC+10:30"),
    ]
    .map(|(zone, offset)| PickerHit {
        value: zone.into(),
        label: zone.into(),
        kind_label: offset.into(),
        instant: None,
    })
    .to_vec();
    let mut html = Html::render(
        &TimeZoneField::new(
            "specimen-time-zone-hits",
            "specimen",
            "time_zone",
            "Time zone",
            "a",
            zones,
        )
        .in_form(Vec::new())
        .required(),
    )?;
    html.push(&Html::render(
        &TimeZoneField::new(
            "specimen-time-zone-chosen",
            "specimen",
            "time_zone_chosen",
            "Time zone",
            "",
            Vec::new(),
        )
        .chosen("Asia/Kuala_Lumpur", "UTC+08:00")
        .in_form(Vec::new())
        .required(),
    )?);
    Ok(html)
}
