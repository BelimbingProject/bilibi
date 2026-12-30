//! The shared chart: one server-rendered SVG figure for a KPI number, bars,
//! stacked bars, lines, a pie or a donut (BelimbingProject/bilibi#128). A module passes categories and named series and gets a
//! `<figure>` back; it owns no chart markup, CSS or JavaScript.
//!
//! - Colours are the data roles `cat-1..8` (`DESIGN.md`), never status
//!   colours, so a chart reads the same in light and dark themes. Series take
//!   them in order.
//! - Geometry is computed here and written as SVG attributes; nothing uses a
//!   `style` attribute, which the Content Security Policy forbids.
//! - Every figure is labelled (its title names the SVG, and a sentence
//!   describes it), every mark carries a `<title>`, and a "Data" fold holds the
//!   exact numbers as a table: the fallback for a screen reader, for a value too
//!   small to see and for every row when a chart windows or groups a tail into
//!   `"Other"`.
//! - An axis chart keeps 1:1 user units (one unit is one px) so `text-xs`
//!   (11 px) labels never scale. The browser (`ChartFit` in `assets/chart_fit.js`)
//!   fits the plot to its card width and turns or thins labels to avoid
//!   overlap, scrolling horizontally only when categories need more width than
//!   the container holds, up to 3,200 px. Past the category cap, a date axis
//!   windows to the latest values and non-date categories keep the largest plus
//!   `"Other"`; pies and donuts past [`MAX_SLICES`] and series past
//!   [`MAX_SERIES`] likewise keep the largest plus `"Other"`. A quiet caption
//!   names what is shown, while the Data table keeps every exact row. The first
//!   and last flat date labels stay inside the figure. [`MAX_CATEGORIES`] is
//!   the one-series bar cap; the real cap depends on the kind and how many
//!   series share each category.
//! - A category that is `YYYY-MM-DD`, `Week of YYYY-MM-DD` or `Sep 2025` is
//!   written `6 Nov 2026`. An RFC3339 instant follows the viewer's mode
//!   (`Chart::with_clock`): `utc` writes `6 Nov 2026, 16:00 UTC`, and
//!   `company` or `local` writes the company zone. When the axis is dates,
//!   its text and the Data fold carry the DateTime hook, so the top bar can
//!   switch. A mix of an instant and another word stays shortened and does
//!   not take the hook. A calendar day is not moved into another zone.
use crate::chart_window::{
    finite_value, format_exact, format_number, indexes, layout_axis, window_axes, window_pie,
    DateKey, PlottedCategory, PlottedSeries, Scale, MAX_DATE_CANDIDATES,
};
use askama::Template;
use jiff::{civil::Date, tz::TimeZone, Timestamp};

/// Series one chart draws; one data colour each.
pub const MAX_SERIES: usize = 8;
/// Categories one series of bars can draw. A line fits more and grouped bars
/// fit fewer; see `category_cap`.
pub const MAX_CATEGORIES: usize = ((MAX_WIDTH - LEFT - RIGHT) / MIN_BAND) as usize;
/// Slices of a pie or donut; past this a bar chart reads better.
pub const MAX_SLICES: usize = 8;

/// Initial server-rendered width before `ChartFit` sizes to the card.
/// Narrow enough to fit inside a 390 px phone card without scrolling.
const SSR_WIDTH: f64 = 280.0;
/// The widest a bar or line chart grows. Past this the reader filters.
const MAX_WIDTH: f64 = 3200.0;
/// The narrowest category on a bar chart, in user units (one unit is one px).
const MIN_BAND: f64 = 6.0;
/// The narrowest category on a line chart. Lines share the band.
const MIN_LINE: f64 = 4.0;
pub(crate) const HEIGHT: f64 = 240.0;
/// The narrowest value-axis margin; it widens to fit the longest tick label.
const LEFT: f64 = 44.0;
pub(crate) const RIGHT: f64 = 12.0;
const TOP: f64 = 12.0;
pub(crate) const BOTTOM: f64 = 36.0;
/// Category labels shown along a non-date axis at most; the rest are in each
/// mark's title and the table.
const AXIS_LABELS: usize = 12;
const LABEL_CHARS: usize = 14;
/// The width of one character of `text-xs` (11px) label text, near enough
/// to lay out by. The figure is not stretched, so one user unit is one px.
pub(crate) const CHAR_W: f64 = 6.6;
/// Category labels that do not fit their spacing turn by this many degrees.
pub(crate) const TURN: f64 = 40.0;
/// Longest `timeZoneName: "short"` en-GB writes (`GMT+13:45`). Local can be
/// that long after the figure is drawn, whichever mode the server used.
const LOCAL_ZONE_CHARS: usize = 9;
/// Ticks on a value axis at most; a round step gives four to ten.
const MAX_TICKS: f64 = 20.0;
const TOO_LARGE: &str = "These values are beyond the scale a chart can draw. The data is below.";

