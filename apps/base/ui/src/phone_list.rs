//! Which columns a `FlexTable` shows on a narrow screen.
//!
//! Below 640 px a list of records is a stack of cards: the primary name, the
//! status when the list has one, and up to four key fields when declared with
//! [`FlexTable::phone_columns`](crate::flex_table::FlexTable::phone_columns),
//! then each column the person added to the page's own. An empty declaration
//! picks the column that links to the record (or the first column), a status
//! column, then up to two further columns.
//!
//! Figures you compare stay a compact table on a phone instead
//! ([`FlexTable::phone_table`](crate::flex_table::FlexTable::phone_table)):
//! sticky header and `Total` row, 13 px tabular figures, two-line wrapped
//! names, and a frozen first column when more columns exist than fit.

use crate::flex_table::{ColumnType, FlexColumn, FlexRow, FlexTable};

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

/// Whether a column holds a self-describing status badge rather than a bare
/// figure.
///
/// Status pills ("Open", "Overdue", "Active") stand on their own in the phone
/// card's top-right corner. A badge holding only digits or punctuation ("0",
/// "2", "12%") needs the column label beside it ("SLA breached 2"), so it
/// stays a labelled field on phone instead of being promoted to an unlabelled
/// status.
fn has_status_badge(rows: &[FlexRow], column: &FlexColumn) -> bool {
    if matches!(
        column.ty,
        ColumnType::Integer | ColumnType::Float | ColumnType::Decimal
    ) {
        return false;
    }
    rows.iter().any(|row| {
        row.slots
            .get(&column.id)
            .is_some_and(|html| html_has_word_badge(html.as_str()))
    })
}

fn html_has_word_badge(html: &str) -> bool {
    let bytes = html.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = html[pos..].find("data-badge") {
        let start = pos + rel;
        let end = start + "data-badge".len();
        pos = end;
        // Require a standalone attribute inside an opening HTML tag so plain
        // text or attributes like `data-badge-count` are ignored.
        let before_ok = start > 0 && bytes[start - 1].is_ascii_whitespace();
        let after_ok = bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'=' | b'>' | b'/'));
        if !before_ok || !after_ok {
            continue;
        }
        let Some(tag_start) = html[..start].rfind('<') else {
            continue;
        };
        let between = &html[tag_start + 1..start];
        if between.contains('>') || between.starts_with(['/', '!', '?']) {
            continue;
        }
        let tag_end = between
            .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            .map(|offset| tag_start + 1 + offset)
            .unwrap_or(start);
        let tag = &html[tag_start + 1..tag_end];
        if tag.is_empty() {
            continue;
        }
        let Some(open_end) = find_tag_end(html, end) else {
            break;
        };
        if html[end..open_end].trim_end().ends_with('/') {
            continue;
        }
        if element_has_letter(&html[open_end + 1..], tag) {
            return true;
        }
    }
    false
}

fn find_tag_end(html: &str, from: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote = 0u8;
    for (i, &b) in bytes.iter().enumerate().skip(from) {
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
    }
    None
}

fn tag_matches(html: &str, pos: usize, tag: &str) -> bool {
    let rest = &html[pos..];
    if rest.len() < tag.len() || !rest[..tag.len()].eq_ignore_ascii_case(tag) {
        return false;
    }
    rest.as_bytes()
        .get(tag.len())
        .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
}

fn element_has_letter(rest: &str, tag: &str) -> bool {
    let bytes = rest.as_bytes();
    let mut depth = 1usize;
    let mut i = 0usize;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == b'<' {
            if bytes.get(i + 1) == Some(&b'/') && tag_matches(rest, i + 2, tag) {
                depth -= 1;
            } else if tag_matches(rest, i + 1, tag) {
                depth += 1;
            }
            let Some(end) = find_tag_end(rest, i + 1) else {
                break;
            };
            i = end + 1;
            continue;
        }
        if bytes[i] == b'&' {
            if let Some(semi) = rest[i..].find(';') {
                if semi <= 12 {
                    i += semi + 1;
                    continue;
                }
            }
        }
        if let Some(ch) = rest[i..].chars().next() {
            if ch.is_alphabetic() {
                return true;
            }
            i += ch.len_utf8();
            continue;
        }
        i += 1;
    }
    false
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
            && (is_status(&table.columns[index])
                || has_status_badge(&table.rows, &table.columns[index]))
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
                *index != name && !column.added && has_status_badge(&table.rows, column)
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

