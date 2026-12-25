# ADR 48: Money is rounded once, on the line, by one shared rule

**Document Type:** Architecture Decision Record
**Status:** Accepted; the shared parts are built, and the official Domains move to them one by one
**Agents:** claude-code/opus-5.6 (author), antigravity/gemini-carbon-high (tax-inclusive lines)
**Scope:** How every module rounds, adds up, converts, splits and shows money
**Last Updated:** 2026-12-25

## Context

Each module rounded money in its own way: some half to even, some half away from zero, some to a typed two decimals, some on the total instead of the lines, and some in the browser. The same sale could then differ by a cent between the order, the invoice, the printed copy and the books. Nothing named the right way, so each new module added another.

## Decision

**A line is rounded once, half away from zero, to its currency's units. Everything after it is addition.**

| Figure | Rule |
| --- | --- |
| Unit price or cost | Up to 4 decimals in every currency. More is refused, never rounded. |
| Line amount | Quantity x unit price, rounded to the currency's units. |
| Tax | From the rounded line, rounded, on each line. |
| Tax-inclusive line | Line gross is quantity x unit price, rounded to the currency's units. Its tax is rounded once from `gross x rate / (100 + rate)`, and its net amount is `gross - tax`, so net plus tax equals the shelf total. Never convert a shelf price to a 4-decimal net price. |
| Total | The sum of rounded lines and rounded taxes. Never rounded again, and never worked out again on a page or a document that has a stored figure. |
| Another party's document | Their printed tax and total win over what we would work out. |
| Conversion | Each line's amount and each line's tax is converted and rounded, then added. An inverse rate divides by the entered rate; it never multiplies by a cut-off quotient. |
| Split of a fixed total | Rounded down, then the units left over go to the largest remainders first. The parts add up to the total. |
| Parts of a line over time (deliveries, returns) | The part that completes the line takes what is left. |
| Decimals | From the currency (`core/currency`) or the company's book, never a typed 2: yen has none, dinar has three. Only money takes them: a quantity, a rate or a non-money total keeps its own. |
| Typed amount with too many decimals | Refused with the number allowed, never rounded. |
| Shown | An amount at its currency's units with thousands groups. A unit price at least that, and up to 4. An issued figure in full. |

**Where it lives.** `bilibi_locale::round_money` is the only rounding call, and `money`, `unit_price` and `money_in_full` show the result. `bilibi_currency::Places` holds the arithmetic: `line`, `tax`, `tax_inclusive`, `split`, `rest`, `check` and `convert`. Rounding sits in Base because Base prints documents and reports; the arithmetic sits in Core because the units come from the currency.

**What stops another way.** `scripts/money-rounding.py` refuses other rounding calls (`round()` and `trunc()` included), format precisions such as `{:.2}` and typed decimals in CI; it does not read SQL. A rate, a quantity or a score that rounds for its own reason says so in a comment. In a mounted Domain or Extension only the calls a change adds are refused; the old ones are counted until they are fixed.

**Figures already posted or issued stay.** The rule applies to new work. No migration works an old amount out again, and a reprint shows the stored figure.

## Rejected alternatives

- **Half to even.** It evens out over many figures, but people and the documents they compare with round 0.125 to 0.13, so single lines would look wrong.
- **Round the total only.** The printed lines then do not add up to the printed total.
- **Keep unrounded lines and round when shown.** The books hold rounded amounts, so the page and the ledger differ.
- **Convert a tax-inclusive shelf price to a 4-decimal net unit price.** Some gross amounts cannot be reached by `net + round(net x rate / 100)` at any 2-decimal net (for example `24.50` at `8%`: `22.68` gives `24.49` and `22.69` gives `24.51`), so the receipt and the invoice would miss the shelf price by a unit.
- **The last part takes the leftover of a split.** The leftover can be several units, and the last line then looks wrong by more than its share.
- **A money type that carries its currency.** It would change every facade and stored contract at once. `Places` gives the same arithmetic beside `Decimal`.
- **Leave it to a written guideline.** That is what allowed the differences.

## Consequences

- A document's tax can differ by a few units from one tax worked out on its total. That is expected: the printed line taxes add up.
- Prices with 4 decimals are normal, so a page that shows a price uses `unit_price`, not `money`.
- A column in a list or report does not name its currency yet. It shows every digit it holds and at least two, so a yen amount there reads `1,250.00`.

## Revisit when

- A tax authority that a Domain supports requires tax to be worked out on the document total.
- A currency or a trade needs unit prices finer than 4 decimals.