// Written out so the stylesheet build finds every class.
const FILL: [&str; MAX_SERIES] = [
    "fill-cat-1",
    "fill-cat-2",
    "fill-cat-3",
    "fill-cat-4",
    "fill-cat-5",
    "fill-cat-6",
    "fill-cat-7",
    "fill-cat-8",
];
const STROKE: [&str; MAX_SERIES] = [
    "stroke-cat-1",
    "stroke-cat-2",
    "stroke-cat-3",
    "stroke-cat-4",
    "stroke-cat-5",
    "stroke-cat-6",
    "stroke-cat-7",
    "stroke-cat-8",
];
const SWATCH: [&str; MAX_SERIES] = [
    "bg-cat-1", "bg-cat-2", "bg-cat-3", "bg-cat-4", "bg-cat-5", "bg-cat-6", "bg-cat-7", "bg-cat-8",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChartKind {
    /// The first value of the first series, large, with the series name.
    Kpi,
    /// Bars per category, side by side when there are several series.
    Bar,
    /// Each category's series stacked into one bar.
    StackedBar,
    Line,
    /// The first series' values as slices of the whole.
    Pie,
    /// A pie with the total in its centre.
    Donut,
}
impl ChartKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Kpi => "kpi",
            Self::Bar => "bar",
            Self::StackedBar => "stacked_bar",
            Self::Line => "line",
            Self::Pie => "pie",
            Self::Donut => "donut",
        }
    }
    pub fn from_key(key: &str) -> Option<Self> {
        [
            Self::Kpi,
            Self::Bar,
            Self::StackedBar,
            Self::Line,
            Self::Pie,
            Self::Donut,
        ]
        .into_iter()
        .find(|kind| kind.key() == key)
    }
}

/// One named run of values, aligned by position with the chart's categories.
/// A missing value (`None`, or a position past the end) is a gap, not zero.
#[derive(Clone, Debug)]
pub struct Series {
    pub name: String,
    pub values: Vec<Option<f64>>,
}

/// A figure ready to render.
#[derive(Template)]
#[template(path = "chart.html")]
pub struct Chart {
    id: String,
    title: String,
    kind: &'static str,
    /// Why nothing is drawn (no data, negative pie values, or scale overflow).
    note: String,
    /// Quiet note below the title when values were windowed or grouped into Other.
    caption: String,
    /// What the SVG shows, in one sentence.
    summary: String,
    kpi: String,
    kpi_label: String,
    /// The SVG's height: taller when category labels turn.
    height: String,
    /// The SVG's width. `ChartFit` widens it to fill the card when it fits.
    width: String,
    /// Axis-layout inputs carried for `ChartFit` (`0` for KPI, pie and donut).
    category_count: usize,
    base_left: String,
    min_width: String,
    pitch: String,
    date_axis: bool,
    bar_slots: usize,
    bar_coords: String,
    /// Where the value-axis gridlines end.
    axis_x: String,
    /// Where the plot starts, and where tick labels end, on the x axis.
    left: String,
    tick_x: String,
    label_y: String,
    /// Category labels turn to fit (`rotate(-40 x y)` on each).
    turned: bool,
    ticks: Vec<Tick>,
    labels: Vec<AxisLabel>,
    rects: Vec<Mark>,
    lines: Vec<Line>,
    slices: Vec<Mark>,
    /// A donut's total.
    centre: String,
    legend: Vec<Legend>,
    headers: Vec<String>,
    rows: Vec<DataRow>,
    /// The event a bar or slice raises once [`Chart::drill`] names one.
    drill_event: &'static str,
}

struct Tick {
    y: String,
    label: String,
}
struct AxisLabel {
    cat: usize,
    chars: usize,
    hidden: bool,
    x: String,
    text: String,
    /// The label's `transform` when labels turn, else empty.
    turn: String,
    /// Set for an RFC3339 instant, so the DateTime hook can follow the top bar.
    iso: String,
    company: String,
    utc: String,
    mode: String,
    precision: String,
}
struct DataRow {
    text: String,
    iso: String,
    company: String,
    utc: String,
    mode: String,
    precision: String,
    cells: Vec<String>,
}
/// A bar (`x`, `y`, `w`, `h`) or a slice (`d`), with its colour and title.
struct Mark {
    x: String,
    y: String,
    w: String,
    h: String,
    d: String,
    class: &'static str,
    title: String,
    /// Which original series and category the mark draws; `None` for `"Other"`.
    at: Option<(usize, usize)>,
    /// What the mark raises when [`Chart::drill`] makes it a control.
    drill: String,
}
struct Line {
    /// One polyline per unbroken run of values.
    runs: Vec<LineRun>,
    class: &'static str,
    dots: Vec<Dot>,
    dot_class: &'static str,
}
struct LineRun {
    points: String,
    /// Category index and fixed y (`"0:120.4 1:95.2"`) so `ChartFit` can reflow x.
    coords: String,
}
struct Dot {
    cat: usize,
    x: String,
    y: String,
    title: String,
}
struct Legend {
    class: &'static str,
    label: String,
}

