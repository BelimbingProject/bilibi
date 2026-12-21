//! The flexible table: a real HTML table whose columns a person adds, removes,
//! reorders and reads through a lens, in normal or compact rows. The markup is
//! `templates/flex_table.html` and the browser half `assets/flex_table.js`.
//!
//! The component is presentation only: it knows nothing about catalogs, links
//! or queries. A host hands it [`FlexColumn`]s and prepared [`FlexRow`]s and
//! handles the one event it raises, `event` (default `"grid"`), whose payload
//! carries an `op`: `add`, `remove`, `move`, `lens`,
//! `since`, `zoom`, `zoom_preset`, `reset`, `sort`, `expand`, `collapse`.
//! `ListColumns` (built-in columns) is one such host; the Grid catalog is
//! another (G-series).
//!
//! Nothing stands above the table but the notch on its frame's top-left edge.
//! It opens the table tab (`crate::table_tab`): every column of the record with
//! a switch, its lens and a drag to reorder; the linked records' columns to
//! add; and the view, which is the row height, the date of a change-since lens
//! while one is worn, the reset and the save form. The notch's `aria-expanded`
//! is the one record of open and is browser-owned (`data-live-ignore`), so a
//! reply that redraws the tab leaves it as the person had it.
//!
//! The zoom is the height of a row in pixels and takes only [`ZOOM_STEPS`]:
//! every one draws a visibly different table. Each press is its own intent and
//! the transport queues them, so three presses on "Taller rows" are three steps.
//!
//! Below 640 px the same rows are cards: a primary name, a status when the
//! list has one, and up to four declared key fields ([`FlexTable::phone_columns`]).
//! The desktop table is unchanged. Tapping a card follows the row's record link.
use crate::list_state::SortDir;
use crate::lists::{Column, Pagination, SortView, TableEmpty};
pub use crate::phone_list::PhoneRole;
use crate::Html;
use askama::Template;
use std::collections::{BTreeMap, BTreeSet};

/// The row heights a table takes, shortest first. A compact row holds one line
/// of small text (18 at its shortest); a normal row what a page draws at full
/// size (32 at its shortest). Nothing between 26 and 32 is offered: it would
/// look the same as its neighbour.
pub const ZOOM_STEPS: [u16; 6] = [18, 22, 26, 32, 36, 40];
const COMPACT_STEPS: [u16; 3] = [18, 22, 26];
/// The row height a table opens at: normal rows.
pub const DEFAULT_ZOOM: u16 = 32;

/// Whether rows are drawn compact (one line, small text) or normal.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RowMode {
    Compact,
    #[default]
    Normal,
}

impl RowMode {
    /// The two named heights, in the order the tab offers them.
    pub const PRESETS: [RowMode; 2] = [RowMode::Normal, RowMode::Compact];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Normal => "normal",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Normal => "Normal",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Compact => "rows-compact",
            Self::Normal => "rows-normal",
        }
    }

    /// The row height the preset sets.
    pub fn zoom(self) -> u16 {
        match self {
            Self::Compact => 18,
            Self::Normal => DEFAULT_ZOOM,
        }
    }

    /// A `zoom_preset` op's `preset`; anything else is no preset.
    pub fn parse(preset: &str) -> Option<Self> {
        Self::PRESETS
            .into_iter()
            .find(|mode| mode.as_str() == preset)
    }
}

/// The offered row height nearest to `value`.
pub fn normalize_zoom(value: i64) -> u16 {
    *ZOOM_STEPS
        .iter()
        .min_by_key(|step| (i128::from(**step) - i128::from(value)).abs())
        .expect("zoom steps")
}

/// The offered row height nearest to the text of an integer; anything else is
/// the default.
pub fn parse_zoom(text: &str) -> u16 {
    text.parse::<i64>()
        .map(normalize_zoom)
        .unwrap_or(DEFAULT_ZOOM)
}

/// One step taller or shorter, staying on the last step at either end.
pub fn step_zoom(zoom: u16, taller: bool) -> u16 {
    let index = ZOOM_STEPS
        .iter()
        .position(|step| *step == normalize_zoom(zoom.into()))
        .expect("zoom step");
    ZOOM_STEPS[if taller {
        (index + 1).min(ZOOM_STEPS.len() - 1)
    } else {
        index.saturating_sub(1)
    }]
}

/// Whether a row this tall is drawn compact or normal.
pub fn row_mode(zoom: u16) -> RowMode {
    if COMPACT_STEPS.contains(&normalize_zoom(zoom.into())) {
        RowMode::Compact
    } else {
        RowMode::Normal
    }
}

/// The class that gives a cell its row height; every step has one, written out
/// so Tailwind sees it.
pub fn row_class(zoom: u16) -> &'static str {
    match normalize_zoom(zoom.into()) {
        18 => "h-4.5",
        22 => "h-5.5",
        26 => "h-6.5",
        32 => "h-8",
        36 => "h-9",
        _ => "h-10",
    }
}

