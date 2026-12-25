//! Money arithmetic at one currency's decimal places, so every module rounds
//! a line, a tax, a split and a conversion the same way (ADR 48). Every
//! rounding here is `bilibi_locale::round_money`: half away from zero.
use crate::{Currency, Quote};
use bilibi_locale::{round_money, UNIT_PRICE_PLACES};
use rust_decimal::Decimal;
use std::fmt;

/// How many decimals an amount keeps: a currency's or a book's units.
///
/// The arithmetic answers `None` only when a figure is too large to hold.
///
/// ```ignore
/// let places = currency.places();
/// let line = places.line(quantity, unit_price)?; // 1.5 x 0.33 = 0.50
/// let tax = places.tax(line, rate)?;             // from the rounded line
/// let (net, tax) = places.tax_inclusive(gross, rate)?; // net + tax == gross
/// let total = lines.iter().sum::<Decimal>();     // never rounded again
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Places(u32);

/// How far a series of parts has come: `done` of `of`, this part included, in
/// any one unit (quantity returned of quantity sold, amount paid of total).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Share {
    pub done: Decimal,
    pub of: Decimal,
}

/// The amount has more decimals than its currency, book or price holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooManyDecimals {
    pub places: u32,
}
impl fmt::Display for TooManyDecimals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.places {
            0 => f.write_str("Use a whole number."),
            1 => f.write_str("Use up to 1 decimal place."),
            places => write!(f, "Use up to {places} decimal places."),
        }
    }
}
impl std::error::Error for TooManyDecimals {}

impl From<&Currency> for Places {
    fn from(currency: &Currency) -> Self {
        Self(currency.minor_units)
    }
}

impl Places {
    /// A unit price or unit cost, in any currency: check one, never round it.
    pub const UNIT_PRICE: Self = Self(UNIT_PRICE_PLACES);

    /// From a book's own units. For a currency, use [`Currency::places`].
    pub const fn new(places: u32) -> Self {
        Self(places)
    }
    pub const fn get(self) -> u32 {
        self.0
    }

    /// The amount of a line: quantity x unit price, rounded.
    pub fn line(self, quantity: Decimal, unit_price: Decimal) -> Option<Decimal> {
        Some(round_money(quantity.checked_mul(unit_price)?, self.0))
    }

    /// The tax on a rounded line at `rate` percent, rounded. The tax of a
    /// code or a document is the sum of its lines' taxes.
    pub fn tax(self, line: Decimal, rate: Decimal) -> Option<Decimal> {
        let tax = line.checked_mul(rate)?.checked_div(Decimal::ONE_HUNDRED)?;
        Some(round_money(tax, self.0))
    }

    /// The net amount and tax inside a rounded tax-inclusive line `gross` at
    /// `rate` percent. The tax is rounded once from `gross * rate / (100 + rate)`
    /// and the net amount is `gross - tax`, so `net + tax == gross` always holds.
    ///
    /// `None` also when `gross` is finer than these places or `rate` is negative.
    pub fn tax_inclusive(self, gross: Decimal, rate: Decimal) -> Option<(Decimal, Decimal)> {
        let gross = self.check(gross).ok()?;
        if rate.is_sign_negative() && !rate.is_zero() {
            return None;
        }
        let divisor = Decimal::ONE_HUNDRED.checked_add(rate)?;
        let tax = round_money(gross.checked_mul(rate)?.checked_div(divisor)?, self.0);
        let net = gross.checked_sub(tax)?;
        Some((net, tax))
    }

    /// `total` shared over `weights`, one part per weight, always adding up to
    /// `total`. The smallest units left over go to the largest remainders,
    /// then the larger weight, then the earlier one.
    ///
    /// `None` also when `total` is finer than these places, a weight is
    /// negative, or every weight is zero.
    pub fn split(self, total: Decimal, weights: &[Decimal]) -> Option<Vec<Decimal>> {
        let total = self.check(total).ok()?;
        if weights.iter().any(|w| w.is_sign_negative() && !w.is_zero()) {
            return None;
        }
        let units = total.mantissa().checked_abs()?;
        let finest = weights.iter().map(|w| w.normalize().scale()).max()?;
        // Whole numbers, so the shares are exact. Weights too long to multiply
        // drop their finest decimals; the parts still add up.
        let (weights, sum) = (0..=finest).rev().find_map(|scale| {
            let whole = weights
                .iter()
                .map(|weight| scaled(*weight, scale))
                .collect::<Option<Vec<_>>>()?;
            let sum = whole.iter().try_fold(0i128, |sum, w| sum.checked_add(*w))?;
            sum.checked_mul(units.max(1))?;
            Some((whole, sum))
        })?;
        if sum == 0 {
            return None;
        }
        let mut parts: Vec<i128> = weights.iter().map(|w| w * units / sum).collect();
        let left = usize::try_from(units - parts.iter().sum::<i128>()).ok()?;
        let mut order: Vec<usize> = (0..weights.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse((weights[i] * units % sum, weights[i])));
        for &i in order.iter().take(left) {
            parts[i] += 1;
        }
        parts
            .into_iter()
            .map(|part| {
                let part = Decimal::try_from_i128_with_scale(part, self.0).ok()?;
                Some(if total.is_sign_negative() && !part.is_zero() {
                    -part
                } else {
                    part
                })
            })
            .collect()
    }

    /// The next part of a `whole` taken in parts over time (returns,
    /// deliveries, receipts): what is due up to and including this part, less
    /// what earlier parts took. The part that completes it takes what is left,
    /// so the parts add up to the whole. A credit's `done` and `of` may both be
    /// negative. The result has the opposite sign to the whole when earlier
    /// parts already took more than is due.
    pub fn rest(self, whole: Decimal, already_taken: Decimal, share: Share) -> Option<Decimal> {
        let due = if share.done.abs() >= share.of.abs() {
            whole
        } else {
            let exact = whole.checked_mul(share.done)?.checked_div(share.of)?;
            round_money(exact, self.0)
        };
        due.checked_sub(already_taken)
    }

    /// The amount at these places, or a refusal when it holds more. A typed
    /// amount that does not fit is refused, never rounded.
    pub fn check(self, amount: Decimal) -> Result<Decimal, TooManyDecimals> {
        if amount.normalize().scale() > self.0 {
            return Err(TooManyDecimals { places: self.0 });
        }
        Ok(round_money(amount, self.0))
    }

    /// `amount` converted at `quote` into a currency with these places,
    /// rounded. Convert each line and each tax, then add up; never convert a
    /// total apart from its parts.
    pub fn convert(self, amount: Decimal, quote: &Quote) -> Option<Decimal> {
        Some(round_money(quote.apply(amount)?, self.0))
    }
}

/// `value` in whole units of `scale` decimals, finer decimals cut off.
fn scaled(value: Decimal, scale: u32) -> Option<i128> {
    let value = value.normalize();
    let mantissa = value.mantissa();
    if value.scale() > scale {
        Some(mantissa / 10i128.checked_pow(value.scale() - scale)?)
    } else {
        mantissa.checked_mul(10i128.checked_pow(scale - value.scale())?)
    }
}