impl Chart {
    /// Makes each bar and slice a control that raises `event` with `line`
    /// set to what `pick(series, category)` answers (a value the owner holds,
    /// such as the number of the line it drew), where it answers one. The
    /// "Data" table stays the keyboard route; the marks are a pointer shortcut.
    pub fn drill(
        mut self,
        event: &'static str,
        pick: impl Fn(usize, usize) -> Option<String>,
    ) -> Self {
        self.drill_event = event;
        for mark in self.rects.iter_mut().chain(self.slices.iter_mut()) {
            mark.drill = mark.at.and_then(|(s, c)| pick(s, c)).unwrap_or_default();
        }
        self
    }
    /// Builds the figure. `id` prefixes every element id; `title` names it.
    /// Instants are written in UTC. Pass the company zone and the viewer's
    /// mode to [`Chart::with_clock`].
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        kind: ChartKind,
        categories: Vec<String>,
        series: Vec<Series>,
    ) -> Self {
        Self::with_clock(id, title, kind, categories, series, "utc", "UTC")
    }

    /// [`Chart::new`] with instants written in `zone` (an IANA name; an unknown
    /// name is UTC), as the company mode. A `YYYY-MM-DD` category keeps that
    /// calendar day.
    pub fn with_zone(
        id: impl Into<String>,
        title: impl Into<String>,
        kind: ChartKind,
        categories: Vec<String>,
        series: Vec<Series>,
        zone: &str,
    ) -> Self {
        Self::with_clock(id, title, kind, categories, series, "company", zone)
    }

    /// [`Chart::with_zone`] that follows the top-bar mode: `utc` writes UTC,
    /// and `company` or `local` writes `zone`. `local` is replaced in the
    /// browser from the company and UTC texts on each instant. A calendar
    /// day is not moved.
    pub fn with_clock(
        id: impl Into<String>,
        title: impl Into<String>,
        kind: ChartKind,
        categories: Vec<String>,
        series: Vec<Series>,
        mode: &str,
        zone: &str,
    ) -> Self {
        Self::build(
            id,
            title,
            kind,
            categories,
            series,
            Vec::new(),
            Clock { mode, zone },
        )
    }

    /// Builds a chart with owner-formatted values, indexed by series then category.
    /// Missing display values fall back to the geometry value; missing numeric
    /// values remain gaps. Supply the stored decimal scale in each display value.
    /// Instants are written in UTC. Pass a mode and zone to
    /// [`Chart::with_display_values`].
    pub fn new_with_display_values(
        id: impl Into<String>,
        title: impl Into<String>,
        kind: ChartKind,
        categories: Vec<String>,
        series: Vec<Series>,
        display_values: Vec<Vec<Option<String>>>,
    ) -> Self {
        Self::with_display_values(
            id,
            title,
            kind,
            categories,
            series,
            display_values,
            "utc",
            "UTC",
        )
    }

    /// [`Chart::new_with_display_values`] with the viewer's mode and company zone.
    pub fn with_display_values(
        id: impl Into<String>,
        title: impl Into<String>,
        kind: ChartKind,
        categories: Vec<String>,
        series: Vec<Series>,
        display_values: Vec<Vec<Option<String>>>,
        mode: &str,
        zone: &str,
    ) -> Self {
        Self::build(
            id,
            title,
            kind,
            categories,
            series,
            display_values,
            Clock { mode, zone },
        )
    }

    fn build(
        id: impl Into<String>,
        title: impl Into<String>,
        kind: ChartKind,
        categories: Vec<String>,
        series: Vec<Series>,
        display_values: Vec<Vec<Option<String>>>,
        clock: Clock<'_>,
    ) -> Self {
        let zone = TimeZone::get(clock.zone).unwrap_or(TimeZone::UTC);
        let mode = clock_mode(clock.mode);
        let precision = instant_precision(&categories);
        let read: Vec<Read> = categories
            .iter()
            .map(|text| read_category(text, &zone, mode, precision))
            .collect();
        let categories: Vec<String> = read.iter().map(|item| item.text.clone()).collect();
        let display = |si: usize, i: usize, v: f64| {
            display_values
                .get(si)
                .and_then(|s| s.get(i))
                .and_then(Option::as_ref)
                .cloned()
                .unwrap_or_else(|| format_exact(v))
        };
        let mut chart = Chart {
            id: id.into(),
            title: title.into(),
            kind: kind.key(),
            note: String::new(),
            caption: String::new(),
            summary: String::new(),
            kpi: String::new(),
            kpi_label: String::new(),
            height: num(HEIGHT),
            width: num(SSR_WIDTH),
            category_count: 0,
            base_left: String::new(),
            min_width: String::new(),
            pitch: String::new(),
            date_axis: false,
            bar_slots: 0,
            bar_coords: String::new(),
            axis_x: num(SSR_WIDTH - RIGHT),
            left: num(LEFT),
            tick_x: num(LEFT - 6.0),
            label_y: num(HEIGHT - 16.0),
            turned: false,
            ticks: Vec::new(),
            labels: Vec::new(),
            rects: Vec::new(),
            lines: Vec::new(),
            slices: Vec::new(),
            centre: String::new(),
            legend: Vec::new(),
            drill_event: "",
            headers: std::iter::once(String::new())
                .chain(series.iter().map(|s| s.name.clone()))
                .collect(),
            rows: read
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let cells = series
                        .iter()
                        .enumerate()
                        .map(|(si, s)| {
                            s.values
                                .get(i)
                                .copied()
                                .flatten()
                                .filter(|v| v.is_finite())
                                .map_or("—".into(), |v| display(si, i, v))
                        })
                        .collect();
                    let instant = item.instant.as_ref();
                    DataRow {
                        text: item.text.clone(),
                        iso: instant.map(|label| label.iso.clone()).unwrap_or_default(),
                        company: instant
                            .map(|label| label.company.clone())
                            .unwrap_or_default(),
                        utc: instant.map(|label| label.utc.clone()).unwrap_or_default(),
                        mode: instant
                            .map(|label| label.mode.to_owned())
                            .unwrap_or_default(),
                        precision: instant
                            .map(|label| label.precision.to_owned())
                            .unwrap_or_default(),
                        cells,
                    }
                })
                .collect(),
        };
        let any = series
            .iter()
            .any(|s| (0..categories.len().max(1)).any(|i| finite_value(s, i).is_some()));
        if kind == ChartKind::Kpi {
            let first = series.first();
            chart.kpi = first
                .and_then(|s| finite_value(s, 0))
                .map_or("—".into(), |v| display(0, 0, v));
            let raw_label = first.map(|s| s.name.trim()).unwrap_or_default();
            let summary_label = if raw_label.is_empty() {
                chart.title.as_str()
            } else {
                raw_label
            };
            chart.summary = format!("{summary_label}: {}", chart.kpi);
            if !raw_label.is_empty() && !raw_label.eq_ignore_ascii_case(chart.title.trim()) {
                chart.kpi_label = raw_label.to_owned();
            }
            return chart;
        }
        if !any || categories.is_empty() {
            chart.note = "No data to chart.".into();
            return chart;
        }
        match kind {
            ChartKind::Pie | ChartKind::Donut => {
                chart.pie(&categories, &series[0], kind == ChartKind::Donut, &display);
            }
            _ => {
                chart.axes(kind, &categories, &series, &read, &display);
            }
        }
        chart
    }

    /// Bars, stacked bars and lines on a value axis from zero.
    fn axes(
        &mut self,
        kind: ChartKind,
        categories: &[String],
        series: &[Series],
        read: &[Read],
        display: &impl Fn(usize, usize, f64) -> String,
    ) {
        let date_axis =
            read.iter().any(|item| !item.blank) && read.iter().all(|item| item.blank || item.date);
        let date_order: Vec<Option<DateKey>> = read.iter().map(|item| item.order).collect();
        let window = window_axes(
            kind,
            series,
            categories.len(),
            date_axis,
            &date_order,
            |n_series| category_cap(kind, n_series),
        );
        let n = window.categories.len();
        let n_series = window.series.len();
        let (mut lo, mut hi) = (0.0_f64, 0.0_f64);
        for i in 0..n {
            if kind == ChartKind::StackedBar {
                let (up, down) = (0..n_series)
                    .filter_map(|si| window.value(series, si, i))
                    .fold(
                        (0.0, 0.0),
                        |(u, d), v| {
                            if v >= 0.0 {
                                (u + v, d)
                            } else {
                                (u, d + v)
                            }
                        },
                    );
                hi = hi.max(up);
                lo = lo.min(down);
            } else {
                for si in 0..n_series {
                    if let Some(v) = window.value(series, si, i) {
                        hi = hi.max(v);
                        lo = lo.min(v);
                    }
                }
            }
        }
        // About four ticks at a round step of the real span, the axis ending
        // at the first step past the data and always including zero. A span
        // or step a float cannot hold, or too many ticks, is refused in words:
        // the table still has every value.
        let span = hi - lo;
        let step = if span == 0.0 { 1.0 } else { nice(span / 4.0) };
        let (hi, lo) = ((hi / step).ceil() * step, (lo / step).floor() * step);
        let (hi, lo) = if hi == lo { (step, 0.0) } else { (hi, lo) };
        // money-rounding: a count of axis steps, not money
        let steps = ((hi - lo) / step).round();
        if !(span.is_finite() && step.is_finite() && step > 0.0 && (hi - lo).is_finite())
            || steps > MAX_TICKS
        {
            self.note = TOO_LARGE.into();
            return;
        }
        self.legend = window
            .series
            .iter()
            .enumerate()
            .map(|(si, s)| Legend {
                class: SWATCH[si],
                label: s.name().to_owned(),
            })
            .collect();
        let scale = Scale::new(lo.abs().max(hi.abs()), step);
        let ticks: Vec<(f64, String)> = (0..=steps as u32)
            .map(|k| {
                let v = lo + step * f64::from(k);
                (v, scale.label(v))
            })
            .collect();
        let widest = ticks
            .iter()
            .map(|(_, l)| l.chars().count())
            .max()
            .unwrap_or(0);
        let base_left = LEFT.max(widest as f64 * CHAR_W + 12.0);
        let each = pitch(kind, n_series);
        let min_width = (base_left + RIGHT + n as f64 * each).min(MAX_WIDTH);
        let width = min_width.clamp(SSR_WIDTH, MAX_WIDTH);
        let cat_label = |i: usize| -> &str {
            match &window.categories[i] {
                PlottedCategory::Original(orig) => categories[*orig].as_str(),
                PlottedCategory::Other(_) => "Other",
            }
        };
        let cat_read = |i: usize| -> Option<&Read> {
            match &window.categories[i] {
                PlottedCategory::Original(orig) => read.get(*orig),
                PlottedCategory::Other(_) => None,
            }
        };
        let candidates: Vec<(usize, String, usize)> = if date_axis {
            let picks = if n <= MAX_DATE_CANDIDATES {
                (0..n).collect()
            } else {
                indexes(n, n.div_ceil(MAX_DATE_CANDIDATES))
            };
            picks
                .into_iter()
                .map(|i| {
                    let chars = cat_read(i).map(layout_chars).unwrap_or(0);
                    (i, cat_label(i).to_owned(), chars)
                })
                .collect()
        } else {
            let every = n.div_ceil(AXIS_LABELS);
            (0..n)
                .filter(|i| i.is_multiple_of(every))
                .map(|i| {
                    let text = short(cat_label(i));
                    let chars = text.chars().count();
                    (i, text, chars)
                })
                .collect()
        };
        let slots: Vec<(usize, usize)> = candidates
            .iter()
            .map(|&(cat, _, chars)| (cat, chars))
            .collect();
        let layout = layout_axis(width, n, base_left, each, date_axis, &slots);
        let left = layout.left;
        let right = layout.right;
        let plot_w = width - left - right;
        let plot_h = HEIGHT - TOP - BOTTOM;
        let y = |v: f64| TOP + (hi - v) / (hi - lo) * plot_h;
        self.category_count = n;
        self.base_left = num(base_left);
        self.min_width = num(min_width);
        self.pitch = num(each);
        self.date_axis = date_axis;
        self.left = num(left);
        self.tick_x = num(left - 6.0);
        self.width = num(width);
        self.axis_x = num(width - right);
        self.height = num(layout.height);
        self.label_y = num(layout.label_y);
        self.turned = layout.turned;
        self.ticks = ticks
            .into_iter()
            .map(|(v, label)| Tick {
                y: num(y(v)),
                label,
            })
            .collect();
        let band = plot_w / n as f64;
        self.labels = candidates
            .into_iter()
            .zip(layout.labels)
            .map(|((i, text, chars), (x, hidden))| {
                let x = num(x);
                let turn = if self.turned {
                    format!("rotate(-{TURN} {x} {})", self.label_y)
                } else {
                    String::new()
                };
                // A mixed axis is shortened with `short`. The hook would
                // replace that with the full instant as soon as it mounts.
                let instant = if date_axis {
                    cat_read(i).and_then(|item| item.instant.as_ref())
                } else {
                    None
                };
                AxisLabel {
                    cat: i,
                    chars,
                    hidden,
                    x,
                    text,
                    turn,
                    iso: instant.map(|label| label.iso.clone()).unwrap_or_default(),
                    company: instant
                        .map(|label| label.company.clone())
                        .unwrap_or_default(),
                    utc: instant.map(|label| label.utc.clone()).unwrap_or_default(),
                    mode: instant
                        .map(|label| label.mode.to_owned())
                        .unwrap_or_default(),
                    precision: instant
                        .map(|label| label.precision.to_owned())
                        .unwrap_or_default(),
                }
            })
            .collect();
        let title = |si: usize, i: usize, v: f64| {
            let shown = match window.origin(si, i) {
                Some((orig_si, orig_ci)) => display(orig_si, orig_ci, v),
                None => format_number(v),
            };
            let category = cat_label(i);
            if n_series == 1 {
                format!("{category}: {shown}")
            } else {
                format!("{category} · {}: {shown}", window.series[si].name())
            }
        };
        match kind {
            ChartKind::Line => {
                for si in 0..n_series {
                    let mut runs = Vec::new();
                    let mut run_points = Vec::new();
                    let mut run_coords = Vec::new();
                    let mut dots = Vec::new();
                    for i in 0..n {
                        let x = left + (i as f64 + 0.5) * band;
                        match window.value(series, si, i) {
                            Some(v) => {
                                let py = num(y(v));
                                run_points.push(format!("{},{}", num(x), py));
                                run_coords.push(format!("{i}:{py}"));
                                dots.push(Dot {
                                    cat: i,
                                    x: num(x),
                                    y: py,
                                    title: title(si, i, v),
                                });
                            }
                            None if !run_points.is_empty() => runs.push(LineRun {
                                points: std::mem::take(&mut run_points).join(" "),
                                coords: std::mem::take(&mut run_coords).join(" "),
                            }),
                            None => {}
                        }
                    }
                    if !run_points.is_empty() {
                        runs.push(LineRun {
                            points: run_points.join(" "),
                            coords: run_coords.join(" "),
                        });
                    }
                    self.lines.push(Line {
                        runs,
                        class: STROKE[si],
                        dots,
                        dot_class: FILL[si],
                    });
                }
                self.summary = format!("Line chart of {} over {n} values.", names(&window.series));
            }
            ChartKind::StackedBar => {
                let w = band * 0.7;
                let mut coords = Vec::new();
                for i in 0..n {
                    let (mut up, mut down) = (0.0, 0.0);
                    for (si, &fill) in FILL.iter().enumerate().take(n_series) {
                        let Some(v) = window.value(series, si, i) else {
                            continue;
                        };
                        let (from, to) = if v >= 0.0 {
                            (up, up + v)
                        } else {
                            (down + v, down)
                        };
                        if v >= 0.0 {
                            up += v
                        } else {
                            down += v
                        }
                        self.rects.push(bar(
                            left + i as f64 * band + (band - w) / 2.0,
                            w,
                            y(to),
                            y(from),
                            fill,
                            title(si, i, v),
                            window.origin(si, i),
                        ));
                        coords.push(format!("{i}:0"));
                    }
                }
                self.bar_slots = 1;
                self.bar_coords = coords.join(" ");
                self.summary = format!(
                    "Stacked bar chart of {} across {n} values.",
                    names(&window.series)
                );
            }
            _ => {
                let inner = band * 0.7;
                let w = inner / n_series as f64;
                let mut coords = Vec::new();
                for i in 0..n {
                    for (si, &fill) in FILL.iter().enumerate().take(n_series) {
                        let Some(v) = window.value(series, si, i) else {
                            continue;
                        };
                        let x = left + i as f64 * band + (band - inner) / 2.0 + si as f64 * w;
                        self.rects.push(bar(
                            x,
                            w,
                            y(v.max(0.0)),
                            y(v.min(0.0)),
                            fill,
                            title(si, i, v),
                            window.origin(si, i),
                        ));
                        coords.push(format!("{i}:{si}"));
                    }
                }
                self.bar_slots = n_series;
                self.bar_coords = coords.join(" ");
                self.summary = format!("Bar chart of {} across {n} values.", names(&window.series));
            }
        }
        self.caption = window.caption;
    }

    /// Slices of the first series' positive values, clockwise from the top.
    fn pie(
        &mut self,
        categories: &[String],
        series: &Series,
        donut: bool,
        display: &impl Fn(usize, usize, f64) -> String,
    ) {
        let parts: Vec<(usize, f64)> = (0..categories.len())
            .filter_map(|i| finite_value(series, i).map(|v| (i, v)))
            .collect();
        if parts.iter().any(|(_, v)| *v < 0.0) {
            self.note = "A pie cannot show negative values. The data is below.".into();
            return;
        }
        let parts: Vec<(usize, f64)> = parts.into_iter().filter(|(_, v)| *v > 0.0).collect();
        let total: f64 = parts.iter().map(|(_, v)| v).sum();
        if !total.is_finite() {
            self.note = TOO_LARGE.into();
            return;
        }
        if parts.is_empty() || total <= 0.0 {
            self.note = "No data to chart.".into();
            return;
        }
        let window = window_pie(parts, categories, display);
        self.width = num(HEIGHT);
        let (cx, cy, r) = (HEIGHT / 2.0, HEIGHT / 2.0, 100.0);
        let inner = if donut { r * 0.6 } else { 0.0 };
        let mut start = -std::f64::consts::FRAC_PI_2;
        for (slot, slice) in window.slices.iter().enumerate() {
            let sweep = slice.value / total * std::f64::consts::TAU;
            let percent = slice.value / total * 100.0;
            self.slices.push(Mark {
                x: String::new(),
                y: String::new(),
                w: String::new(),
                h: String::new(),
                d: arc(cx, cy, r, inner, start, start + sweep),
                class: FILL[slot],
                title: format!("{}: {} ({:.1}%)", slice.label, slice.display, percent),
                at: slice.at,
                drill: String::new(),
            });
            self.legend.push(Legend {
                class: SWATCH[slot],
                label: slice.label.clone(),
            });
            start += sweep;
        }
        if donut {
            self.centre = format_number(total);
        }
        self.summary = format!(
            "{} chart of {} in {} parts, totalling {}.",
            if donut { "Donut" } else { "Pie" },
            series.name,
            window.slices.len(),
            format_number(total)
        );
        self.caption = window.caption;
    }
}