/// What a column holds, for alignment of figures and dates.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ColumnType {
    #[default]
    String,
    Integer,
    Float,
    Decimal,
    Boolean,
    Date,
    Datetime,
    Enum,
}

impl ColumnType {
    /// Figures and dates line up in tabular numerals.
    pub fn tabular(self) -> bool {
        matches!(
            self,
            Self::Integer | Self::Float | Self::Decimal | Self::Date | Self::Datetime
        )
    }
}

/// How a column's cells are drawn: from their [`Cell`], as a rollup that
/// expands in place, or by the host's own fragment ([`FlexRow::slot`]).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ColumnKind {
    #[default]
    Field,
    Rollup,
    Slot,
}

/// The visual encoding of a column. A lens never changes a value's type: a
/// timestamp stays typed through every lens.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Lens {
    #[default]
    Value,
    Bar,
    Band,
    Trend,
    Delta,
}

impl Lens {
    pub const ALL: [Lens; 5] = [Lens::Value, Lens::Bar, Lens::Band, Lens::Trend, Lens::Delta];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Value => "value",
            Self::Bar => "bar",
            Self::Band => "band",
            Self::Trend => "trend",
            Self::Delta => "delta",
        }
    }

    /// The word a lens is called.
    pub fn label(self) -> &'static str {
        match self {
            Self::Value => "Value",
            Self::Bar => "Bar",
            Self::Band => "Colour band",
            Self::Trend => "Trend",
            Self::Delta => "Change since a date",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Value => "bars-3-bottom-left",
            Self::Bar => "chart-bar",
            Self::Band => "paint-brush",
            Self::Trend => "arrow-trending-up",
            Self::Delta => "calendar-days",
        }
    }

    /// A `lens` op's `lens`; anything else is no lens.
    pub fn parse(lens: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == lens)
    }
}

/// How a band position is painted (`app.css` `.flex-table [data-scale]`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scale {
    Sequential,
    Categorical,
    Binary,
}

impl Scale {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sequential => "sequential",
            Self::Categorical => "categorical",
            Self::Binary => "binary",
        }
    }
}

/// Deterministic categorical position in 0..=1 over eight slots:
/// `:erlang.phash2(text, 8) / 7`, so each category paints the same band wherever it appears.
pub fn category(text: &str) -> f64 {
    f64::from(phash2(text.as_bytes()) % 8) / 7.0
}

/// `erlang:phash2/1` of a binary: Bob Jenkins' lookup2 block hash seeded with
/// erts' `HCONST_13`.
fn phash2(bytes: &[u8]) -> u32 {
    const GOLDEN: u32 = 0x9e37_79b9;
    fn mix([mut a, mut b, mut c]: [u32; 3]) -> [u32; 3] {
        a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 13);
        b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 8);
        c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 13);
        a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 12);
        b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 16);
        c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 5);
        a = a.wrapping_sub(b).wrapping_sub(c) ^ (c >> 3);
        b = b.wrapping_sub(c).wrapping_sub(a) ^ (a << 10);
        c = c.wrapping_sub(a).wrapping_sub(b) ^ (b >> 15);
        [a, b, c]
    }
    // Little-endian words of up to four bytes; a short tail word reads as
    // lookup2's fall-through switch adds it.
    let word = |chunk: &[u8]| {
        chunk
            .iter()
            .enumerate()
            .fold(0u32, |word, (i, byte)| word | u32::from(*byte) << (8 * i))
    };
    let mut state = [GOLDEN, GOLDEN, GOLDEN.wrapping_mul(13)];
    let (blocks, tail) = bytes.as_chunks::<12>();
    for block in blocks {
        for (lane, chunk) in state.iter_mut().zip(block.chunks(4)) {
            *lane = lane.wrapping_add(word(chunk));
        }
        state = mix(state);
    }
    // The tail fills a and b from its first eight bytes; its last three land
    // in c above the low byte, which holds the length.
    state[2] = state[2].wrapping_add(bytes.len() as u32);
    for (index, chunk) in tail.chunks(4).enumerate() {
        let added = if index == 2 {
            word(chunk) << 8
        } else {
            word(chunk)
        };
        state[index] = state[index].wrapping_add(added);
    }
    mix(state)[2]
}

/// One column. `id` is DOM-safe and unique in the table; `spec` is what the
/// host's handler gets back; `label` is the full path (the tooltip) and
/// `short_label` what the heading shows.
#[derive(Clone, Debug, PartialEq)]
pub struct FlexColumn {
    pub id: String,
    pub spec: String,
    pub label: String,
    pub short_label: String,
    pub ty: ColumnType,
    pub kind: ColumnKind,
    pub lens: Lens,
    pub lenses: Vec<Lens>,
    pub sortable: bool,
    /// The owner's list sort key when it differs from the column spec.
    /// Events still carry the spec; ListColumns maps it to this key.
    pub sort_key: Option<String>,
    pub removable: bool,
    pub align_right: bool,
    /// The sort button's id; defaults to `<table>-sort-<id>`.
    pub sort_id: Option<String>,
    /// What the column means, shown as a tooltip on an info button beside
    /// the heading; empty shows no button.
    pub hint: String,
    /// The person added it to the page's own columns, so a phone card shows
    /// it as one more field.
    pub added: bool,
}

