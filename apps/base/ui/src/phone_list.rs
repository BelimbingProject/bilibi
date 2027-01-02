//! Which columns a `FlexTable` shows on a narrow screen.
//!
//! Below 640 px a list of records is a stack of cards: the primary name, the
//! status when the list has one, and up to four key fields when declared with
//! [`FlexTable::phone_columns`](crate::flex_table::FlexTable::phone_columns),
//! then each column the person added to the page's own. An empty declaration
//! picks the column that links to the record (or the first column), a status
//! column, then up to two further columns. Any column whose cells hold row
//! buttons or forms stays visible on the card's bottom actions row instead of
//! being hidden.
//!
//! Figures you compare stay a compact table on a phone instead
//! ([`FlexTable::phone_table`](crate::flex_table::FlexTable::phone_table)):
//! sticky header and `Total` row, 13 px tabular figures, two-line wrapped
//! names, and a frozen first column when more columns exist than fit.

use crate::flex_table::{ColumnType, FlexColumn, FlexRow, FlexTable};
use crate::markup::{
    find_tag_end, has_action_control, has_action_link, has_connection_status, has_linked_pill,
    has_switch_control, opens_own_record, opens_record as cell_opens_record, RowActions,
};
use crate::Html;

/// Where a column sits on the phone card.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhoneRole {
    Name,
    Status,
    Field,
    Actions,
}

impl PhoneRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Status => "status",
            Self::Field => "field",
            Self::Actions => "actions",
        }
    }

    pub fn is_field(self) -> bool {
        matches!(self, Self::Field)
    }

    pub fn is_actions(self) -> bool {
        matches!(self, Self::Actions)
    }
}

/// How one column reads on a narrow screen. Desktop ignores it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhoneColumn {
    /// Sort key that orders the columns.
    pub rank: usize,
    /// The place on the phone card, or `None` in phone-table mode.
    pub role: Option<PhoneRole>,
    /// Left out below 640 px because the caller narrowed a phone table with
    /// [`FlexTable::phone_columns`].
    pub hidden: bool,
    /// The frozen first column of a phone table.
    pub sticky: bool,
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

fn is_actions_name(column: &FlexColumn) -> bool {
    let leaf = leaf(&column.spec);
    leaf.eq_ignore_ascii_case("action")
        || leaf.eq_ignore_ascii_case("actions")
        || column.short_label.eq_ignore_ascii_case("action")
        || column.short_label.eq_ignore_ascii_case("actions")
}

fn cell_has_actions(column: &FlexColumn, slot: &Html) -> bool {
    let html = slot.as_str();
    has_action_control(html) || (is_actions_name(column) && has_action_link(html))
}

fn has_visible_text(html: &str) -> bool {
    let mut in_tag = false;
    for byte in html.bytes() {
        match byte {
            b'<' => in_tag = true,
            b'>' => in_tag = false,
            _ if !in_tag && !byte.is_ascii_whitespace() => return true,
            _ => {}
        }
    }
    false
}

fn has_actions(rows: &[FlexRow], column: &FlexColumn) -> bool {
    let mut any_slot = false;
    let mut any_text = false;
    for row in rows {
        if let Some(html) = row.slots.get(&column.id) {
            any_slot = true;
            if cell_has_actions(column, html) {
                return true;
            }
            any_text |= has_visible_text(html.as_str());
        }
    }
    is_actions_name(column) && any_slot && !any_text
}