fn bar(
    x: f64,
    w: f64,
    top: f64,
    bottom: f64,
    class: &'static str,
    title: String,
    at: Option<(usize, usize)>,
) -> Mark {
    Mark {
        x: num(x),
        y: num(top),
        w: num(w.max(0.5)),
        h: num((bottom - top).max(0.0)),
        d: String::new(),
        class,
        title,
        at,
        drill: String::new(),
    }
}

/// The path of one slice (or ring segment when `inner` is above zero). A
/// whole circle is drawn as two halves, since one arc cannot close on itself.
fn arc(cx: f64, cy: f64, r: f64, inner: f64, from: f64, to: f64) -> String {
    let point = |radius: f64, angle: f64| (cx + radius * angle.cos(), cy + radius * angle.sin());
    if to - from >= std::f64::consts::TAU - 1e-9 {
        let mid = from + std::f64::consts::PI;
        return format!(
            "{} {}",
            arc(cx, cy, r, inner, from, mid),
            arc(cx, cy, r, inner, mid, to)
        );
    }
    let large = if to - from > std::f64::consts::PI {
        1
    } else {
        0
    };
    let (x0, y0) = point(r, from);
    let (x1, y1) = point(r, to);
    if inner <= 0.0 {
        return format!(
            "M{} {} L{} {} A{} {} 0 {large} 1 {} {} Z",
            num(cx),
            num(cy),
            num(x0),
            num(y0),
            num(r),
            num(r),
            num(x1),
            num(y1)
        );
    }
    let (ix1, iy1) = point(inner, to);
    let (ix0, iy0) = point(inner, from);
    format!(
        "M{} {} A{} {} 0 {large} 1 {} {} L{} {} A{} {} 0 {large} 0 {} {} Z",
        num(x0),
        num(y0),
        num(r),
        num(r),
        num(x1),
        num(y1),
        num(ix1),
        num(iy1),
        num(inner),
        num(inner),
        num(ix0),
        num(iy0)
    )
}