impl FlexColumn {
    /// A sortable, removable string field read through the value lens.
    /// Panics on an id that is not DOM-safe, as a programming error.
    pub fn new(id: &str, spec: &str, label: &str) -> Self {
        assert!(
            !id.is_empty()
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "a flex column id must be a DOM-safe string"
        );
        Self {
            id: id.into(),
            spec: spec.into(),
            label: label.into(),
            short_label: label.into(),
            ty: ColumnType::String,
            kind: ColumnKind::Field,
            lens: Lens::Value,
            lenses: vec![Lens::Value],
            sortable: true,
            sort_key: None,
            removable: true,
            align_right: false,
            sort_id: None,
            hint: String::new(),
            added: false,
        }
    }

    pub fn short(mut self, short_label: &str) -> Self {
        self.short_label = short_label.into();
        self
    }

    pub fn typed(mut self, ty: ColumnType) -> Self {
        self.ty = ty;
        self
    }

    pub fn kind(mut self, kind: ColumnKind) -> Self {
        self.kind = kind;
        self
    }

    /// The lens worn and the lenses offered; the worn one is always offered.
    pub fn lenses(mut self, lens: Lens, lenses: &[Lens]) -> Self {
        self.lens = lens;
        self.lenses = lenses.to_vec();
        if !self.lenses.contains(&lens) {
            self.lenses.insert(0, lens);
        }
        self
    }

    pub fn unsortable(mut self) -> Self {
        self.sortable = false;
        self
    }

    /// Explain the column in a short sentence beside its heading.
    pub fn hint(mut self, hint: &str) -> Self {
        self.hint = hint.into();
        self
    }

    pub fn fixed(mut self) -> Self {
        self.removable = false;
        self
    }

    pub fn right(mut self) -> Self {
        self.align_right = true;
        self
    }

    pub fn sort_id(mut self, sort_id: &str) -> Self {
        self.sort_id = Some(sort_id.into());
        self
    }

    /// Wears `lens` when the column offers it; reports whether it did.
    pub fn wear(&mut self, lens: Lens) -> bool {
        let offered = self.lenses.contains(&lens);
        if offered {
            self.lens = lens;
        }
        offered
    }

    pub fn lens_menu(&self) -> bool {
        self.lenses.len() > 1
    }

    pub fn lens_aria(&self) -> String {
        format!("Lens for {}: {}", self.label, self.lens.label())
    }

    pub fn lens_title(&self) -> String {
        format!("Lens: {}", self.lens.label())
    }

    pub fn band_lens(&self) -> bool {
        self.lens == Lens::Band
    }
}

/// A timestamp kept typed through every lens: the RFC 3339 instant and both
/// server-decidable texts, so the browser follows a clock-mode change by
/// copying a server string. Fill it from `bilibi_datetime::Rendered`; never
/// preformat an instant into [`Cell::text`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Instant {
    pub iso: String,
    /// The text for the display mode (the UTC text in `local` mode).
    pub text: String,
    pub company: String,
    pub utc: String,
    /// `company`, `local` or `utc`.
    pub mode: String,
    /// `datetime`, `date` or `time`.
    pub format: &'static str,
    /// `minute` or `second`.
    pub precision: &'static str,
}

impl Instant {
    pub fn new(iso: &str, text: &str, company: &str, utc: &str, mode: &str) -> Self {
        Self {
            iso: iso.into(),
            text: text.into(),
            company: company.into(),
            utc: utc.into(),
            mode: mode.into(),
            format: "datetime",
            precision: "minute",
        }
    }
}

/// One timestamp through the same markup a flexible-table datetime cell uses.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "flex_table.html" as flex %}{% call flex::instant(id=id, i=instant) %}{% endcall %}"#,
    ext = "html"
)]
pub struct InstantView<'a> {
    pub id: &'a str,
    pub instant: &'a Instant,
}

/// What a cell's value is, beyond its text. A calendar date is zone-free.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Typed {
    #[default]
    Text,
    Instant(Instant),
    /// `iso` is `YYYY-MM-DD`; `text` its `6 Nov 2026` reading.
    Date {
        iso: String,
        text: String,
    },
}

/// One prepared cell: the text to show, the typed value, its 0..1 position in
/// the column's range (`n`), the band that position falls in and how bands
/// are painted, and the monthly values a trend lens draws.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell {
    pub text: String,
    pub typed: Typed,
    pub n: Option<f64>,
    pub band: Option<u8>,
    pub scale: Option<Scale>,
    pub series: Vec<f64>,
}

impl Cell {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    pub fn instant(instant: Instant) -> Self {
        Self {
            text: instant.text.clone(),
            typed: Typed::Instant(instant),
            ..Self::default()
        }
    }

