//! Money as pages, documents and exports for people show it, and the one
//! rounding of a money amount (ADR 48).
use rust_decimal::{Decimal, RoundingStrategy};

/// The most decimal places a unit price or unit cost keeps, in any currency.
pub const UNIT_PRICE_PLACES: u32 = 4;

/// Round an amount half away from zero to exactly `places` decimals.
///
/// The only rounding of money in Bilibi: 0.125 is 0.13 and -0.125 is -0.13.
/// Take `places` from the currency or the company's book. A module that may
/// depend on Core rounds a line, a tax or a split with
/// `bilibi_currency::Places`, which is built on this.
///
/// Shared helper: `let share = bilibi_locale::round_money(amount, currency.minor_units);`
pub fn round_money(amount: Decimal, places: u32) -> Decimal {
    let mut fixed = amount.round_dp_with_strategy(places, RoundingStrategy::MidpointAwayFromZero);
    fixed.rescale(places);
    if fixed.is_zero() {
        // A tiny negative rounds to 0.00, never -0.00.
        fixed.set_sign_positive(true);
    }
    fixed
}

/// Show an amount with exactly `places` decimals and comma thousands groups.
///
/// Rounds half away from zero, so `-1234.565` with 2 places shows `-1,234.57`.
///
/// Shared helper: `let shown = bilibi_locale::money(total, currency.minor_units);`
pub fn money(amount: Decimal, places: u32) -> String {
    grouped_decimal(&round_money(amount, places).to_string())
}

/// Show a quantity with every digit it holds and comma thousands groups.
///
/// Trailing zeros are dropped: `1250.5000` shows `1,250.5`.
///
/// Shared helper: `let shown = bilibi_locale::quantity(line.quantity);`
pub fn quantity(amount: Decimal) -> String {
    money_in_full(amount, 0)
}

/// Add comma thousands groups to a plain decimal text, digit for digit.
///
/// Nothing is rounded or dropped, so it also shows a figure longer than a
/// `Decimal` holds, such as a summed quantity. Text whose whole part is not
/// digits comes back trimmed and otherwise as it is.
///
/// Shared helper: `let shown = bilibi_locale::grouped_decimal(&summed_text);`
pub fn grouped_decimal(raw: &str) -> String {
    let text = raw.trim();
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let sign = &text[..text.len() - digits.len()];
    let (whole, fraction) = digits.split_at(digits.find('.').unwrap_or(digits.len()));
    if !whole.bytes().all(|b| b.is_ascii_digit()) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + whole.len() / 3);
    out.push_str(sign);
    for (i, digit) in whole.char_indices() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out.push_str(fraction);
    out
}

/// Take the thousands commas out of a typed figure, refusing any other comma.
///
/// `"1,250.00"` is `"1250.00"`.
///
/// `None` when a comma is anything but a thousands separator (`"1,25"`,
/// `"12,3456"`, `"1.5,000"`): a decimal comma is refused, never read as a
/// larger number. Text without a comma comes back trimmed and unchecked, so
/// parse the answer as a number.
///
/// Shared helper: `let plain = bilibi_locale::ungrouped(typed).ok_or(refusal)?;`
pub fn ungrouped(text: &str) -> Option<String> {
    let text = text.trim();
    if !text.contains(',') {
        return Some(text.to_owned());
    }
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let sign = &text[..text.len() - digits.len()];
    let (whole, rest) = digits.split_at(digits.find('.').unwrap_or(digits.len()));
    let mut groups = whole.split(',');
    let first = groups.next()?;
    let numeric = |group: &str| group.bytes().all(|b| b.is_ascii_digit());
    if first.is_empty() || first.len() > 3 || !numeric(first) || rest.contains(',') {
        return None;
    }
    let mut plain = format!("{sign}{first}");
    for group in groups {
        if group.len() != 3 || !numeric(group) {
            return None;
        }
        plain.push_str(group);
    }
    plain.push_str(rest);
    Some(plain)
}

/// Show a unit price or unit cost with at least `places` decimals and up to 4.
///
/// With 2 places, `47.6` shows `47.60` and `0.0125` shows `0.0125`.
///
/// Shared helper: `let shown = bilibi_locale::unit_price(price, currency.minor_units);`
pub fn unit_price(price: Decimal, places: u32) -> String {
    let kept = round_money(price, places.max(UNIT_PRICE_PLACES));
    money_in_full(kept, places)
}

/// Show an amount with every digit it holds, and at least `places` decimals.
///
/// For a figure that is already settled, such as one on an issued document:
/// it is never rounded again.
///
/// Shared helper: `let shown = bilibi_locale::money_in_full(stored, currency.minor_units);`
pub fn money_in_full(amount: Decimal, places: u32) -> String {
    money(amount, amount.normalize().scale().max(places))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amount(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn half_a_unit_rounds_away_from_zero() {
        for (exact, places, rounded) in [
            ("0.125", 2, "0.13"),
            ("-0.125", 2, "-0.13"),
            ("0.135", 2, "0.14"),
            ("0.1249", 2, "0.12"),
            ("2.5", 0, "3"),
            ("1.0005", 3, "1.001"),
            ("7", 2, "7.00"),
            ("-0.001", 2, "0.00"),
        ] {
            assert_eq!(round_money(amount(exact), places).to_string(), rounded);
        }
    }

    #[test]
    fn shown_money_keeps_its_places_and_groups() {
        assert_eq!(money(amount("-1234.565"), 2), "-1,234.57");
        assert_eq!(money(amount("999999.995"), 2), "1,000,000.00");
        assert_eq!(money(amount("1234.5"), 0), "1,235");
        assert_eq!(unit_price(amount("47.6"), 2), "47.60");
        assert_eq!(unit_price(amount("0.0125"), 2), "0.0125");
        // An issued figure is shown in full, never rounded again.
        assert_eq!(money_in_full(amount("1.23456"), 2), "1.23456");
    }

    #[test]
    fn only_thousands_commas_come_out_of_a_typed_figure() {
        for (typed, plain) in [
            ("1,250.00", Some("1250.00")),
            (" -12,345,678 ", Some("-12345678")),
            ("1,25", None),
            ("12,3456", None),
            ("1.250,00", None),
            (",500", None),
            ("1,,000", None),
        ] {
            assert_eq!(ungrouped(typed).as_deref(), plain, "{typed}");
        }
    }
}
