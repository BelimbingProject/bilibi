# Locale contract

**Use it for:** the supported locales, the `ui.locale` setting, and showing money and numbers.

**Not for:** a second locale list or a number formatter of your own.

`base/locale` owns the supported regional catalogue (`SUPPORTED`, 28 codes such
as `en-MY`, `de-CH`) and the `ui.locale` Settings contract. It has no table; the
values and their provenance live in `base_settings` through `base/settings`, so
every read and write carries the sealed tenancy `Scope`. Do not read or write
those rows directly, and do not keep a second locale list in a template or host.

- [`LocaleField::choices()`](../ui/README.md#coded-fields) offers the supported codes with language and region names in forms and inline facts.
- `Locales::resolve(client, actor, bootstrap)` follows one order: the actor's own
  override → stored global locale → inference from `Bootstrap` → declared default
  (`en-MY`). It returns `Resolved { locale, language, source, inferred_country,
  persisted }`. Resolve once per request and pass the value along; nothing is
  process-global.
- `Locales::resolve_row(client, actor, row)` returns the locale for a `ui.locale` row already read at the actor's user target, for a caller that reads it with other settings. It reads again only when no usable row is stored.
- A read never writes. Inference from `Bootstrap` is reported with
  `persisted: false` until an operator-proven transaction calls
  `adopt_inferred`, which stores it once (`source=platform_operator_address`)
  and does nothing if any global row exists. Manual global writes record
  `source=manual` and clear the inferred country; both serialize on one advisory
  lock so a stale read cannot overwrite a manual choice. Global writes need the
  explicit platform-operator proof Settings enforces.
- `Bootstrap` is supplied by Core, which owns companies and addresses (K11):
  explicitly as an argument, or through the `BootstrapSource` Core Address
  binds once at boot (`Locales::bind_bootstrap`, K15), which `resolve` asks only
  when the caller supplied none and no global locale is stored. The source
  reads on the connection `resolve` was given (ADR 38) and a page load asks it once. Base never queries those tables; only `country_iso` and
  `languages` drive inference.
- Unsupported locales are refused (`Invalid`), not silently replaced; `normalize`
  accepts case, `_`/`-` and bare-language variants.
- `Numbers::new(locale)` formats integers and exact decimal strings with CLDR
  data (grouping, separators and digits per region; `hi-IN` lakh grouping,
  `ar-SA` digits). It is formatting only: Bilibi copy stays English and the
  catalogue is not a translation claim. `language()` is what a future copy
  adapter would use.
- `grouped(locale, value)` shows a whole number with the locale's digit grouping (`1,240`), and plain digits for a locale outside the catalogue. It is the one count display for pages.
- `round_money(amount, places)` is the one rounding of a money amount, half away from zero ([ADR 48](../../../docs/architecture/decisions/48-one-money-rounding-rule.md)). A module that may depend on Core uses `bilibi_currency::Places` for a line, a tax or a split.
- `money(amount, places)` shows an amount with exactly `places` decimals, rounded half away from zero, with comma thousands groups (`-1,234.57`). It is the one money display for pages, documents and exports for people; it is not locale-aware yet.
- `unit_price(price, places)` shows a unit price or unit cost with at least `places` decimals and up to 4 (`47.60`, `0.0125`).
- `money_in_full(amount, places)` shows every digit an already settled figure holds, with at least `places` decimals. Printed documents use it, so a reprint never rounds an issued figure.
- `quantity(amount)` shows a quantity with every digit it holds and no trailing zeros (`1,250.5`). `grouped_decimal(text)` groups a figure held as text, digit for digit, for one longer than a `Decimal` holds.
- `ungrouped(text)` takes the thousands commas out of a typed figure (`1,250.00`) and answers `None` for any other comma (`1,25`), so a decimal comma is refused, never read as a larger number. Never `replace(',', "")`.
- The definition declares editor metadata for **System Settings** (`/system/settings`, key `ui.locale`, guarded by `admin.system.localization.manage`), with choices from `SUPPORTED`.

`apps/web/examples/p4-locale-datetime.rs` demonstrates this against a disposable
database (see `base/datetime/README.md`).
