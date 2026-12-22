//! Fitting over-cap chart inputs onto the figure while the Data fold keeps
//! every exact row and series.
//!
//! - A date axis past its category cap windows to the latest `cap` periods
//!   (respecting ascending or descending input order).
//! - Non-date categories past their cap keep the `cap - 1` largest by total
//!   magnitude and sum the rest into `"Other"`.
//! - A pie or donut past [`MAX_SLICES`] keeps the `MAX_SLICES - 1` largest
//!   slices and sums the rest into `"Other"`.
//! - More than [`MAX_SERIES`] series on an axis chart keeps the
//!   `MAX_SERIES - 1` largest series and sums the rest into `"Other"`.
use crate::chart::{ChartKind, Series, MAX_SERIES, MAX_SLICES};

/// Sortable chronological key for a parsed date category:
/// `(year, month, day, seconds_in_day, subsec_nanos)`.
pub(crate) type DateKey = (i16, i8, i8, i32, i32);

/// One series selected for plotting: either an original series or the summed
/// `"Other"` tail of remaining series.
pub(crate) enum PlottedSeries<'a> {
    Original { index: usize, series: &'a Series },
    Other { indices: Vec<usize> },
}

impl PlottedSeries<'_> {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Original { series, .. } => &series.name,
            Self::Other { .. } => "Other",
        }
    }

    pub(crate) fn original_index(&self) -> Option<usize> {
        match self {
            Self::Original { index, .. } => Some(*index),
            Self::Other { .. } => None,
        }
    }
}

/// One category slot selected for plotting: either an original category or the
/// summed `"Other"` tail of smallest non-date categories.
pub(crate) enum PlottedCategory {
    Original(usize),
    Other(Vec<usize>),
}

/// Axis series and categories ready to plot, plus an optional caption when
/// values were windowed or grouped into `"Other"`.
pub(crate) struct AxisWindow<'a> {
    pub(crate) series: Vec<PlottedSeries<'a>>,
    pub(crate) categories: Vec<PlottedCategory>,
    pub(crate) caption: String,
}

impl AxisWindow<'_> {
    /// Finite value at plotted slot `(si, ci)` across the underlying series.
    pub(crate) fn value(&self, all_series: &[Series], si: usize, ci: usize) -> Option<f64> {
        match (&self.series[si], &self.categories[ci]) {
            (PlottedSeries::Original { series, .. }, PlottedCategory::Original(orig_ci)) => {
                finite_value(series, *orig_ci)
            }
            (PlottedSeries::Original { series, .. }, PlottedCategory::Other(orig_cis)) => {
                sum_values(orig_cis.iter().filter_map(|&i| finite_value(series, i)))
            }
            (PlottedSeries::Other { indices }, PlottedCategory::Original(orig_ci)) => sum_values(
                indices
                    .iter()
                    .filter_map(|&orig_si| finite_value(&all_series[orig_si], *orig_ci)),
            ),
            (PlottedSeries::Other { indices }, PlottedCategory::Other(orig_cis)) => {
                sum_values(indices.iter().flat_map(|&orig_si| {
                    orig_cis
                        .iter()
                        .filter_map(move |&orig_ci| finite_value(&all_series[orig_si], orig_ci))
                }))
            }
        }
    }

    /// Original `(series_index, category_index)` when this cell comes from a
    /// single un-aggregated input value; `None` when either axis is `"Other"`.
    pub(crate) fn origin(&self, si: usize, ci: usize) -> Option<(usize, usize)> {
        let orig_si = self.series[si].original_index()?;
        match self.categories[ci] {
            PlottedCategory::Original(orig_ci) => Some((orig_si, orig_ci)),
            PlottedCategory::Other(_) => None,
        }
    }
}

/// Finite value of `series` at category index `i`, if present.
pub(crate) fn finite_value(series: &Series, i: usize) -> Option<f64> {
    series
        .values
        .get(i)
        .copied()
        .flatten()
        .filter(|v| v.is_finite())
}

/// Sum values in an `"Other"` bucket. Returns `None` when the bucket has no
/// values, and `Some(f64::INFINITY)` if summation overflows so the axis scale
/// check refuses it cleanly rather than silently dropping the bucket.
fn sum_values(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut any = false;
    let mut sum = 0.0;
    for v in values {
        any = true;
        sum += v;
    }
    any.then_some(if sum.is_finite() { sum } else { f64::INFINITY })
}

fn count_text(n: usize) -> String {
    grouped(false, &n.to_string())
}