    pub fn date(iso: &str, text: &str) -> Self {
        Self {
            text: text.into(),
            typed: Typed::Date {
                iso: iso.into(),
                text: text.into(),
            },
            ..Self::default()
        }
    }

    /// Places the cell in its column's range.
    pub fn at(mut self, n: f64, band: u8, scale: Scale) -> Self {
        self.n = Some(n);
        self.band = Some(band);
        self.scale = Some(scale);
        self
    }

    pub fn series(mut self, series: Vec<f64>) -> Self {
        self.series = series;
        self
    }

    /// The bar width the hook applies, as a percentage.
    pub fn bar_width(&self) -> Option<i64> {
        self.n.map(|n| (n * 100.0).round() as i64)
    }

    /// The points of a sparkline in a 60 by 16 box, for two values or more.
    pub fn sparkline(&self) -> Option<String> {
        sparkline(&self.series)
    }
}

/// The trend lens's small line, drawn by the shared chart module.
pub use crate::chart::sparkline;

/// A value in an expanded rollup's inner table.
#[derive(Clone, Debug, PartialEq)]
pub enum Plain {
    Missing,
    Text(String),
    Bool(bool),
    Instant(Instant),
}

impl Plain {
    /// The word for a value that is not a timestamp.
    pub fn word(&self) -> &str {
        match self {
            Self::Missing => "—",
            Self::Text(text) => text,
            Self::Bool(true) => "Yes",
            Self::Bool(false) => "No",
            Self::Instant(instant) => &instant.text,
        }
    }

    pub fn instant(&self) -> Option<&Instant> {
        match self {
            Self::Instant(instant) => Some(instant),
            _ => None,
        }
    }
}

/// One line a rollup collapsed, keyed by its target's field names.
pub type ExpansionRow = BTreeMap<String, Plain>;

/// One row. `key` identifies it to the host (`expand`/`collapse` carry it);
/// its DOM id is `<table>-row-<key_id(key)>` unless `dom_id` names one.
#[derive(Clone, Debug, Default)]
pub struct FlexRow {
    pub key: String,
    pub dom_id: Option<String>,
    pub cells: BTreeMap<String, Cell>,
    /// The host's own fragment for a column, by column id: a list keeps its
    /// links and badges while gaining walked columns beside them.
    pub slots: BTreeMap<String, Html>,
    pub actions: Html,
    /// The record's accessible name ("Ada Lovelace"), so its selection tick
    /// reads "Select Ada Lovelace"; the first column's text when absent.
    pub label: Option<String>,
    /// The record this row is, as `(kind, id)` of `base/records`: the row can
    /// then be dragged onto a page that accepts that kind (`drops.rs`), or
    /// all the ticked rows with it. Set only when something accepts the kind.
    pub record: Option<(String, String)>,
    /// Rollups opened in place, by column id, with the lines they collapsed.
    pub expanded: BTreeMap<String, Vec<ExpansionRow>>,
}

impl FlexRow {
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            ..Self::default()
        }
    }

    pub fn cell(mut self, column_id: &str, cell: Cell) -> Self {
        self.cells.insert(column_id.into(), cell);
        self
    }

    pub fn slot(mut self, column_id: &str, html: Html) -> Self {
        self.slots.insert(column_id.into(), html);
        self
    }

    /// Makes the row a draggable record (`crate::drops`).
    pub fn record(mut self, kind: impl Into<String>, id: impl Into<String>) -> Self {
        self.record = Some((kind.into(), id.into()));
        self
    }

    /// The row's drag attributes, empty for a row that is no record.
    pub fn drag_attributes(&self) -> Html {
        match &self.record {
            Some((kind, id)) => crate::drops::drag_attributes(kind, id),
            None => Html::EMPTY,
        }
    }
}

/// A DOM id fragment for a row key, safe for any key: every character outside
/// `[A-Za-z0-9_-]` becomes `_` and its UTF-8 bytes in upper-case hex.
pub fn key_id(key: &str) -> String {
    let mut id = String::with_capacity(key.len());
    for character in key.chars() {
        if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
            id.push(character);
        } else {
            id.push('_');
            let mut bytes = [0; 4];
            for byte in character.encode_utf8(&mut bytes).bytes() {
                id.push_str(&format!("{byte:02X}"));
            }
        }
    }
    id
}

/// Rows ticked for a bulk action: a tick per row, one for the page in the
/// heading, and a bar above the table that counts them, offers every row the
/// filters match and carries the page's bulk actions. The selection lives on
/// the server; each tick raises `event` with an `op`: `row` (with its `key`),
/// `page`, `all` or `clear`, which [`Selection::apply`] applies (issue 133).
#[derive(Clone, Debug, Default)]
pub struct Selection {
    pub event: String,
    /// The keys of the ticked rows, on this page or another.
    pub selected: BTreeSet<String>,
    /// Every row the list's filters match is selected, not only `selected`.
    pub all_matching: bool,
    /// With `all_matching`, the rows the person unticked since: every
    /// matching row but these is selected.
    pub excluded: BTreeSet<String>,
    /// How many rows the filters match.
    pub matching: u64,
    /// What the rows are called, plural and lower case: "contacts".
    pub noun: String,
    /// The page's bulk actions, shown while something is selected.
    pub actions: Html,
}