fn has_switch(rows: &[FlexRow], column: &FlexColumn) -> bool {
    rows.iter().any(|row| {
        row.slots
            .get(&column.id)
            .is_some_and(|html| has_switch_control(html.as_str()))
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

fn layout(table: &FlexTable<'_>, actions: &[bool]) -> Option<Layout> {
    if table.columns.is_empty() {
        return None;
    }
    let declared: Vec<usize> = table
        .phone_columns
        .iter()
        .filter_map(|spec| find_column(&table.columns, spec))
        .collect();
    if declared.is_empty() {
        return Some(default_layout(table, actions));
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
                || (!actions[index] && has_status_badge(&table.rows, &table.columns[index])))
        {
            status = Some(index);
            continue;
        }
        if actions[index] {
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
/// so it never pushes a key field off the card. Columns holding row buttons or
/// forms are kept out of the field slots so they render on the bottom actions
/// row without displacing key fields.
fn default_layout(table: &FlexTable<'_>, actions: &[bool]) -> Layout {
    let name = table
        .columns
        .iter()
        .position(|column| opens_record(&table.rows, column))
        .or_else(|| {
            table
                .columns
                .iter()
                .enumerate()
                .position(|(index, column)| !column.added && !actions[index])
        })
        .or_else(|| table.columns.iter().position(|column| !column.added))
        .unwrap_or(0);
    let status = table
        .columns
        .iter()
        .enumerate()
        .find(|(index, column)| *index != name && !column.added && is_status(column))
        .or_else(|| {
            table.columns.iter().enumerate().find(|(index, column)| {
                *index != name
                    && !column.added
                    && !actions[*index]
                    && has_status_badge(&table.rows, column)
            })
        })
        .map(|(index, _)| index);
    let mut fields = [None; EXPLICIT_MAX_FIELDS];
    let mut count = 0;
    for (index, column) in table.columns.iter().enumerate() {
        if index == name || status == Some(index) || column.added || actions[index] {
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

    /// Where a phone card puts this row's actions.
    pub fn phone_actions(&self) -> RowActions {
        RowActions::of(self.actions.as_str())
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

    /// Where each column sits on a narrow screen, in column order. Choosing a
    /// card's status reads every row, so the template asks once for the table
    /// and hands the answer to each row, never once per cell.
    pub fn phone(&self) -> Vec<PhoneColumn> {
        if self.phone_table {
            let declared = declared_phone_indices(self);
            let first = declared.first().copied().unwrap_or(0);
            return self
                .columns
                .iter()
                .enumerate()
                .map(|(index, column)| {
                    let place = declared.iter().position(|&shown| shown == index);
                    PhoneColumn {
                        rank: place.unwrap_or(declared.len() + index),
                        role: None,
                        hidden: !declared.is_empty() && !column.added && place.is_none(),
                        sticky: index == first,
                    }
                })
                .collect();
        }
        let actions: Vec<bool> = self
            .columns
            .iter()
            .map(|column| has_actions(&self.rows, column))
            .collect();
        let Some(layout) = layout(self, &actions) else {
            return Vec::new();
        };
        let column_count = self.columns.len();
        self.columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let role = layout.role(index).or_else(|| {
                    if actions[index] {
                        Some(PhoneRole::Actions)
                    } else if column.added || has_switch(&self.rows, column) {
                        Some(PhoneRole::Field)
                    } else {
                        None
                    }
                });
                let rank = if role == Some(PhoneRole::Actions) {
                    2 + EXPLICIT_MAX_FIELDS + column_count + index
                } else {
                    layout.rank(index)
                };
                PhoneColumn {
                    rank,
                    role,
                    hidden: false,
                    sticky: false,
                }
            })
            .collect()
    }

    /// Where a promoted action column sits on a phone card for this row:
    /// `below` when the cell holds a control, or `none` so rows with no action
    /// stay clean without an orphan dash or blank row.
    pub fn phone_cell_actions(&self, column: &FlexColumn, slot: &Html) -> &'static str {
        if cell_has_actions(column, slot) {
            RowActions::Below.as_str()
        } else {
            RowActions::None.as_str()
        }
    }

    /// What a row's phone card holds, as the words its stylesheet matches:
    /// `card`, `opens` when a shown cell links to the row's own record (so a
    /// related-record pill beside it taps only as itself), and `inline-actions`
    /// when compact icon actions share the name line. `None` for a table that
    /// stays a table on a phone.
    pub fn phone_row(&self, row: &FlexRow, columns: &[PhoneColumn]) -> Option<&'static str> {
        if self.phone_table || columns.is_empty() {
            return None;
        }
        let opens = self.columns.iter().zip(columns).any(|(column, at)| {
            matches!(at.role, Some(role) if !role.is_actions())
                && row
                    .slots
                    .get(&column.id)
                    .is_some_and(|slot| opens_own_record(slot.as_str()))
        });
        let inline_actions = matches!(row.phone_actions(), RowActions::Inline);
        Some(match (opens, inline_actions) {
            (true, true) => "card opens inline-actions",
            (true, false) => "card opens",
            (false, true) => "card inline-actions",
            (false, false) => "card",
        })
    }

    /// The shown non-actions column that owns a phone card's tap: the lowest-rank
    /// cell that opens the row's own record, or, when none does, the lowest-rank
    /// cell with a linked related-record pill.
    pub fn phone_card_primary(&self, row: &FlexRow, columns: &[PhoneColumn]) -> Option<usize> {
        if self.phone_table || columns.is_empty() {
            return None;
        }
        let own = self
            .columns
            .iter()
            .zip(columns)
            .enumerate()
            .filter(|(_, (column, at))| {
                matches!(at.role, Some(role) if !role.is_actions())
                    && row
                        .slots
                        .get(&column.id)
                        .is_some_and(|slot| opens_own_record(slot.as_str()))
            })
            .min_by_key(|(index, (_, at))| (at.rank, *index))
            .map(|(index, _)| index);
        own.or_else(|| {
            self.columns
                .iter()
                .zip(columns)
                .enumerate()
                .filter(|(_, (column, at))| {
                    matches!(at.role, Some(role) if !role.is_actions())
                        && row
                            .slots
                            .get(&column.id)
                            .is_some_and(|slot| has_linked_pill(slot.as_str()))
                })
                .min_by_key(|(index, (_, at))| (at.rank, *index))
                .map(|(index, _)| index)
        })
    }

    /// What a cell's own markup asks of the phone layout: `link` when a phone
    /// table's cell opens its record; on a card, `parts` when the cell gives
    /// its pieces places of their own, `pill` when it holds a related-record
    /// pill that opens its record, and `confined` when another cell owns the
    /// card's tap so this cell's link or pill stays inside its own cell.
    pub fn phone_slot(&self, slot: &Html) -> Option<&'static str> {
        self.phone_cell_slot(slot, None, 0, None)
    }

    /// Like [`Self::phone_slot`], for a body cell that may yield the card tap
    /// to another column (`primary != Some(index)`).
    pub fn phone_cell_slot(
        &self,
        slot: &Html,
        primary: Option<usize>,
        index: usize,
        at: Option<&PhoneColumn>,
    ) -> Option<&'static str> {
        let html = slot.as_str();
        if self.phone_table {
            return cell_opens_record(html).then_some("link");
        }
        let is_card_cell = at.is_some_and(|col| col.role.is_some_and(|r| !r.is_actions()));
        let parts = has_connection_status(html);
        let pill = has_linked_pill(html);
        let confined = is_card_cell && primary != Some(index) && (pill || opens_own_record(html));
        match (parts, pill, confined) {
            (true, true, true) => Some("parts pill confined"),
            (true, true, false) => Some("parts pill"),
            (true, false, true) => Some("parts confined"),
            (true, false, false) => Some("parts"),
            (false, true, true) => Some("pill confined"),
            (false, true, false) => Some("pill"),
            (false, false, true) => Some("confined"),
            (false, false, false) => None,
        }
    }

    /// Whether a phone table shows four or more columns below 640 px, so the
    /// frozen first column caps its width and leaves room to swipe sideways.
    pub fn phone_wide(&self) -> bool {
        self.phone_table && self.phone().iter().filter(|column| !column.hidden).count() >= 4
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