/// The smallest of 1, 2, 2.5 or 5 times a power of ten at or above `value`:
/// a tick step that reads as a round number.
fn nice(value: f64) -> f64 {
    let power = 10f64.powf(value.log10().floor());
    let step = value / power;
    let nice = [1.0, 2.0, 2.5, 5.0, 10.0]
        .into_iter()
        .find(|nice| step <= *nice)
        .unwrap_or(10.0);
    nice * power
}

fn names(series: &[PlottedSeries<'_>]) -> String {
    series
        .iter()
        .map(PlottedSeries::name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// How wide one category must be so its mark stays pointable.
fn pitch(kind: ChartKind, series: usize) -> f64 {
    match kind {
        ChartKind::Line => MIN_LINE,
        ChartKind::Bar => MIN_BAND * series.max(1) as f64,
        _ => MIN_BAND,
    }
}

/// Categories this kind can draw before the figure would pass [`MAX_WIDTH`].
fn category_cap(kind: ChartKind, series: usize) -> usize {
    ((MAX_WIDTH - LEFT - RIGHT) / pitch(kind, series)).floor() as usize
}

/// The viewer's top-bar mode and the company zone an instant is written in.
struct Clock<'a> {
    mode: &'a str,
    zone: &'a str,
}

/// One category after it has been read.
struct Read {
    text: String,
    instant: Option<InstantLabel>,
    /// A calendar day, a week, a month-year or an instant.
    date: bool,
    /// Sortable chronological key when `date` is true.
    order: Option<DateKey>,
    /// An empty bucket or `(none)`, ignored when deciding the axis is dates.
    blank: bool,
}

/// An RFC3339 instant, with both texts the DateTime hook copies.
struct InstantLabel {
    iso: String,
    company: String,
    utc: String,
    text: String,
    precision: &'static str,
    mode: &'static str,
}

/// Characters the axis reserves. An instant also reserves the Local text
/// the browser writes (`GMT+13:45` is the longest short zone name), because
/// the top bar can switch after the figure is drawn.
fn layout_chars(item: &Read) -> usize {
    let shown = item.text.chars().count();
    let Some(label) = item.instant.as_ref() else {
        return shown;
    };
    let zone_len = label
        .company
        .rsplit_once(' ')
        .map(|(_, zone)| zone.chars().count())
        .unwrap_or(0);
    let stem = label.company.chars().count().saturating_sub(zone_len);
    let local = stem + LOCAL_ZONE_CHARS;
    shown
        .max(label.company.chars().count())
        .max(label.utc.chars().count())
        .max(local)
}

/// `company`, `local` or `utc`. Anything else is the company mode.
fn clock_mode(mode: &str) -> &'static str {
    match mode {
        "utc" => "utc",
        "local" => "local",
        _ => "company",
    }
}

/// `second` when any instant has a non-zero second, so two times in one minute stay distinct.
fn instant_precision(categories: &[String]) -> &'static str {
    let seconds = categories.iter().any(|text| {
        text.parse::<Timestamp>().ok().is_some_and(|instant| {
            let zoned = instant.to_zoned(TimeZone::UTC);
            zoned.second() != 0 || zoned.subsec_nanosecond() != 0
        })
    });
    if seconds {
        "second"
    } else {
        "minute"
    }
}