fn declared_phone_indices(table: &FlexTable<'_>) -> Vec<usize> {
    let mut indices = Vec::new();
    for spec in &table.phone_columns {
        if let Some(index) =
            find_column(&table.columns, spec).filter(|index| !indices.contains(index))
        {
            indices.push(index);
        }
    }
    indices
}

impl FlexRow {
    /// Marks this row as a summary or total row rendered in `<tfoot>` and kept
    /// visible at the bottom while scrolling.
    pub fn total(mut self) -> Self {
        self.total = true;
        self
    }
}

impl<'a> FlexTable<'a> {
    /// Keeps figures in a compact spreadsheet-style table on phones (< 640 px)
    /// instead of turning rows into cards.
    pub fn phone_table(mut self) -> Self {
        self.phone_table = true;
        self
    }

    /// Columns on a phone, in order. On phone cards the first is the primary
    /// name, a status/result/state/word-badge column is the chip (figures stay
    /// fields), and up to four of the rest are key fields. On a phone table
    /// (`phone_table`), keeps only these columns (plus any column the person
    /// added) visible below 640 px while leaving all columns visible when empty.
    /// Missing specs are ignored; desktop columns and saved views stay as they are.
    pub fn phone_columns(mut self, specs: &[&'a str]) -> Self {
        self.phone_columns = specs.to_vec();
        self
    }

    /// Where this column sits on the phone card, or `None` in phone-table mode.
    pub fn phone_role(&self, column: &FlexColumn) -> Option<PhoneRole> {
        if self.phone_table {
            return None;
        }
        role(self, column)
    }

    /// Sort key that orders columns on a narrow screen. Desktop order ignores it.
    pub fn phone_rank(&self, column: &FlexColumn) -> usize {
        if !self.phone_table {
            return rank(self, column);
        }
        let Some(index) = self
            .columns
            .iter()
            .position(|candidate| candidate.id == column.id)
        else {
            return 999;
        };
        let declared = declared_phone_indices(self);
        if declared.is_empty() {
            return index;
        }
        declared
            .iter()
            .position(|&candidate| candidate == index)
            .unwrap_or(declared.len() + index)
    }

    /// Whether a column is hidden below 640 px in phone-table mode because the
    /// caller narrowed the phone columns with [`Self::phone_columns`].
    pub fn phone_hidden(&self, column: &FlexColumn) -> bool {
        if !self.phone_table || self.phone_columns.is_empty() || column.added {
            return false;
        }
        let declared = declared_phone_indices(self);
        if declared.is_empty() {
            return false;
        }
        let Some(index) = self
            .columns
            .iter()
            .position(|candidate| candidate.id == column.id)
        else {
            return false;
        };
        !declared.contains(&index)
    }

    /// Whether this column is the frozen first column in phone-table mode.
    pub fn phone_sticky(&self, column: &FlexColumn) -> bool {
        if !self.phone_table {
            return false;
        }
        let declared = declared_phone_indices(self);
        let first = declared.first().copied().unwrap_or(0);
        self.columns
            .get(first)
            .is_some_and(|candidate| candidate.id == column.id)
    }

    /// Whether a phone table shows four or more columns below 640 px, so the
    /// frozen first column caps its width and leaves room to swipe sideways.
    pub fn phone_wide(&self) -> bool {
        if !self.phone_table {
            return false;
        }
        self.columns
            .iter()
            .filter(|column| !self.phone_hidden(column))
            .count()
            >= 4
    }

    /// Whether the table has any summary or total rows for `<tfoot>`.
    pub fn has_totals(&self) -> bool {
        self.rows.iter().any(|row| row.total)
    }

    /// Whether an empty cell in this column renders blank rather than a dash
    /// (`—`), so comparison tables leave the unused side (such as an empty
    /// Debit or Credit cell) uncluttered.
    pub fn blank_empty(&self, column: &FlexColumn) -> bool {
        self.phone_table
            && (column.align_right
                || matches!(
                    column.ty,
                    ColumnType::Integer | ColumnType::Float | ColumnType::Decimal
                ))
    }

    /// The `<td>` class for a summary/total cell in `<tfoot>`.
    pub fn total_cell_class(&self, column: &FlexColumn, slot: bool) -> String {
        let mut class = format!("font-semibold text-ink-strong {}", self.row_class());
        if self.compact() {
            class.push_str(" whitespace-nowrap px-1.5 py-0 leading-4.5");
        } else {
            class.push_str(" px-2 py-1");
        }
        if column.align_right {
            class.push_str(" text-right");
        }
        if !slot && column.ty.tabular() {
            class.push_str(" tabular-nums");
        }
        class
    }
}
