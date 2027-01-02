# Core Currency

The one currency list, the currencies each tenant has used, a base currency, dated exchange rates and the one conversion every module shares. It is Core master data because a Domain may depend on Core but never on another Domain, so a list kept in Finance could not serve CRM or Factory. Callers use `Currencies` (registry service `core/currency.currencies`); table layout and SQL stay private. Decision: [ADR 08](../../../docs/architecture/decisions/08-currencies-as-core-master-data.md).

## What a module does

| I need | Call |
| --- | --- |
| A form or inline currency fact | [`CurrencyField::choices(&current)`](../../base/ui/README.md#coded-fields) shows code and name, with common names such as RM and RMB in search |
| A currency dropdown | `currencies.combobox(client, scope, id, name, label)`, or `choices` for the options: every current currency, the used ones first |
| Show a stored code, even a withdrawn one | `currencies.get(client, scope, code)` (`name`, `minor_units`, `withdrawn`, `used`) |
| A dropdown that must keep the codes a record already holds | `currencies.choices_with_saved(client, scope, &saved)` adds each one `choices` does not offer |
| Check a code in a preview, marking nothing | `currencies.preview_check(client, scope, code)`, the same refusals as `check` |
| Whether the ISO list is imported | `currencies.is_installed(client)` |
| The decimal places of a stored code, without a scope | `currencies.minor_units(client, code)`, withdrawn codes included |
| Check a code for a **new** record | `currencies.check(&mut tx, scope, code)` in the commit, on the write's own transaction; refuses `Unknown` and `Withdrawn`, and marks the currency used |
| Work out a line, a tax, a split, a part or a conversion | `currency.places()` (see [Money arithmetic](#money-arithmetic)) |
| Convert an amount | `currencies.convert(client, scope, &Request::new(amount, "USD", "MYR", date))` |
| Convert to the base currency | `currencies.convert_to_base(client, scope, amount, "USD", date)` |
| The base currency | `currencies.base(client, scope, company)` |
| The viewer's preferred display currency | `currencies.display_currency(client, scope)` (`None` when unset or for a system principal or setup operator) |
| Convert an amount for read-only display | `currencies.convert_to_display(client, scope, amount, "USD", today)` (`None` when unset; `Some(Err(Refusal::NoRate { .. }))` when no current rate exists) |

Never keep a free-text currency code, your own minor-units list or your own rate table. Never store `f64`: amounts are `rust_decimal::Decimal` (re-exported as `bilibi_currency::Decimal`), and JSON carries them as strings.

## The list

- **ISO 4217 ships.** `currencies` is global, with code, numeric code, name, decimal places (`minor_units`, 0 to 4) and a `withdrawn` flag. Production seed `currencies-iso4217-v1` inserts the list by code and never updates a row, so a rerun changes nothing. It leaves out the precious-metal and test codes (XAU, XTS, XXX…). Seed `currencies-iso4217-v2` sets common names. A later seed version adds new codes and marks withdrawn ones.
- **Common names.** `common_names` holds the names people use that ISO does not (CNY: RMB, Renminbi, 人民币), most common first. Search in every currency control matches them, case-insensitively; labels read `CNY — Chinese yuan (RMB)` with the first one, and the others show muted after it. A name whose words already sit together in the ISO name (`Yen` for `Japanese yen`) is left out of labels but still searched. The ISO code is still what is stored and sent. Use `Currency::choice()`, never `Choice::new(currency.label(), ..)`, so a control keeps the names searchable. Printing a common name on a document is not done here.
- **Used currencies come first; nothing is switched on.** A currency becomes used by the tenant the first time it is used: as the tenant's or a company's base, in a new rate, or on a new record `check` accepts. `currency_tenant_used` keeps that set, audited as `currency_used`; a used currency stays used. `current` and every currency control list the used ones first, under the heading "Already used", then every other current one under "Other currencies", each group by code (`Currency::choice` sets the group; a tenant that has used none sees one list with no heading). Tenants never add a code or change decimal places.
- **Withdrawn codes.** A withdrawn currency stays readable (`get`) for records that hold it, but `check`, a base and a new rate refuse it.

## Base currency

- Setting `currency.base` (tenant, and company to override). `null` until set: `base` answers `None` and `convert_to_base` refuses with `NoBase`. The pages and `core.currency.base.set` are its operator UI; they accept any currency that is not withdrawn and mark it used in the same write.
- When it is unset, the Currencies page suggests the primary company's country currency from Geonames. It never saves the suggestion unasked.
- Conversion through the base uses the tenant's base. A company's own base is for reports and forms; `base(.., Some(company))` reads it.

## Preferred display currency

- Setting `currency.display` (`DISPLAY_KEY`, user scope). `null` until set, so pages fall back to each record's currency or the reporting currency.
- A signed-in person chooses or clears it in the optional **Display currency** panel that `core/currency` contributes to **My settings › Appearance** (`/settings/appearance`, `settings.appearance` embed, so `core/user` keeps no dependency on `core/currency` per ADR 25), restores the default on **My settings › Customisations**, or calls `core.currency.display.read` and `core.currency.display.set` (`SIGNED_IN`, no work company required; optional `version` from `.read` rejects stale writes). Any current ISO 4217 currency is accepted; withdrawn and unknown codes are refused, impersonation, system principals and setup operators are refused on write, and the preference does not mark the currency used by the tenant.
- Domains read `currencies.display_currency(client, scope)` or call `currencies.convert_to_display(client, scope, amount, from, today)` on their caller's connection to show live-rate amounts beside each record's stored currency without changing stored amounts or historical rates. Fall back cleanly when the result is `None` (unset) or `Some(Err(Refusal::NoRate { .. }))` (no recent rate).

## Rates

- `currency_rates`: one row per tenant, pair and effective date. 1 `from` = `rate` `to` from that date until a later row. `rate` is `numeric(30,12)`, more than zero, at most 12 decimal places. Entered by hand; nothing is fetched. An Extension may later write rates through the same reviewed operation.
- Adding one marks both currencies used. A rate is changed in place with its `version`, deleted with its `version`; both are audited with old and new values (`currency_rate`). Past conversions are unchanged because callers store what they used.
- Setting `currency.rates.max_age_days` (tenant, default 7, `0` means no limit): a rate older than this, counted back from the conversion date, is not used.

## Conversion

`rate(from, to, on)` and `convert` look for the latest rate on or before the date, in this order: the pair itself (`Direct`), one over the opposite pair (`Inverse`), then two rates through the base currency (`ViaBase`, the older date is reported). Two equal codes answer `Same` with rate 1 and no row. Nothing found, or only a stale rate, is `NoRate`: never an assumed 1 and never a silent old rate.

`Conversion { amount, from, to, quote: Quote { rate, rate_date, path, rate_ids } }`. Store the `quote` with the result; a later rate change rewrites nothing.

- The result is rounded to the target's decimal places, half away from zero, unless the request is `.unrounded()`.
- An amount with more places than its own currency allows is refused (`TooManyPlaces`).
- `Refusal::code()` is the agent-facing name: `unknown_currency`, `too_many_places`, `out_of_range`, `no_rate`, `no_base`; `message()` is a sentence to show.

- An inverse rate divides by the entered rate, so `6.03 / 1.2` is 5.03. `quote.rate` is for showing and storing: it is cut off, so do not multiply an amount by it; use `Places::convert(amount, &quote)`.
- A document that already holds its rate converts with `Quote::entered(rate, date)`.

## Money arithmetic

`Places` works out money at one currency's decimals, half away from zero. Take it from `currency.places()`, or `Places::new(units)` from a company's book. The rules and their reasons are [ADR 48](../../../docs/architecture/decisions/48-one-money-rounding-rule.md).

| I need | Call |
| --- | --- |
| A line's amount | `line(quantity, unit_price)` |
| Its tax | `tax(line, rate_percent)`, from the rounded line |
| Net and tax inside a tax-inclusive line | `tax_inclusive(gross, rate_percent)`: tax rounded once from `gross * rate / (100 + rate)`, net `gross - tax`, so `net + tax == gross` |
| A total | Add the rounded lines; never round it again |
| A fixed total shared over lines | `split(total, &weights)`: the parts add up, and the units left over go to the largest remainders |
| The next delivery or return of a line | `rest(whole, already_taken, Share { done, of })`: the part that completes it takes what is left |
| A typed amount | `check(amount)`, and `Places::UNIT_PRICE.check(price)` for a price; the refusal is a sentence to show |
| A converted line or tax | `convert(amount, &quote)`, then add |

## Access

| Capability | Gives |
| --- | --- |
| `admin.currency.view` | `/currencies`, `catalog`, `rates`, and `core.currency.list`, `.rates.list` and `.convert` |
| `admin.currency.manage` | Choose the base currency, the `currency.rates.max_age_days` editor |
| `admin.currency.rates.manage` | Add, change and delete rates |

All three are tenant capabilities contributed to `tenant_owner`. `current`, `choices`, `choices_with_saved`, `combobox`, `get`, `preview_check`, `check`, `is_installed`, `minor_units`, `rate`, `convert`, `display_currency` and `convert_to_display` need only the sealed scope (`is_installed` and `minor_units` read the shared list and take none), since the calling module authorises its own operation; the personal display-currency panel and `core.currency.display.read`/`.set` need only a signed-in account (`SIGNED_IN`) and refuse impersonation, system principals and setup operators on write. Every write rechecks its authority inside its transaction, and every statement carries the tenant predicate.

## Pages and agents

- `/currencies`: one page, one menu item, two tabs kept in the address. Each tab renders its currency option list once (`OptionList`), and each currency combobox copies it in when the editor opens and drops it when it closes.
  - **Base currency** (the default). Choose the tenant or company base in place from current currencies, with used currencies first. Open **Currency by company** to search by company name or browse 25 companies at a time, with options for 50 or 100. The address keeps the search, page and page size. Each row shows the full currency label, even for a withdrawn currency. A company without its own base follows the tenant base. The tab marks archived companies and displays their base read-only.
  - **Exchange rates** (`?tab=rates`): the rates, edited in place, a dialog to add one (its refusal listed above the fields and dropped from a field once it changes), the row's delete icon that opens a confirm, and a currency conversion calculator: two rows of an amount and its currency that answer each other through the same `convert` modules use, with the rate's date and source on one line and "Add this rate" when none is recent enough. The tab's guidance says how long a rate applies and the oldest rate a conversion uses. The date fields start as today on the tenant's [day](../../base/datetime/README.md#company-days).
- Operations: `core.currency.list`, `.rates.list`, `.convert` and `.display.read` (reads), and the reviewed writes `.base.set`, `.display.set`, `.rates.set` and `.rates.delete`. The Currencies page and the Appearance display-currency panel call these same contracts (`core/currency.pages` `PageWrites`).

## Runtime check

On a disposable database, run `migrate` and `seed-production` first, then:

```sh
BILIBI_CURRENCY_DEMO=disposable cargo run -p bilibi-currency --example currency-walkthrough --locked
```

It prints a person without the capability refused, the base and rates marking currencies used, each conversion path, rounding at 0 and 3 places, stale and missing rates, a second tenant keeping its own, `check` marking a new currency used while refusing a withdrawn or unknown code, and the per-account preferred display currency flow (default unset, `core.currency.display.read`/`.set`, stale version conflict, withdrawn/unknown refusal, not marking used, per-account isolation, `NoRate` fallback, live-rate conversion and clearing).

The walkthrough also checks which companies appear on the Base currency tab, their stored overrides, and whether each base is editable. It finds the 101st company both by paging and by searching for its name.