impl Selection {
    /// The most keys one selection holds, ticked or left out: a bound on
    /// what a page keeps and sends, not a policy (an owner's own limit
    /// refuses a larger action).
    pub const MAX_KEYS: usize = 10_000;

    /// Applies a tick (`event` with `op` and, for a row, its `key`), given
    /// the keys of the rows on screen: `row` toggles one row, and after
    /// "Select all N matching" makes it an exception (or stops it being
    /// one); `page` ticks the rows on screen, or unticks them when all are
    /// ticked; `all` selects every matching row; anything else clears. A
    /// list page keeps its `Selection` and calls this from its selection
    /// event, so every list ticks the same way.
    pub fn apply(&mut self, op: &str, key: Option<&str>, page: &[String]) {
        match op {
            "row" => {
                let Some(key) = key.filter(|key| !key.is_empty() && key.len() <= 100) else {
                    return;
                };
                let keys = if self.all_matching {
                    &mut self.excluded
                } else {
                    &mut self.selected
                };
                if !keys.remove(key) && keys.len() < Self::MAX_KEYS {
                    keys.insert(key.to_owned());
                }
            }
            "page" if self.all_matching => {
                if page.iter().any(|key| self.excluded.contains(key)) {
                    for key in page {
                        self.excluded.remove(key);
                    }
                } else {
                    for key in page {
                        if self.excluded.len() < Self::MAX_KEYS {
                            self.excluded.insert(key.clone());
                        }
                    }
                }
            }
            "page" => {
                if !page.is_empty() && page.iter().all(|key| self.selected.contains(key)) {
                    for key in page {
                        self.selected.remove(key);
                    }
                } else {
                    for key in page {
                        if self.selected.len() < Self::MAX_KEYS {
                            self.selected.insert(key.clone());
                        }
                    }
                }
            }
            "all" => {
                self.all_matching = true;
                self.excluded.clear();
            }
            _ => self.clear(),
        }
    }

    /// Unticks everything, as a change of the list's filters or sort does.
    pub fn clear(&mut self) {
        self.all_matching = false;
        self.selected.clear();
        self.excluded.clear();
    }

    /// How many rows a bulk action would take.
    pub fn count(&self) -> u64 {
        if self.all_matching {
            self.matching.saturating_sub(self.excluded.len() as u64)
        } else {
            self.selected.len() as u64
        }
    }
}

/// The planner's estimate for the statement that scales bars and bands over
/// the whole table; `heavy` shows the warning above it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cost {
    pub estimate: f64,
    pub heavy: bool,
}

/// The flexible table. Build with [`FlexTable::new`], set the public fields
/// the page needs, and render it like any other typed component.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "flex_table.html" as flex %}{% call flex::flex_table(t=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct FlexTable<'a> {
    pub id: &'a str,
    pub columns: Vec<FlexColumn>,
    /// Column specs on the phone card, in order: the primary name, then the
    /// status when one of them is a status column, then up to four key fields.
    /// Empty picks a name, a status and up to two fields. Matches `spec` or `id`.
    pub phone_columns: Vec<&'a str>,
    pub rows: Vec<FlexRow>,
    /// The height of a row, one of [`ZOOM_STEPS`]; it decides the mode.
    pub zoom: u16,
    /// The one event every operation raises, with an `op`.
    pub event: &'a str,
    /// `data-target` of a mounted panel; empty for the page itself.
    pub target: &'a str,
    pub sort_by: Option<&'a str>,
    pub sort_dir: Option<SortDir>,
    /// A list's own sort event; empty sends sorting through `event` with
    /// `op: sort`.
    pub sort_event: &'a str,
    /// `data-target` for `sort_event`; ignored when sorting through `event`.
    pub sort_target: &'a str,
    /// Every other column the reader may show. The table tab lists those of
    /// the record itself as switches and the linked ones to add.
    pub suggestions: Vec<FlexColumn>,
    /// The table tab's column order by spec, hidden ones included
    /// ([`crate::ColumnOrder`]); empty lists the shown columns first.
    pub order: Vec<String>,
    pub cost: Option<Cost>,
    /// The `YYYY-MM-DD` a change-since lens compares against.
    pub since: Option<&'a str>,
    /// Screen-reader caption naming the table.
    pub caption: &'a str,
    /// False inside a `p-0` card, so the card is the one frame around the table.
    pub framed: bool,
    /// Classes for the frame, such as padding a `p-0` card leaves out.
    pub class: &'a str,
    /// Renders the trailing actions column from [`FlexRow::actions`].
    pub actions: bool,
    /// Shown when there are no rows.
    pub empty: Option<TableEmpty>,
    /// Row ticks and the selection bar; `None` draws neither.
    pub selection: Option<Selection>,
    /// The saved views strip and the save form; `None` draws neither.
    pub views: Option<ViewsBar>,
    /// What the list is filtered by, in words, for a saved view's name
    /// ([`Self::filtered`]).
    pub filters: Vec<String>,
    /// Total record count shown beside the customization notch; overrides
    /// [`Self::pagination`]'s counts when both are set. For paginated tables,
    /// prefer [`Self::pagination`] so the top count and bottom pager stay in sync.
    pub counts: Option<crate::list_state::PageCounts>,
    /// Pagination controls rendered directly beneath the table; also supplies
    /// the top-of-grid record count unless [`Self::counts`] is set explicitly.
    pub pagination: Option<Pagination<'a>>,
}

