//! The table of a party's links, shared by the page and the panel.
use super::*;

/// The built-ins; the first names the related party, which the party
/// model lets be a person.
pub(super) fn link_columns(id: &str, page: bool) -> Result<ListColumns> {
    let columns = if page {
        vec![
            BuiltinColumn::new("other", "Related party"),
            BuiltinColumn::new("direction", "Direction"),
            BuiltinColumn::new("role", "Relationship Role"),
            BuiltinColumn::new("effective", "Effective period"),
            BuiltinColumn::new("status", "Status"),
        ]
    } else {
        vec![
            BuiltinColumn::new("other", "Party"),
            BuiltinColumn::new("role", "Relationship Role"),
            BuiltinColumn::new("direction", "Direction"),
            BuiltinColumn::new("effective", "Effective"),
            BuiltinColumn::new("status", "Status"),
        ]
    };
    // columns: LINKS
    ListColumns::mount(id, columns)
        .map(|columns| columns.with_record_fields(link_fields::ALL.iter().copied()))
        .map_err(|_| Error::Internal)
}
/// The page header whose subtitle is the company's code, as the source sets
/// it in monospace.
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::header(subtitle_html=code, actions=header_actions) %}{{ title }}{% endcall %}"#,
    ext = "html"
)]
pub(super) struct CodeHeader {
    pub(super) title: Html,
    pub(super) code: Html,
    pub(super) header_actions: Html,
}
#[derive(Template)]
#[template(
    source = r#"{{ name }}{% if let Some(code) = code %}<code class="block text-xs text-ink-subtle">{{ code }}</code>{% elif person %}<span class="block text-xs text-ink-subtle">Person</span>{% endif %}"#,
    ext = "html"
)]
struct PartyCell<'a> {
    name: Html,
    code: Option<&'a str>,
    person: bool,
}
#[derive(Template)]
#[template(
    source = r#"<span class="font-medium">{{ label }}</span>{% if retired %} <span class="text-xs text-ink-subtle">(role retired)</span>{% endif %}"#,
    ext = "html"
)]
struct RoleCell<'a> {
    label: &'a str,
    retired: bool,
}
#[derive(Template)]
#[template(
    source = r#"<span class="text-xs tabular-nums text-ink-subtle">{{ from }} → {{ to }}</span>"#,
    ext = "html"
)]
struct PeriodCell<'a> {
    from: &'a str,
    to: &'a str,
}
fn period(entry: &Entry) -> Result<Html> {
    let from = match entry.relationship.dates.from() {
        Some(date) => format_date(date)?,
        None => "Always".to_owned(),
    };
    let to = match entry.relationship.dates.to() {
        Some(date) => format_date(date)?,
        None => "Present".to_owned(),
    };
    render(&PeriodCell {
        from: &from,
        to: &to,
    })
}
fn date_cell(date: Option<&CalendarDate>) -> Result<bilibi_ui::Cell> {
    let Some(date) = date else {
        return Ok(bilibi_ui::Cell::text("—"));
    };
    Ok(bilibi_ui::Cell::date(date.as_str(), &format_date(date)?))
}

/// The active/inactive judgment, with the history states the party
/// model keeps: an unlinked link and one whose dates are over or not yet.
fn link_status(entry: &Entry) -> Result<Html> {
    let link = &entry.relationship;
    if link.unlinked() {
        status(BadgeKind::Neutral, "unlinked")
    } else if link.current {
        status(BadgeKind::Success, "active")
    } else {
        status(BadgeKind::Neutral, "inactive")
    }
}
/// One link as a row; `actions` adds the edit, end and unlink controls
/// (the administration page).
pub(super) fn link_row(
    entry: &Entry,
    mode: RowMode,
    can_view_person: bool,
    workspace: bool,
    actions: bool,
) -> Result<FlexRow> {
    let id = entry.relationship.id.get();
    let mut row = FlexRow::new(id.to_string());
    row.dom_id = Some(format!("company-relationship-{id}"));
    let name = match entry.other {
        PartyId::Organisation(other) => {
            let href = format!("/companies/{}", other.get());
            let record_id = other.get().to_string();
            render(&RecordLink {
                workspace,
                kind: "core/company",
                record_id: &record_id,
                href: &href,
                class: "font-medium text-action hover:underline",
                body: Html::text(&entry.other_name),
            })?
        }
        PartyId::Person(other) if can_view_person => {
            let href = format!("/contacts/{}", other.get());
            let record_id = other.get().to_string();
            render(&RecordLink {
                workspace,
                kind: "core/person",
                record_id: &record_id,
                href: &href,
                class: "font-medium text-action hover:underline",
                body: Html::text(&entry.other_name),
            })?
        }
        PartyId::Person(_) => render(&TextCell {
            class: "font-medium text-ink-strong",
            text: &entry.other_name,
        })?,
    };
    row = row
        .slot(
            "other",
            render(&PartyCell {
                name,
                code: entry
                    .other_code
                    .as_deref()
                    .filter(|_| mode == RowMode::Normal),
                person: matches!(entry.other, PartyId::Person(_)) && mode == RowMode::Normal,
            })?,
        )
        .slot(
            "direction",
            match entry.direction {
                Direction::Outgoing => status(BadgeKind::Plain, "Outgoing")?,
                Direction::Incoming => status(BadgeKind::Neutral, "Incoming")?,
            },
        )
        .slot(
            "role",
            render(&RoleCell {
                label: &entry.label,
                retired: entry.role.retired(),
            })?,
        )
        .slot("effective", period(entry)?)
        .cell(
            "effective_from",
            date_cell(entry.relationship.dates.from())?,
        )
        .cell("effective_to", date_cell(entry.relationship.dates.to())?)
        .slot("status", link_status(entry)?);
    if actions && !entry.relationship.unlinked() {
        let value = id.to_string();
        let edit_id = format!("edit-rel-{id}");
        let mut edit = IconButton::edit("Edit relationship dates");
        edit.id = &edit_id;
        edit.event = "edit";
        edit.name = "id";
        edit.value = &value;
        let unlink_id = format!("unlink-rel-{id}");
        let mut unlink = IconButton::new("unlink", "Unlink relationship");
        unlink.id = &unlink_id;
        unlink.kind = IconKind::Danger;
        unlink.event = "request_unlink";
        unlink.name = "id";
        unlink.value = &value;
        let mut body = render(&edit)?;
        let end_id = format!("end-rel-{id}");
        let mut end = IconButton::new("stop", "End relationship");
        end.id = &end_id;
        end.event = "end";
        end.name = "id";
        end.value = &value;
        body.push(&render(&end)?);
        body.push(&render(&unlink)?);
        row.actions = render(&Actions { body })?;
    }
    Ok(row)
}
pub(super) fn link_table<'a>(
    columns: &'a ListColumns,
    rows: Vec<FlexRow>,
    caption: &'a str,
    actions: bool,
    empty: &str,
) -> FlexTable<'a> {
    let mut table = FlexTable::new(&columns.id, columns.flex_columns(), rows);
    columns.apply_to(&mut table);
    table.caption = caption;
    table.framed = false;
    table.actions = actions;
    if table.rows.is_empty() {
        table.empty = Some(TableEmpty::Content(Html::text(empty)));
    }
    table
}