fn is_blank(text: &str) -> bool {
    let text = text.trim();
    text.is_empty() || text == "(none)"
}

/// `Sep 2025`: a month word and a year, returning `(year, month)` for ordering.
fn parse_month_year(text: &str) -> Option<(i16, i8)> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (month, year) = text.split_once(' ')?;
    if year.len() != 4 || !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let month_idx = MONTHS.iter().position(|&m| m == month)?;
    let year_num: i16 = year.parse().ok()?;
    Some((year_num, (month_idx + 1) as i8))
}

/// `YYYY-MM-DD` as `6 Nov 2026`. The day is the calendar day, not a zone shift.
fn date_text(day: Date) -> String {
    day.strftime("%-d %b %Y").to_string()
}

fn calendar_date(text: &str) -> Option<Date> {
    if text.len() != 10 {
        return None;
    }
    text.parse().ok()
}

fn read_category(text: &str, zone: &TimeZone, mode: &'static str, precision: &'static str) -> Read {
    if is_blank(text) {
        return Read {
            text: text.trim().to_owned(),
            instant: None,
            date: false,
            order: None,
            blank: true,
        };
    }
    if let Some(rest) = text.strip_prefix("Week of ") {
        if let Some(day) = calendar_date(rest) {
            return Read {
                text: format!("Week of {}", date_text(day)),
                instant: None,
                date: true,
                order: Some((day.year(), day.month(), day.day(), 0, 0)),
                blank: false,
            };
        }
    }
    if let Some(day) = calendar_date(text) {
        return Read {
            text: date_text(day),
            instant: None,
            date: true,
            order: Some((day.year(), day.month(), day.day(), 0, 0)),
            blank: false,
        };
    }
    if let Some((year, month)) = parse_month_year(text) {
        return Read {
            text: text.to_owned(),
            instant: None,
            date: true,
            order: Some((year, month, 1, 0, 0)),
            blank: false,
        };
    }
    if let Ok(instant) = text.parse::<Timestamp>() {
        let label = instant_label(instant, zone, mode, precision);
        let text = label.text.clone();
        let utc = instant.to_zoned(TimeZone::UTC);
        let secs =
            i32::from(utc.hour()) * 3600 + i32::from(utc.minute()) * 60 + i32::from(utc.second());
        return Read {
            text,
            instant: Some(label),
            date: true,
            order: Some((
                utc.year(),
                utc.month(),
                utc.day(),
                secs,
                utc.subsec_nanosecond(),
            )),
            blank: false,
        };
    }
    Read {
        text: text.to_owned(),
        instant: None,
        date: false,
        order: None,
        blank: false,
    }
}