/// One saved list view on the views strip: a link to the page's own address
/// with the view's query, so the page applies the reader's own access.
#[derive(Clone, Debug)]
pub struct ViewLink {
    pub id: i64,
    pub name: String,
    /// The view's query string, without the leading `?`.
    pub query: String,
    /// Whom it is shared with, in words, for its tooltip.
    pub audience: String,
    /// The reader saved it, so may delete it.
    pub deletable: bool,
}

/// Whom a view is to be saved for, kept in the tab after a refused save.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SaveViewDraft {
    /// `"only_me"`, `"everyone"`, or `"role"`.
    pub audience: String,
    /// Selected staff role ID as decimal text, or empty.
    pub role_id: String,
}

impl SaveViewDraft {
    pub fn audience(&self) -> &str {
        if self.audience.is_empty() {
            "only_me"
        } else {
            &self.audience
        }
    }
}

/// The saved views of a list: the strip of views to open, the save form in the
/// table tab, and the state of a delete awaiting its confirmation. A person
/// types no name: the server names the view from its filters and sort.
#[derive(Clone, Debug, Default)]
pub struct ViewsBar {
    pub links: Vec<ViewLink>,
    /// Whether the reader may share a view; the tab then asks with whom.
    pub can_share: bool,
    /// The staff roles a view may be shared with, by name.
    pub roles: Vec<(i64, String)>,
    /// The view whose delete awaits the reader's confirmation.
    pub confirming: Option<i64>,
    /// What the last delete said, when it was refused.
    pub notice: Option<String>,
    /// Incremented after every successful save so the browser clears the form.
    pub save_seq: u64,
    /// Why the last save was refused, shown in the tab.
    pub save_error: Option<String>,
    /// What the form keeps after a refused save.
    pub save_draft: SaveViewDraft,
}

impl ViewsBar {
    /// Whether this view's delete awaits the reader's confirmation.
    pub fn confirming_link(&self, link: &ViewLink) -> bool {
        self.confirming == Some(link.id)
    }

    pub fn save_audience_group(&self, table_id: &str) -> crate::forms::RadioGroup {
        let mut choices = vec![
            crate::forms::Choice::new("Only me", "only_me"),
            crate::forms::Choice::new("Everyone", "everyone"),
        ];
        if !self.roles.is_empty() {
            choices.push(crate::forms::Choice::new("Specific role", "role"));
        }
        crate::forms::RadioGroup::new(
            format!("{table_id}-save-view-audience"),
            "audience",
            choices,
        )
        .label("Visible to")
        .value(self.save_draft.audience())
        .wrapper_class("mb-3")
    }

    pub fn save_role_combobox(&self, table_id: &str) -> crate::forms::Combobox {
        let choices = self
            .roles
            .iter()
            .map(|(id, name)| crate::forms::Choice::new(name.clone(), id.to_string()))
            .collect();
        crate::forms::Combobox::new(format!("{table_id}-save-view-role"), "role_id")
            .label("Role")
            .value(self.save_draft.role_id.clone())
            .options(choices)
            .placeholder("Choose a role…")
            .wrapper_class("mb-3")
    }
}

impl<'a> FlexTable<'a> {
    pub fn new(id: &'a str, columns: Vec<FlexColumn>, rows: Vec<FlexRow>) -> Self {
        Self {
            id,
            columns,
            phone_columns: Vec::new(),
            rows,
            zoom: DEFAULT_ZOOM,
            event: "grid",
            target: "",
            sort_by: None,
            sort_dir: None,
            sort_event: "",
            sort_target: "",
            suggestions: Vec::new(),
            order: Vec::new(),
            cost: None,
            since: None,
            caption: "",
            framed: true,
            class: "",
            actions: false,
            empty: None,
            selection: None,
            views: None,
            filters: Vec::new(),
            counts: None,
            pagination: None,
        }
    }

    /// Attaches pagination controls directly beneath the table and populates
    /// the top-of-grid record count beside the customization notch.
    pub fn pagination(mut self, pagination: Pagination<'a>) -> Self {
        self.pagination = Some(pagination);
        self
    }

