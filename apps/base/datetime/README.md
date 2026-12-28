# DateTime display and period contract

**Use it for:** showing an instant in the reader's timezone and clock, today where a company works, the timezone settings, and the period filter on lists; time is stored in UTC.

**Not for:** `chrono::Local`, naive local time, `CURRENT_DATE` or formatting a date yourself.

`base/datetime` is a policy boundary, not date arithmetic: storage stays UTC and
business modules keep their own deadline semantics. It owns two Settings
definitions and the request-scoped display context presentation renders with.

- `localization.timezone` — tenant/company scoped IANA identifier, validated by
  `valid_timezone` against the bundled `jiff` tzdb (links such as
  `Asia/Kuala_Lumpur` included, `timezones()` lists them). `utc_offset_label(zone, at)`
  is the one offset text beside a zone name ("UTC+08:00"), and
  `timezone_hits(query, current)` answers the search of `bilibi_ui::TimeZoneField`
  (at most 20 zones with their offset now). Core Company owns the
  editor and writes through Settings under its own capability; Base never
  queries Core. Editor metadata is attached by P3.
- `company_zone(client, scope, company)` and `company_today(client, scope, company)`
  answer where and on which day a company works. See [Company days](#company-days).
- `ui.timezone.mode` — the actor's own `company | local | utc`, default `company`.
  `DisplayPolicy::put_mode_if_unset` stores one only while the person has none,
  under the settings lock, so the first-sign-in capture cannot replace a choice
  made while it was in flight.
- `DisplayPolicy::display(client, actor, company, locale)` returns a
  `DisplayContext { mode, timezone, locale }`. The locale is the one the caller
  already resolved; pass `bilibi_locale::Resolved::locale`. `company` is a
  request: Settings reproves it with the Company provider on the same
  connection, so a named company that is ineligible refuses. Pass `None` to use
  the session's current company (`Scope::current_company`), which is what the top
  bar's company zone follows; only that session company reads as no company when
  it can no longer be proven. A stored zone that no longer converts falls back to
  the default instead of breaking pages.
  `DisplayContext::anonymous()` is the pre-sign-in `local` context.
- `DisplayPolicy::for_actor(client, actor, locales, company)` resolves the actor's regional locale and `DisplayContext` together in one settings read instead of separate `Locales::resolve` and `DisplayPolicy::display` queries.
- `DisplayPolicy::snapshot(client, actor, company, keys)` returns the mode, timezone, whether the mode was chosen and the caller's own `keys` from one settings read.
- `DisplayContext::render` returns `Rendered` carrying both server-decidable
  texts (`company`, `utc`), the mode's own `text` and an RFC 3339 `iso` value.
  The shared timestamp template must emit both (`data-text-company`,
  `data-text-utc`) so the browser follows a mode change by copying a server
  string; `Local` is the only mode the browser formats. Outside a browser
  (mail, exports, a client without scripts) `Local` reads as the site zone,
  the same fallback `Clock::resolve` uses, so a server-rendered time is never
  silently UTC. Dates are zone-free
  (`render_date`). Format is `6 Nov 2026` for a date and `6 Nov 2026, 09:13`
  plus a zone abbreviation for a date and time; the `local` mode in the browser
  writes the same shape, and the shared date input (`forms::input` with
  `InputKind::Date`) reads and shows it. Do not format a date or an instant by
  hand in a template.
- `date_in(language, date)` and `utc_in(language, at)` write a calendar date (`20 May 2026` in English, `20 Mei 2026` in Malay) or UTC instant (`20 May 2026, 09:13 UTC`) on a printed document, which has a language of its own and no reader. A print layout calls them through `CompiledPrint` (`base/templates`).
- `Period` parses `period/from/to`, with inclusive days and the Last 30 days
  default. `bounds(zone)` converts to a half-open UTC range under the zone's
  real rules (23/25-hour days; a midnight gap starts at the first valid
  instant, a fold at the earlier). `Clock::resolve` picks the zone for "today"
  from the mode; the browser zone is accepted only in `Local`, validated, and
  otherwise the site zone (`DisplayContext::timezone`), then UTC when that
  name is not a zone. A page that must not bound a range before the browser
  reports still waits on its own ready flag. The first sign-in that saves
  `local` is in [`apps/core/user/README.md`](../../core/user/README.md).
- `PeriodFilter` (`filter.rs`, `templates/period_filter.html`) is the compact period control a list page renders beside its toolbar: a preset select that applies at once and a compact modal whose custom dates stay a draft until Apply range succeeds. The page keeps the applied `Period` in its URL and owns the component's transient state: build it with `PeriodFilter::new(id, period, &clock)`, call `set` after re-reading the URL or clock, hand every live event to `event_checked(kind, payload, &clock)` and act on `filter::Outcome::Applied` (replace the URL period, reset the page) or `Update` (re-render). Use it instead of bare date inputs or a hand-written range. Its event names carry the filter's id (`period_select:<id>`, `period_apply:<id>`, `period_cancel:<id>`) and `event_checked` returns `Ok(None)` for another filter's event, so several filters, each with its own id, can share a page; `/system/api-exchanges` is the first host. The selection form uses Base UI's `ui-compact-controls`, matching adjacent toolbar fields and touch targets without changing the modal's pinned date fields. The Design Library renders this same component rather than a separate copy.
- The browser halves live in `base/ui` `assets/datetime.js`, served inside
  `/assets/hooks.js`: `DateTime` keeps every `<time data-hook="DateTime">`
  (the `instant` macro of `flex_table.html`, or the same attributes) on the
  shell's live display mode, copying the server's company/UTC text and
  formatting only `local`; `BrowserTimeZone`, mounted on the region holding a
  page's date filters, reports the `browser_timezone` event (`timezone`) on
  mount and on every mode change, so local-mode calendar days follow the
  browser zone without a reload. A page validates it through `Clock::resolve`.
  A page whose hook can survive a server remount supplies a fresh `data-timezone-request` on each mounted state and clears it after receiving a report; the hook reports each new request once. Until that report arrives, local-mode bounds are provisional and must not clamp the bookmarked page against the provisional count. Schedule History uses this handshake for Back and reconnects.

Run `BILIBI_DISPOSABLE_P4_DEMO=yes cargo run -p bilibi-web --example
p4-locale-datetime` against a migrated disposable database (it appoints
tenant 1 operator and resets only the keys it uses).

## Company days

**A business date is the day where the company works,** never the UTC day or the database server's. In Kuala Lumpur those two are yesterday until 08:00, and on 1 January they are last year.

| You need | Use |
| --- | --- |
| Today, for a new record or a default | `company_today(client, scope, company)` |
| The date an instant fell on | `instant.to_zoned(company_zone(client, scope, company).await?).date()` |
| The date an event was recorded on, in a subscriber (it has no `Scope`) | `SELECT ($3::text::timestamptz AT TIME ZONE base_company_zone($1, $2))::date` with the event's tenant, its company and `recorded_at` |
| Today inside a statement | `(SELECT base_company_today($1, $2))` with the tenant and the company; the subquery asks once for all rows |

- The company is the one the record belongs to, or `scope.current_company()` for a record of the whole tenant. `None` (NULL in SQL) is the tenant's own day.
- The zone is the company's `localization.timezone`, else its tenant's, else UTC. A stored zone PostgreSQL does not know is passed over.
- `scripts/company-day.py` refuses the other ways, a display clock's `.today` among them: that is the reader's day. A period filter over instants may read it (`Period::parse…` and `financial_years` pass). Any other use that is right, such as a daily allowance in UTC, says so in a comment: `// company-day: <reason>`.

`company-day-walkthrough` in `core/affiliation` proves the rule in a zone whose date differs from UTC when it runs, and the nightly walkthroughs run as a site in Kuala Lumpur.

## Report periods

Calendar presets include Today, This month (the whole month), Last month, This quarter (the whole calendar quarter), Year to date (1 January through today), Last 7/30/90 days, and Custom range. Existing constructors, URL keys and the Last 30 days default are unchanged.

Financial-year choices are opt in: the caller resolves its calendar and passes `FinancialYears::new(previous_start, current_start, next_start)` to `Period::parse_with_financial_years(params, today, Some(years))` and `PeriodFilter::new(id, period, &clock).financial_years(Some(years))`. For a first year or after a gap, pass `FinancialYears::current(current_start, next_start)` instead; Last financial year is then unavailable and its URL value falls back to Last 30 days. The supplied starts must be strictly increasing; explicit boundaries support short and long years. This financial year covers current start through the day before next start; Last financial year covers previous start through the day before current start. Refresh the calendar when company or clock changes; clear it with `financial_years(None)` when unavailable. A calendar whose current year does not contain today hides these choices and financial-year URL values fall back to Last 30 days. Platform owns no fiscal-calendar setting.

Use `DisplayContext::month_label(date)` for month column headings: `Sep 2026` in English, with the reader’s regional Gregorian month names and ordering in other locales. English regional codes (`en-AU`, `en-CA`, `en-GB`, `en-MY`, `en-SG`, `en-US`) share the three-letter `%b` month abbreviations of `render_date` and `render` (`Jan` through `Dec`), so month headings and day-month-year dates always agree (for example `Sep 2026` beside `22 Sep 2026`, never `Sept 2026`, `June 2026` or `July 2026`). Other locales format the Gregorian month without timezone conversion using ICU’s compiled CLDR data, preserving each language’s own conventions (such as French `sept. 2026`, German `09/2026`, Malay `Sep 2026`, Chinese `2026年9月` or Japanese `2026/09`); unsupported locale codes use Base Locale’s fallback (`en-MY`). Full dates retain the existing shared date format.

Run `cargo run -p bilibi-datetime --example report-periods` to check these presets and month headings against worked dates, including a first financial year and a year after a calendar gap; it needs no database.
