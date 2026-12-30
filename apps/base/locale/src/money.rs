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
    let fixed = round_money(amount, places);
    let digits = fixed.abs().to_string();
    let (whole, fraction) = digits.split_once('.').unwrap_or((&digits, ""));
    let mut out = String::with_capacity(digits.len() + whole.len() / 3 + 1);
    if fixed.is_sign_negative() {
        out.push('-');
    }
    for (i, digit) in whole.char_indices() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if !fraction.is_empty() {
        out.push('.');
        out.push_str(fraction);
    }
    out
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
}