    /// Shows the total record count beside the table's customization notch.
    /// Paginated tables should call [`Self::pagination`] instead, which sets
    /// the count automatically.
    pub fn counts(mut self, counts: crate::list_state::PageCounts) -> Self {
        self.counts = Some(counts);
        self
    }

    pub fn total_label(&self) -> Option<String> {
        let counts = self
            .counts
            .or_else(|| self.pagination.as_ref().map(|p| p.counts))?;
        let n = counts.total_entries;
        Some(match (n, counts.more) {
            (1, false) => "1 record".into(),
            (_, true) => format!("{n}+ records"),
            (_, false) => format!("{n} records"),
        })
    }

    /// Columns on the phone card, in order. The first is the primary name.
    /// A status, result, state or word-badge column is the chip; figures stay fields.
    /// Up to four of the rest are the key fields, and a column the person added is one
    /// more. Missing specs are ignored. Desktop columns and saved views stay
    /// as they are. An empty list picks a name,
    /// a status and two key fields from the visible columns.
    pub fn phone_columns(mut self, specs: &[&'a str]) -> Self {
        self.phone_columns = specs.to_vec();
        self
    }

    /// Where this column sits on the phone card, if it is one of the card's columns.
    pub fn phone_role(&self, column: &FlexColumn) -> Option<crate::phone_list::PhoneRole> {
        crate::phone_list::role(self, column)
    }

    /// Sort key that puts the phone card's columns first. Desktop order ignores it.
    pub fn phone_rank(&self, column: &FlexColumn) -> usize {
        crate::phone_list::rank(self, column)
    }

    pub fn sorted(mut self, sort_by: Option<&'a str>, sort_dir: Option<SortDir>) -> Self {
        self.sort_by = sort_by;
        self.sort_dir = sort_dir;
        self
    }

    /// Says what the list is filtered by ([`FilterToolbar::words`]), so a view
    /// saved from it is named in the words on the screen.
    ///
    /// [`FilterToolbar::words`]: crate::FilterToolbar::words
    pub fn filtered(mut self, words: Vec<String>) -> Self {
        self.filters = words;
        self
    }

    pub fn mode(&self) -> RowMode {
        row_mode(self.zoom)
    }

    pub fn presets(&self) -> &'static [RowMode] {
        &RowMode::PRESETS
    }

    pub fn compact(&self) -> bool {
        self.mode() == RowMode::Compact
    }

    pub fn zoom(&self) -> u16 {
        normalize_zoom(self.zoom.into())
    }