/// Selects at most [`MAX_SERIES`] series and at most `cap` categories for an
/// axis chart, windowing dates to the latest `cap` periods or grouping the
/// smallest non-date categories (and extra series) into `"Other"`.
pub(crate) fn window_axes<'a>(
    kind: ChartKind,
    series: &'a [Series],
    categories_len: usize,
    date_axis: bool,
    date_order: &[Option<DateKey>],
    cap_for: impl Fn(usize) -> usize,
) -> AxisWindow<'a> {
    let total_series = series.len();
    let (plotted_series, series_grouped) = if total_series <= MAX_SERIES {
        (
            series
                .iter()
                .enumerate()
                .map(|(index, series)| PlottedSeries::Original { index, series })
                .collect(),
            false,
        )
    } else {
        let mut ranked: Vec<(usize, bool, f64)> = series
            .iter()
            .enumerate()
            .map(|(si, s)| {
                let mut any = false;
                let mut mag = 0.0;
                for i in 0..categories_len {
                    if let Some(v) = finite_value(s, i) {
                        any = true;
                        mag += v.abs();
                    }
                }
                (si, any, mag)
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        let top = MAX_SERIES - 1;
        let mut kept: Vec<PlottedSeries<'a>> = ranked[..top]
            .iter()
            .map(|&(index, _, _)| PlottedSeries::Original {
                index,
                series: &series[index],
            })
            .collect();
        let rest: Vec<usize> = ranked[top..].iter().map(|&(index, _, _)| index).collect();
        kept.push(PlottedSeries::Other { indices: rest });
        (kept, true)
    };

    let cap = cap_for(plotted_series.len()).max(1);
    let (categories, cats_trimmed) = if categories_len <= cap {
        (
            (0..categories_len).map(PlottedCategory::Original).collect(),
            false,
        )
    } else if date_axis {
        let first = date_order.iter().copied().flatten().next();
        let last = date_order.iter().rev().copied().flatten().next();
        let descending = first.zip(last).is_some_and(|(a, b)| a > b);
        let range = if descending {
            0..cap
        } else {
            (categories_len - cap)..categories_len
        };
        (range.map(PlottedCategory::Original).collect(), true)
    } else {
        let mut ranked: Vec<(usize, bool, f64)> = (0..categories_len)
            .map(|ci| {
                let mut any = false;
                let mut mag = 0.0;
                for s_entry in &plotted_series {
                    let val = match s_entry {
                        PlottedSeries::Original { series, .. } => finite_value(series, ci),
                        PlottedSeries::Other { indices } => sum_values(
                            indices
                                .iter()
                                .filter_map(|&si| finite_value(&series[si], ci)),
                        ),
                    };
                    if let Some(v) = val {
                        any = true;
                        mag += v.abs();
                    }
                }
                (ci, any, mag)
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        let top = cap.saturating_sub(1);
        let mut top_indices: Vec<usize> = ranked[..top].iter().map(|&(ci, _, _)| ci).collect();
        if kind == ChartKind::Line {
            top_indices.sort_unstable();
        }
        let rest: Vec<usize> = ranked[top..].iter().map(|&(ci, _, _)| ci).collect();
        let mut kept: Vec<PlottedCategory> = top_indices
            .into_iter()
            .map(PlottedCategory::Original)
            .collect();
        if !rest.is_empty() {
            kept.push(PlottedCategory::Other(rest));
        }
        (kept, true)
    };

    let caption = axes_caption(
        series_grouped,
        total_series,
        cats_trimmed,
        date_axis,
        cap,
        categories_len,
    );

    AxisWindow {
        series: plotted_series,
        categories,
        caption,
    }
}

fn axes_caption(
    series_grouped: bool,
    total_series: usize,
    cats_trimmed: bool,
    date_axis: bool,
    cap: usize,
    total_cats: usize,
) -> String {
    let top_s = MAX_SERIES - 1;
    let top_c = cap.saturating_sub(1);
    let ts = count_text(total_series);
    let tc = count_text(total_cats);
    let cap_text = count_text(cap);
    let top_c_text = count_text(top_c);
    match (series_grouped, cats_trimmed) {
        (false, false) => String::new(),
        (true, false) => format!(
            "Showing the top {top_s} of {ts} series plus Other, with all {ts} in Data below."
        ),
        (false, true) if date_axis => {
            format!("Showing the latest {cap_text} of {tc} periods, with all {tc} in Data below.")
        }
        (false, true) => {
            format!("Showing the top {top_c_text} of {tc} plus Other, with all {tc} in Data below.")
        }
        (true, true) if date_axis => format!(
            "Showing top {top_s} of {ts} series plus Other and latest {cap_text} of {tc} periods, with all data in Data below."
        ),
        (true, true) => format!(
            "Showing top {top_s} of {ts} series and top {top_c_text} of {tc} groups plus Other, with all data in Data below."
        ),
    }
}

/// One slice ready to draw on a pie or donut chart.
pub(crate) struct PieSlice {
    pub(crate) label: String,
    pub(crate) value: f64,
    pub(crate) display: String,
    pub(crate) at: Option<(usize, usize)>,
}

/// Slices ready to draw, plus an optional caption when small slices were
/// combined into `"Other"`.
pub(crate) struct PieWindow {
    pub(crate) slices: Vec<PieSlice>,
    pub(crate) caption: String,
}

/// Keeps all slices up to [`MAX_SLICES`], or keeps the largest `MAX_SLICES - 1`
/// slices and combines the remainder into `"Other"`.
pub(crate) fn window_pie(
    mut parts: Vec<(usize, f64)>,
    categories: &[String],
    display: &impl Fn(usize, usize, f64) -> String,
) -> PieWindow {
    if parts.len() <= MAX_SLICES {
        let slices = parts
            .into_iter()
            .map(|(i, v)| PieSlice {
                label: categories[i].clone(),
                value: v,
                display: display(0, i, v),
                at: Some((0, i)),
            })
            .collect();
        return PieWindow {
            slices,
            caption: String::new(),
        };
    }
    let total_parts = parts.len();
    let top = MAX_SLICES - 1;
    parts.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut slices: Vec<PieSlice> = parts[..top]
        .iter()
        .map(|&(i, v)| PieSlice {
            label: categories[i].clone(),
            value: v,
            display: display(0, i, v),
            at: Some((0, i)),
        })
        .collect();
    let other: f64 = parts[top..].iter().map(|(_, v)| *v).sum();
    slices.push(PieSlice {
        label: "Other".into(),
        value: other,
        display: format_number(other),
        at: None,
    });
    let total_text = count_text(total_parts);
    PieWindow {
        slices,
        caption: format!(
            "Showing the top {top} of {total_text} plus Other, with all {total_text} in Data below."
        ),
    }
}

/// How a value axis writes its ticks: in thousands, millions, billions or
/// trillions when the axis reaches that far, with just the decimals its step
/// needs, so `0.0001` steps and trillion-scale axes both read in a few
/// characters. Past a quadrillion, or below a millionth, in scientific form.
pub(crate) struct Scale {
    unit: f64,
    suffix: &'static str,
    decimals: usize,
    scientific: bool,
    /// A tick this close to zero is zero (float error from adding steps).
    zero: f64,
}

impl Scale {
    pub(crate) fn new(reach: f64, step: f64) -> Self {
        let (unit, suffix) = [(1e12, "T"), (1e9, "B"), (1e6, "M"), (1e4, "K")]
            .into_iter()
            .find(|(unit, _)| reach >= *unit)
            .map_or((1.0, ""), |(unit, suffix)| (unit, suffix));
        let unit = if suffix == "K" { 1e3 } else { unit };
        let scaled = step / unit;
        let decimals = (0..=6)
            .find(|d| {
                let s = scaled * 10f64.powi(*d as i32);
                (s - s.round()).abs() < 1e-6 * s.abs().max(1.0)
            })
            .unwrap_or(6);
        Scale {
            unit,
            suffix,
            decimals,
            scientific: reach >= 1e15 || step < 1e-6,
            zero: step * 1e-9,
        }
    }

    pub(crate) fn label(&self, value: f64) -> String {
        if value.abs() <= self.zero {
            return "0".into();
        }
        if self.scientific {
            return format!("{value:.1e}");
        }
        let text = format!("{:.*}", self.decimals, (value / self.unit).abs());
        format!("{}{}", grouped(value < 0.0, &text), self.suffix)
    }
}

/// A value as the table, a mark's title and a KPI give it: exact (the
/// shortest text that reads back as the same float), thousands grouped, so
/// `0.004` and `1,234.567` keep every digit. Scientific past a quadrillion
/// or below a millionth.
pub(crate) fn format_exact(value: f64) -> String {
    if !value.is_finite() {
        return "—".into();
    }
    let abs = value.abs();
    if abs != 0.0 && !(1e-6..1e15).contains(&abs) {
        return format!("{value:e}");
    }
    grouped(value < 0.0, &abs.to_string())
}

/// Plain digits with thousands grouped by commas, and a minus only where a
/// digit other than zero is shown (`-0.00` is `0.00`).
fn grouped(negative: bool, text: &str) -> String {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    let mut out = String::new();
    if negative && text.bytes().any(|b| b.is_ascii_digit() && b != b'0') {
        out.push('-');
    }
    for (i, digit) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    out
}

/// Round away floating-point summation noise while retaining small totals.
pub(crate) fn format_number(value: f64) -> String {
    let rounded = format!("{value:.14e}").parse::<f64>().unwrap_or(value);
    format_exact(rounded)
}