fn instant_label(
    instant: Timestamp,
    zone: &TimeZone,
    mode: &'static str,
    precision: &'static str,
) -> InstantLabel {
    let pattern = if precision == "second" {
        "%-d %b %Y, %H:%M:%S"
    } else {
        "%-d %b %Y, %H:%M"
    };
    let utc = format!("{} UTC", instant.strftime(pattern));
    let zoned = instant.to_zoned(zone.clone());
    let company = format!("{} {}", zoned.strftime(pattern), zoned.strftime("%Z"));
    let text = if mode == "utc" {
        utc.clone()
    } else {
        company.clone()
    };
    InstantLabel {
        iso: instant.to_string(),
        company,
        utc,
        text,
        precision,
        mode,
    }
}

/// An axis label, shortened; the full text is in the table and each title.
fn short(text: &str) -> String {
    if text.chars().count() <= LABEL_CHARS {
        return text.to_owned();
    }
    let mut short: String = text.chars().take(LABEL_CHARS - 1).collect();
    short.push('…');
    short
}

/// An SVG coordinate: one decimal, so markup stays small and stable.
fn num(value: f64) -> String {
    // money-rounding: a chart coordinate, not money
    format!("{:.1}", (value * 10.0).round() / 10.0)
}

/// The points of a sparkline polyline for a series, in a 60 by 16 box, for
/// two values or more: the trend lens's small line (`flex_table` cells).
pub fn sparkline(series: &[f64]) -> Option<String> {
    if series.len() < 2 {
        return None;
    }
    let (lo, hi) = series
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), value| {
            (lo.min(*value), hi.max(*value))
        });
    let span = if hi == lo { 1.0 } else { hi - lo };
    let step = 60.0 / (series.len() - 1) as f64;
    // One decimal, always written.
    // money-rounding: a chart coordinate, not money
    let one = |value: f64| format!("{:.1}", (value * 10.0).round() / 10.0);
    Some(
        series
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let x = one(index as f64 * step);
                let y = one(15.0 - (value - lo) / span * 14.0);
                format!("{x},{y}")
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}