    pub fn row_class(&self) -> &'static str {
        row_class(self.zoom)
    }

    pub fn shortest(&self) -> bool {
        self.zoom() <= ZOOM_STEPS[0]
    }

    pub fn tallest(&self) -> bool {
        self.zoom() >= ZOOM_STEPS[ZOOM_STEPS.len() - 1]
    }

    /// Whether a change-since lens is worn, which shows its date control.
    pub fn delta(&self) -> bool {
        self.columns.iter().any(|column| column.lens == Lens::Delta)
    }

    /// The change-since date as its date box shows it ("6 Nov 2026").
    pub fn since_text(&self) -> String {
        crate::forms::date_text("date", self.since.unwrap_or_default())
    }

    pub fn cost_text(&self, cost: &Cost) -> String {
        format!(
            "Heavy query: scaling these bars and colour bands reads the whole table, and the planner estimates a cost of {}. Fewer rollups under a bar or band lens would lighten it.",
            cost.estimate.trunc() as i64
        )
    }

    pub fn sort_view<'c>(&'c self, column: &'c FlexColumn) -> SortView<'c> {
        let own = self.sort_event.is_empty();
        SortView {
            table_id: self.id,
            sort_by: self
                .sort_by
                .filter(|key| *key == column.sort_key.as_deref().unwrap_or(&column.spec))
                .map(|_| column.spec.as_str()),
            sort_dir: self.sort_dir,
            event: if own { self.event } else { self.sort_event },
            target: if own { self.target } else { self.sort_target },
            op: if own { "sort" } else { "" },
        }
    }

    /// The sort button's id: the column's own, or `<table>-sort-<column id>`.
    pub fn sort_id(&self, column: &FlexColumn) -> String {
        column
            .sort_id
            .clone()
            .unwrap_or_else(|| format!("{}-sort-{}", self.id, column.id))
    }

    /// The column as the shared sort heading takes it; `sort_id` is
    /// [`Self::sort_id`].
    pub fn heading<'c>(&self, column: &'c FlexColumn, sort_id: &'c str) -> Column<'c> {
        Column {
            label: &column.short_label,
            sort: &column.spec,
            sort_id,
            align_right: column.align_right,
        }
    }

    pub fn aria_sort(&self, column: &FlexColumn) -> Option<&'static str> {
        if column.sortable {
            self.sort_view(column).aria_sort(&column.spec)
        } else {
            None
        }
    }

    pub fn colspan(&self) -> usize {
        self.columns.len() + usize::from(self.actions) + usize::from(self.selection.is_some())
    }

    /// Whether a row is ticked, by itself or with every matching row.
    pub fn ticked(&self, row: &FlexRow) -> bool {
        self.selection.as_ref().is_some_and(|s| {
            if s.all_matching {
                !s.excluded.contains(&row.key)
            } else {
                s.selected.contains(&row.key)
            }
        })
    }

    /// The row tick's accessible name: the record's own label, else the
    /// primary cell's text.
    pub fn selection_label<'r>(&self, row: &'r FlexRow) -> Option<&'r str> {
        if let Some(label) = row.label.as_deref().filter(|label| !label.is_empty()) {
            return Some(label);
        }
        let primary = self.columns.first()?;
        row.cells
            .get(&primary.id)
            .map(|cell| cell.text.as_str())
            .filter(|label| !label.is_empty())
    }

    /// The page tick's `aria-checked`:  `true` when every row here is
    /// ticked, `mixed` when some are.
    pub fn page_ticked(&self) -> &'static str {
        let ticked = self.rows.iter().filter(|row| self.ticked(row)).count();
        if ticked > 0 && ticked == self.rows.len() {
            "true"
        } else if ticked > 0 {
            "mixed"
        } else {
            "false"
        }
    }

    /// Whether the bar offers every row the filters match: the whole page
    /// is ticked and more rows match than it shows.
    pub fn offers_all(&self) -> bool {
        self.selection.as_ref().is_some_and(|s| {
            !s.all_matching && self.page_ticked() == "true" && s.matching > s.selected.len() as u64
        })
    }

    pub fn row_dom_id(&self, row: &FlexRow) -> String {
        row.dom_id
            .clone()
            .unwrap_or_else(|| format!("{}-row-{}", self.id, key_id(&row.key)))
    }

    pub fn opened_id(&self, row: &FlexRow, column_id: &str) -> String {
        format!("{}-{column_id}", self.row_dom_id(row))
    }

    pub fn cell_id(&self, row: &FlexRow, column: &FlexColumn) -> String {
        format!("{}-cell-{}-{}", self.id, key_id(&row.key), column.id)
    }

    pub fn expand_id(&self, row: &FlexRow, column: &FlexColumn) -> String {
        format!("{}-expand-{}-{}", self.id, key_id(&row.key), column.id)
    }

    pub fn lens_menu_id(&self, column: &FlexColumn) -> String {
        format!("{}-lens-{}", self.id, column.id)
    }

    /// The `<td>` class of a cell drawn from its value or the host's slot.
    pub fn cell_class(&self, column: &FlexColumn, slot: bool) -> String {
        let mut class = format!("text-ink {} {}", self.row_class(), self.density());
        if column.align_right {
            class.push_str(" text-right");
        }
        if !slot && column.ty.tabular() {
            class.push_str(" tabular-nums");
        }
        class
    }

    pub fn rollup_class(&self) -> String {
        format!(
            "text-ink tabular-nums {} {}",
            self.row_class(),
            self.density()
        )
    }

    /// A compact row is one line however long its text is.
    fn density(&self) -> &'static str {
        if self.compact() {
            "whitespace-nowrap px-1.5 py-0 leading-4.5"
        } else {
            "px-2 py-0.5"
        }
    }

    /// `data-band` of a cell worn through the band lens.
    pub fn band(&self, column: &FlexColumn, cell: &Option<&Cell>) -> Option<u8> {
        cell.filter(|_| column.band_lens())
            .and_then(|cell| cell.band)
    }

    /// `data-scale` of a banded cell.
    pub fn scale(&self, column: &FlexColumn, cell: &Option<&Cell>) -> Option<&'static str> {
        self.band(column, cell)?;
        cell.and_then(|cell| cell.scale).map(Scale::as_str)
    }

    pub fn cell<'r>(&self, row: &'r FlexRow, column: &FlexColumn) -> Option<&'r Cell> {
        row.cells.get(&column.id)
    }

    pub fn slot<'r>(&self, row: &'r FlexRow, column: &FlexColumn) -> Option<&'r Html> {
        row.slots.get(&column.id)
    }

    pub fn is_expanded(&self, row: &FlexRow, column: &FlexColumn) -> bool {
        row.expanded.contains_key(&column.id)
    }

    /// An expansion's headings: its first line's field names, sorted, with
    /// underscores spaced and the first letter capitalized.
    pub fn headings(&self, lines: &[ExpansionRow]) -> Vec<(String, String)> {
        lines
            .first()
            .map(|line| {
                line.keys()
                    .map(|key| {
                        let spaced = key.replace('_', " ").to_lowercase();
                        let mut chars = spaced.chars();
                        let label = chars
                            .next()
                            .map(|first| first.to_uppercase().chain(chars).collect())
                            .unwrap_or_default();
                        (key.clone(), label)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn has_empty(&self) -> bool {
        self.rows.is_empty() && self.empty.is_some()
    }
}
