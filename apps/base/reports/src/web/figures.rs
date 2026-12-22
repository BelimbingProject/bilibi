//! Amounts and averages of a report, written once for the page and the file.

use super::result::cell;
use bilibi_locale::{money_in_full, round_money, UNIT_PRICE_PLACES};
use rust_decimal::Decimal;
use serde_json::Value;

/// An amount or an average, exactly as projected, with the places it shows at
/// least. A decimal column does not say whose currency it is in, so it keeps
/// every digit it holds (KWD 1.005) and shows two or more; an average stops at
/// the places of a unit price. Counts and other values are not figures.
fn figure_of(value: &Value, ty: &str, agg: Option<&str>) -> Option<(Decimal, u32)> {
    let exact = bilibi_grid::lens::exact(value)?;
    match (agg, ty) {
        (Some("count" | "count_distinct"), _) => None,
        (Some("avg"), _) => Some((
            round_money(exact, UNIT_PRICE_PLACES).normalize(),
            if ty == "integer" { 0 } else { 2 },
        )),
        (_, "decimal") => Some((exact, 2)),
        _ => None,
    }
}
/// A value as a file holds it: a figure in plain digits, so a spreadsheet
/// reads it as a number, anything else as its [`cell`].
pub(crate) fn plain(value: &Value, ty: &str, agg: Option<&str>) -> String {
    match figure_of(value, ty, agg) {
        Some((figure, places)) => {
            round_money(figure, figure.normalize().scale().max(places)).to_string()
        }
        None => cell(value),
    }
}
/// The same value as the page shows it, with thousands groups.
pub(super) fn shown(value: &Value, ty: &str, agg: Option<&str>) -> String {
    match figure_of(value, ty, agg) {
        Some((figure, places)) => money_in_full(figure, places),
        None => cell(value),
    }
}
