//! Which columns a `FlexTable` shows on a narrow screen.
//!
//! Below 640 px the table is a stack of cards: the primary name, the status
//! when the list has one, and up to four key fields when declared with
//! [`FlexTable::phone_columns`](crate::flex_table::FlexTable::phone_columns),
//! then each column the person added to the page's own.
//! An empty declaration picks the column that links to the record (or
//! the first column), a status column, then up to two further columns.

use crate::flex_table::{FlexColumn, FlexRow, FlexTable};

/// Where a column sits on the phone card.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhoneRole {
    Name,
    Status,
    Field,
}

impl PhoneRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Status => "status",
            Self::Field => "field",
        }
    }

    pub fn is_field(self) -> bool {
        matches!(self, Self::Field)
    }
}

const DEFAULT_MAX_FIELDS: usize = 2;
const EXPLICIT_MAX_FIELDS: usize = 4;

struct Layout {
    name: usize,
    status: Option<usize>,
    fields: [Option<usize>; EXPLICIT_MAX_FIELDS],
}

impl Layout {
    fn role(&self, index: usize) -> Option<PhoneRole> {
        if index == self.name {
            return Some(PhoneRole::Name);
        }
        if self.status == Some(index) {
            return Some(PhoneRole::Status);
        }
        if self.fields.contains(&Some(index)) {
            return Some(PhoneRole::Field);
        }
        None
    }

    fn rank(&self, index: usize) -> usize {
        if index == self.name {
            return 0;
        }
        if self.status == Some(index) {
            return 1;
        }
        if let Some(pos) = self.fields.iter().position(|field| *field == Some(index)) {
            return 2 + pos;
        }
        2 + EXPLICIT_MAX_FIELDS + index
    }
}

fn leaf(spec: &str) -> &str {
    spec.rsplit(['.', ':']).next().unwrap_or(spec)
}

fn is_status(column: &FlexColumn) -> bool {
    let leaf = leaf(&column.spec);
    matches!(leaf, "status" | "result" | "state")
        || column.short_label.eq_ignore_ascii_case("status")
        || column.short_label.eq_ignore_ascii_case("result")
        || column.short_label.eq_ignore_ascii_case("state")
}

fn slot_has(rows: &[FlexRow], column: &FlexColumn, marker: &str) -> bool {
    rows.iter().any(|row| {
        row.slots
            .get(&column.id)
            .is_some_and(|html| html.as_str().contains(marker))
    })
}

fn opens_record(rows: &[FlexRow], column: &FlexColumn) -> bool {
    slot_has(rows, column, "data-record-link") || slot_has(rows, column, "data-record-select")
}

fn has_badge(rows: &[FlexRow], column: &FlexColumn) -> bool {
    slot_has(rows, column, "data-badge")
}

fn find_column(columns: &[FlexColumn], spec: &str) -> Option<usize> {
    columns
        .iter()
        .position(|column| column.spec == spec || column.id == spec)
}

fn layout(table: &FlexTable<'_>) -> Option<Layout> {
    if table.columns.is_empty() {
        return None;
    }
    let declared: Vec<usize> = table
        .phone_columns
        .iter()
        .filter_map(|spec| find_column(&table.columns, spec))
        .collect();
    if declared.is_empty() {
        return Some(default_layout(table));
    }
    let name = declared[0];
    let mut status = None;
    let mut fields = [None; EXPLICIT_MAX_FIELDS];
    let mut count = 0;
    for index in declared.into_iter().skip(1) {
        if index == name || status == Some(index) || fields.contains(&Some(index)) {
            continue;
        }
        if status.is_none()
            && (is_status(&table.columns[index]) || has_badge(&table.rows, &table.columns[index]))
        {
            status = Some(index);
            continue;
        }
        if count < EXPLICIT_MAX_FIELDS {
            fields[count] = Some(index);
            count += 1;
        }
    }
    Some(Layout {
        name,
        status,
        fields,
    })
}

/// Picked from the page's own columns: one the person added comes after them,
/// so it never pushes a key field off the card.
fn default_layout(table: &FlexTable<'_>) -> Layout {
    let name = table
        .columns
        .iter()
        .position(|column| opens_record(&table.rows, column))
        .or_else(|| table.columns.iter().position(|column| !column.added))
        .unwrap_or(0);
    let status = table
        .columns
        .iter()
        .enumerate()
        .find(|(index, column)| *index != name && !column.added && is_status(column))
        .or_else(|| {
            table.columns.iter().enumerate().find(|(index, column)| {
                *index != name && !column.added && has_badge(&table.rows, column)
            })
        })
        .map(|(index, _)| index);
    let mut fields = [None; EXPLICIT_MAX_FIELDS];
    let mut count = 0;
    for (index, column) in table.columns.iter().enumerate() {
        if index == name || status == Some(index) || column.added {
            continue;
        }
        if count < DEFAULT_MAX_FIELDS {
            fields[count] = Some(index);
            count += 1;
        }
    }
    Layout {
        name,
        status,
        fields,
    }
}

pub fn role(table: &FlexTable<'_>, column: &FlexColumn) -> Option<PhoneRole> {
    let layout = layout(table)?;
    let index = table
        .columns
        .iter()
        .position(|candidate| candidate.id == column.id)?;
    layout
        .role(index)
        .or(column.added.then_some(PhoneRole::Field))
}

pub fn rank(table: &FlexTable<'_>, column: &FlexColumn) -> usize {
    let Some(layout) = layout(table) else {
        return 0;
    };
    table
        .columns
        .iter()
        .position(|candidate| candidate.id == column.id)
        .map(|index| layout.rank(index))
        .unwrap_or(999)
}
