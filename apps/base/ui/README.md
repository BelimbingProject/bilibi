# Shared UI

**Use it for:** every page element: components, forms, `FlexTable` lists, dialogs, the shell and live pages.

**Not for:** hand-written markup, copied classes, or CSS and JavaScript in a module.

`base/ui` supplies the shared components, form controls and browser behaviour used by every Bilibi page. `Tab::count` adds an optional count circle to a tab label, on a link or a button.

Use the typed models exported by the crate or their Askama macros; [`DESIGN.md`](../../../DESIGN.md) sets the design rules and [`AGENTS.md`](AGENTS.md) records the recurring mistakes. The DOM uses Bilibi's floating labels.

`Field::kind(InputKind::Switch)` uses the shared Toggle for a form boolean, posting `"true"` or `"false"` through a hidden input. It also works inside `InlineChoice`; the owner keeps its usual save contract. Disabled and readonly switches cannot change the value.

Single selects, toolbar comboboxes and multi-selects share the 16 px outline chevron and right alignment. Single selects retain native keyboard and popup behaviour; multi-row selects have no dropdown chevron.

Multi-selects show the inset label and, once something is chosen, the selected count above removable chips inside one field. The default keeps chips on one line with “…” for hidden selections; `.wrap_chips()` lets the field grow onto multiple lines. The empty prompt defaults to “Select options…”. Removal uses the checkbox's normal change event; `.chips(event)` can retain an owner's explicit remove event. Every selection remains available in the dropdown, including chips hidden by overflow.

List toolbars put search first and filter boxes to its right, and on a phone fold them into one Filters button that opens a sheet, with each set filter shown as a removable chip. `FilterToolbar::new` preserves the order of filters while placing search first. Controls are `ToolbarControl::search`, `select`, `multi_select`, `combobox`, `date` (`.inline_label()` keeps the label visible inline inside the box, as `.numeric()` does, so a filled date still says which date it is) and `text` (a typed value in the sheet, such as a custom field's text; `.numeric()` gives a phone the decimal keypad and keeps the label visible inline inside the control box so adjacent numeric bounds stay distinct after entry). `condition` is a field, comparison and value drawn as one filter with one chip and a × that removes it (Companies' field filters); its first field choice also removes it, so a phone chip's × works. A `combobox` finds a scope or record with too many choices to list: the typed text posts as `filters[{key}_search]`, the owner passes the options it found for that text, and the pick posts as `filters[key]`; the empty box shows the current pick and the box carries the shared outline chevron at its right edge. A toolbar label is screen-reader only on other controls, so a plain text control shows its label as the placeholder and a date control without `.inline_label()` says what it bounds in its hint.

Page headers include a pin for the current address in signed-in pages, including workspace tiles. The shell keeps its state with the account. Dialogs do not show it.

Opening a record from a `FlexTable` carries the grid path and query into the record page when a record opens in the same tab or tile as the grid. `BackLink` restores that address when it matches the link’s same-origin destination. While a page holds unsaved changes that only it keeps, it renders its Back with `BackLink::asking(event)`: a plain click raises that event with the link's current `href` instead of leaving, so the page asks with Discard changes and Cancel (`DESIGN.md`) and leaves with `LiveBody.redirect` only when told to; a click that opens a new tab still follows the link. Page pins and workspace layouts omit the grid return address.

For a small facts table inside a page (not a list of records, which is always a `FlexTable`), build the shared compact `Table` (`lists::table`) and render it through `StackedTable` (`lists::stacked_table`). Right-aligned columns keep tabular numerals, and below 640 px each row becomes a block of cells, each cell naming its column heading above its left-aligned value, instead of scrolling sideways.

Attach a paginated list's `Pagination` directly to its `FlexTable` with `.pagination(pager)` instead of rendering a separate pager and passing `.counts(...)` by hand: `FlexTable` renders the pagination bar beneath the table (without double borders on framed tables) and populates the top-of-grid `N records` label beside the customize notch from `pager.counts`. Reserve `FlexTable::counts(...)` for unpaginated tables with a custom total, and standalone `Pagination` for non-table lists or custom layouts.

`StepUpGate` is the host-owned cover for a page or action that still owes 2FA. It embeds only the factor provider's prompt (or compact setup card when no factor is enrolled yet) over shared skeleton placeholders; the protected page owner is not rendered until proof succeeds. `Page::step_up_title` may retain a route-specific title only from route parameters, never a protected read. Its browser hook moves focus into the prompt, traps Tab there and lets Escape leave the page.

## History

For secondary history, call `history.expandable_card("status-changes", "status change", change_count)?`. Use a card ID distinct from the timeline ID. The closed card shows the owner's change count and opens to the full chronology. A zero count returns empty HTML.

Render `history::History::new(id, label, events, &display.timezone, display.mode.as_str())` with `Html::render`. Pass events in display order with stable page-unique IDs and UTC `jiff::Timestamp` instants. The component groups adjacent events by the date in the top-bar zone and follows changes to the display mode.

Set the event circle, person and tags from the facts the reader may see. Use `Person::ai` with the recorded handle for AI changes. Use `Details` with an entry ID and approved display facts; it opens under the entry. For an AI change, name the account it acted for as a fact. Supply display strings and mask sensitive values before passing anything to the component. A failure takes a plain reason and an optional shared `Button` wired to the owner action.

An entry that carries files (a conversation message with attachments) sets `Event::files`. Each is a `FileLink` with a name, the owner's download `href` and an optional size in bytes. They are listed on the entry, open in a new tab and escape the name. Supply only files this reader may open, and authorize again in the download route:

```rust
let mut event = Event::new("message-42", sent_at, "Message received");
event.comment = Some("Here is the signed form.".into());
event.files = vec![FileLink {
    name: "signed-form.pdf".into(),
    href: "/messages/42/files/7".into(),
    size: Some(48_213),
}];
```

For record mutations, use `History::records` with `RecordEvent` and the shared `history_panel.html` disclosure. Pass rendered, authorized diff values such as zone-aware times and restricted markers. Set a creation's summary and fold its fields behind **Show all**. Pass the number of entries as `count`; at `0` the control stays, without a number or filters. The panel draws the same list and filters in a full-screen sheet on a phone. The owner bounds the trail and applies the filters and field permissions.

The page header (`ui::header`) holds the target of the page's History (`PAGE_HISTORY`) when the host draws a page that [declares one](../authz/README.md#history-of-a-page). A page never places it.

## Table tab

The "Customise table" notch opens one tab with three sections ([`DESIGN.md`, Flexible columns](../../../DESIGN.md#flexible-columns)). The page supplies the columns; the component draws the tab.

Call `ListColumns::set_defaults(&[...])` to trim optional built-ins from the initial view while keeping them in the tab and preserving reader customizations.

- **Columns** lists the shown columns and every other column of the record in `FlexTable::suggestions`, in the order of `FlexTable::order`. A switch raises the table's event with `op: add` or `remove`, a drag with `op: move`.
- **Add linked columns** lists the suggestions whose spec walks to another record (`company.name`, `orders:count`; `FlexColumn::links`). The browser gets names and keys only and draws a level when it opens.
- **View** holds the row height, the change-since date, the saved-view form and Reset.

`ListColumns::apply_to(&mut table)` sets the height, suggestions, order and added cells of a `ListColumns` list; Grid's [`PageColumns::flex_table`](../grid/README.md) does the same for a remembered one. A host of its own keeps a `ColumnOrder`, which holds the place of hidden columns while the page is open.

A saved view has no typed name. Pass the filters in words, `table.filtered(toolbar.words())`, and the server names the view from them and the sort (`FlexTable::view_name`). Without it the name is the sort alone, or "All records".

## Column hints

Explain a column whose heading is not enough with `.hint("…")` on a `FlexColumn` or `BuiltinColumn`. The heading gains a small info button; hover or keyboard focus shows the sentence as a tooltip, and the button is described by it, so a screen reader hears it without hovering. Keep it to one short sentence about what the column counts (`DESIGN.md` Writing and tone). The macro is `ui::hint_tip`; the running specimen is the Status column at `/assets/ui-components.html#specimen-flex`.

## Stat strip tone

Construct items with `StatItem::number`, `StatItem::text` or `StatItem::link` and refine them with `.tone(..)`, `.href(..)`, `.kind(..)`, `.detail(..)` and `.hint(..)` (`StatItem` is `#[non_exhaustive]`). Mark a value that needs attention with `StatTone::Warning` or `StatTone::Danger`, or mark a genuine win (a target met, zero breaches, a tie-out matched) sparingly with `StatTone::Success` while keeping routine figures `StatTone::Neutral`. Each non-neutral tone tints the value, adds a matching divider and icon (`Success` wears a subtle `bg-success-surface/65` wash and aligns an adjacent neutral divider to `border-success-line` so `Warning` and `Danger` still draw the eye first), and speaks "Good", "Warning" or "Critical" to a screen reader before the value, so colour is never the only cue. Use `.detail("…")` for a quiet secondary line beneath the value (targets, due dates, period comparisons) and `.hint("…")` for an info tooltip beside the label (`ui::hint_tip`). The owner decides the thresholds. The running specimen is `/assets/ui-components.html#specimen-stat-strip`.

Set `StatStrip::href` to link the strip to its overview page. When no item carries its own `.href(..)`, the whole card is one link; when any item has `.href(..)`, the strip renders its title and forward arrow as a header link alongside each clickable item link, avoiding nested anchors while keeping every count visibly pressable on hover and keyboard focus.

## Phone lists and header actions

Header action labels and row-link touch targets follow [DESIGN.md’s record-page](../../../DESIGN.md#record-pages) and [list rules](../../../DESIGN.md#lists).

Declare a list’s phone card with `.phone_columns(&["name", "status", "code"])` on `FlexTable::new(...)`, using the visible columns’ `spec` or `id`. Below 640 px of the list’s own width, each row is a card: the first declared column is the primary name (at least twelve rem wide, or ten rem when compact inline actions share the line, wrapping, never squeezed away by the status), a later status, result, state or word-badge column is the status chip, which stays beside the name when it fits and wraps onto the next line when it does not (numeric columns and badges holding only figures or punctuation such as "0", "2" or "12%" stay labelled fields), and up to four further declared columns are key fields with their headings. A column the person added (`FlexColumn::added`) is one more field. Missing specs are ignored. An empty declaration picks the column that links to the record (or the first column), a status column, and up to two further columns. Tapping the card follows that record link; a related-record pill (`RelatedRecord`) or a secondary record link on the card opens only its own record, from its cell at least 44 px tall, and a card with no link of its own taps as its first pill. Compact icon-only row actions (one or two icon buttons without `.ui-named-action` or `.ui-button`) sit on the name line, after the status; text buttons (`.ui-button`), named actions, and three or more actions sit in the full-width bottom row and wrap cleanly without horizontal overflow. Put row buttons and forms in `FlexRow.actions` (`table.actions = true`); if a table still places them in an ordinary column, the card promotes that column to the full-width bottom actions row instead of hiding it. The desktop table, its column arrangement and saved views stay as they are. A list adds a record from a `CreateButton` ("+ Noun") in the header; the form is a `CreateDialog` rendered only while it is open.

**Figures you compare stay a table on a phone:** call `.phone_table()` on `FlexTable::new(...)` for numeric comparison tables (trial balances, aged receivables/payables, financial statements, budgets), and mark summary rows with `FlexRow::total()` so they render in `<tfoot>`. Below 640 px, `.phone_table()` keeps one row per record at 13 px with right-aligned tabular figures, names wrapping up to two lines with the code small and muted underneath, blank empty numeric cells (never `—`, so only the side with a balance is filled), sticky `thead` and `Total` (`<tfoot>`) rows while scrolling, and a 44 px tap target on rows that open a record. Statements with a comparison use the same three-column layout (name, this period, last period). When more columns exist than fit at 360–390 px, the first column stays frozen (`position: sticky; left: 0`) while the remaining columns swipe sideways with a visible right-edge fade and frozen-column divider driven by `FlexTable` in [`assets/flex_table.js`](assets/flex_table.js). Combining `.phone_table()` with `.phone_columns(&[...])` keeps only those columns (plus any column the person switched on) visible below 640 px as real table columns rather than cards; omitting `.phone_columns` keeps every column. Specimens: `/assets/ui-components.html#specimen-flex` and `/system/design-library#component-phone-list`.

## Dates in tables

Date and timestamp cells stay on one line in every `FlexTable`, including the design specimen and phone cards. A long table keeps its horizontal scroll inside its own frame instead of widening the phone page.

## Card title level

A `Card` title (macro `ui::card`) is an `h2`, the right level directly under the page title. Set `in_section` when an `h2` already heads the part of the page the card is in (a `SectionHeading`, a settings tab), so the title becomes an `h3` and the heading outline never skips or flattens a level.

## Expandable card

Use `ExpandableCard` (macro `ui::expandable_card`) for a secondary or rarely used part of a page that should stay closed until asked for, instead of a `Fold` inside a `Card`.

```html
{% call ui::expandable_card(id="two-factor-move-fold", title="Move to a new phone?", summary="", open=move_open) %}…{% endcall %}
```

- **Surface:** the flat, borderless `bg-surface` card (`data-card`, id `{id}-card`). The whole header row is the native `<summary>`, at least 44 px high so it is a touch target on every pointer: chevron (turns when open), `title`, and an optional quiet `summary` of what it holds now. The body has the card's 12 px padding under a line.
- **Header actions:** `card_actions` float at the right of the header, outside the `<summary>`, so a click on them never toggles the card and the toggle stays one control for a screen reader.
- **Open state:** `id` names the `<details data-hook="Fold">`. The live patcher keeps the open state the person gave it; `open` only decides the first render and, through the `Fold` hook, opens it again whenever it turns true. Set `open` when the body holds an error, so the error is never hidden.
- **Specimens:** `/system/design-library#component-expandable-card` and `/assets/ui-components.html#specimen-expandable-card`.

## Record facts

Use `RecordFacts` for the read-only strip at the top of a record page, with facts gathered through [`base/ports`](../ports/README.md#record-facts). It hides itself when no facts are available.

## Record field vocabulary

Declare a field once so record labels, Grid columns and operation inputs use the same meaning.

For example, Contacts declares personal email with a key, label, type and personal-data class:

```rust
bilibi_ui::record_fields! { "core/person", pub(crate) mod fields {
    EMAIL: bilibi_ui::RecordField::new("email", "Personal email", bilibi_ui::RecordFieldType::String)
        .personal(bilibi_ui::PersonalDataClass::Email),
} }
```

- `fields::EMAIL.fact(value)` supplies the module's default title; for tenant-aware record titles, follow [Grid's label rendering](../grid/README.md#shared-label-rendering). Use `bilibi_grid::Field::record(fields::EMAIL)` in the Grid table. SQL source keys, protection and links stay in Grid.
- Use `fields::EMAIL.input(json!({"maxLength":254}))` for the corresponding operation property. Required fields, limits, null handling and record references stay with that operation.
- Declare closed choices with `RecordFieldType::Enum` and `.choices(...)`, or an operator list with `RecordFieldType::String` and `.picklist("owner.list")`. An operation may narrow closed choices, but cannot introduce another choice.
- Classify personal values with `PersonalDataClass`; `NonPersonal` means the owner reviewed the field. An absent class remains unknown, so adopting this vocabulary cannot enable oversight accidentally.
- Use `.path(...)`, `.slot(...)` and `.excluded(...)` for read presentation. A linked display can show a name while the write takes an integer ID. Collections and structured facts use `Array` or `Object` and remain excluded from scalar Grid columns.

The macro registers each named field under `RECORD_FIELDS`, with the declaring module and source location. Boot refuses duplicate or invalid vocabulary entries, unknown input references, properties with a different key, and conflicting labels, types, pick-lists or personal-data classes. Grid also refuses a direct record fact backed by an independent field declaration. Contract schemas expose the reference as `x-bilibi-field` and classification as `x-bilibi-personal-data`; neither grants access or changes owner validation.

See [Grid projections](../grid/README.md#detail-fields-become-columns) and the [input schema contract](../agent_api/README.md). Run `cargo run -p bilibi-web --example field-vocabulary` to exercise discovery and disagreement refusals without changing business data.

## Markdown

Use `Markdown::new(source)` for a reading view of untrusted plain-text Markdown; render it with `Html::render` like other typed components.

```rust
use bilibi_ui::{Html, Markdown};

let reading = Html::render(&Markdown::new(&stored_source))?;
// Pass stored_source itself to Field::value or InlineLongText for editing.
```

- **Syntax:** CommonMark paragraphs, headings (levels 1–6), emphasis/strong emphasis, ordered/unordered and nested lists, blockquotes, links (including reference links and autolinks), fenced/indented code and inline code. Soft line breaks follow ordinary paragraph layout; CommonMark hard breaks produce a line break.
- **Literal content:** raw HTML, image syntax and thematic breaks display as escaped text. Optional extensions (tables, task lists, strikethrough, footnotes, math) are disabled; their punctuation remains plain text under CommonMark rules. Code stays literal, without highlighting or execution.
- **Links:** only `http`, `https`, `mailto`, relative paths, query links and fragments become anchors. Unsafe links keep their readable labels without an anchor. Protocol-relative destinations, backslashes, whitespace and control characters are refused. Links open in the current tab; rendering never fetches destinations.
- **Trust boundary:** `pulldown-cmark` parses the source on the server. Base UI converts raw HTML to text, keeps images literal, checks destinations, then uses the parser's escaping HTML writer. Only that filtered output, held privately by `Markdown`, reaches the page; there is no template macro for Markdown. Domain code passes source into `Markdown`, never into `Html::raw` or a `safe` filter. No media, scripts, styles or browser hooks come from the source.
- **Source and editing:** store the original Markdown and pass it unchanged to the existing textarea/`InlineLongText`. The component borrows input during rendering and retains only the reading view; it does not normalize or save source. Owners retain their field limits, authorization and write operations. No editor toolbar or WYSIWYG is added.
- **Typography:** the shared `ui-markdown` rules reuse the compact type scale, link, ink, line and sunken code roles in both themes. No Domain CSS or JavaScript is needed.

The running specimen at `/assets/ui-components.html#specimen-markdown` pairs the reading view with an ordinary textarea and includes literal HTML, unsafe links, images and plain text.

## Wordmark and credential pages

`ui::wordmark` draws the [installation wordmark](../branding/README.md#where-it-shows).

- **Brand:** pass the `Brand` the host put on the layout (`ShellContext::brand`, `AuthLayout::brand`). `Brand::default()` is Bilibi's own. [Branding](../branding/README.md) owns the settings behind it; `Document` uses the same brand for the tab title, the tab icon and the accent.

- **Sizes:** `WordmarkSize::Sidebar` for the workspace sidebar header at menu-label scale. Use `WordmarkSize::Credential` above a credential card.
- **Link:** pass the home or dashboard address as `href`. The `label` says where it goes after the brand's name ("home", "dashboard") for assistive technology.
- **Font:** `static/fonts/lexend-wordmark.woff2` holds only the letters b, i and l. See [assets](assets/README.md#pinned-sources-and-licenses).
- **Credential pages:** `AuthLayout` wraps one card body with the wordmark. On sign-in, the installation owner's company (`LoginWorkspace`) appears below the wordmark; a missing company links to `/setup/platform-operator` and a failed lookup asks to try again. Card bodies use the macros in `templates/credential.html` (`heading`, `link`, `back`).

## Signed-in standalone reviews

Return `PageChrome::StandaloneReview` from a page operation that needs the signed-in credential layout instead of the workspace shell. Web keeps the normal route guard, session binding, CSRF and live transport, then `StandaloneReview` draws the wordmark and one review card. OAuth consent is the running use. The page supplies only the card body; it never draws its own logo or shell.

## Embedded application frames

Use `AppFrame` for a self-contained same-origin interactive document inside a Bilibi live page. The frame is stable across patches and loads its document after the bridge registers its listeners and the live client is available. The bridge in `assets/app_frame.js` translates its MCP Apps `tools/call`, `ui/open-link`, size and model-context messages into owner events. The page owns authentication and authorization, then handles each call through the existing operation contract; the frame adds no write path.

A module publishes a self-contained document under `/assets` by contributing one `PublicAsset` to `PUBLIC_ASSETS`. Paths are unique and must start with `/assets/`; give sensitive documents a narrow response Content Security Policy. The asset must not contain credentials. Use a contributed asset and `AppFrame` instead of adding a host router entry, copying the frame markup or writing a page-specific message bridge.

## Multi-select

`MultiSelect` is the one door for every multi-selection. In a form or dialog its list opens in the page flow and pushes what follows down; in a list toolbar (`data-filter-multi`) or an inline editor it floats. A press outside closes it on the click, not on the blur, so the first tap on a button below lands. For a local set of options (`.options(...)`), the control automatically shows a 0ms client-side filter box whenever the list exceeds `MultiSelect::SEARCH_THRESHOLD` (7 options) and hides it for short lists; checked options stay selected while hidden by a filter, and typed filter text survives live form patches. For a server-searched set of records, call `.server_search(search_event, pick_event, remove_event)` on the same `MultiSelect`. Supply selected `Choice`s separately from a bounded list of results; the control renders at most 50 hits. Any `Choice` may carry `.detail(...)` (drawn beside the name, or on a second line under it with `.detail_below()`, as a role's permission picker shows each permission's key) or be marked `.disabled(note, href)` with an optional safe local link shown beside the note. `.create("Create company", "create-company")` adds the trailing action. `.group("Companies")` on local options puts them under a heading. `.required()` marks the choice as required, adding the label's star and `aria-required` before the first submit. `.wrap_chips()` shows all selected chips; the default limits the row to one line and offers an overflow indicator (and expandable button in server-search mode) for the remaining chips.

In server-search mode, the owner handles the configured search event with `query`, pick and remove events with `value` (pick toggles that value), and the create event with `query`. A pick closes the result list and keeps focus in the box, so the list never stays over the controls below it (a dialog's actions); typing, an arrow key or a click on the field opens it again. With `.create(...)`, Enter with no highlighted row adds the typed name: it waits for that text's results, picks an existing choice of the same name (ignoring case) instead of creating it again, and the Add row is hidden while such a choice is chosen or listed. Adding empties the box at once; the text comes back if the reply adds no chip, so the owner refuses a name by leaving it out of `selected` and saying why with `.errors(...)`. The owner still validates and de-duplicates every create. Straight after an add, Enter on the empty box does not submit the surrounding form. Search is debounced 300 ms; results for an older query cannot be selected while the person types; the control compares the echoed query with the input ignoring surrounding spaces, so the owner may trim it. Keep selection in the mounted owner across searches, check each event against current authorization and availability, and recheck on save. The control posts selected values under its array name; the empty value denotes no selection. Bound the owner's query and database result count before rendering. The control never downloads or filters the full record set.

The Design Library’s Multi-select card exercises both local lists (above and below the 7-option search threshold) and a server-backed search on the mounted page. Source: [`src/forms.rs`](src/forms.rs), [`templates/forms.html`](templates/forms.html), and `MultiSelect` in [`assets/disclosure.js`](assets/disclosure.js).

## Charts

Use `Chart::new_with_display_values` when values have a stored decimal scale: pass owner-formatted strings indexed by series and category alongside the numeric values used for geometry. The Data table, mark titles and KPI use those strings; absent strings fall back to the numeric value. Missing numeric values remain gaps. `Chart::new` is suitable when the float itself is the intended display value. Pie and donut totals are calculated from numeric values and displayed to 15 significant digits.

Pass a category as `YYYY-MM-DD`, `Week of YYYY-MM-DD`, `Sep 2025` or an RFC3339 instant. Pass the viewer's mode and the company zone to `Chart::with_clock` (`company`, `local` or `utc`). `Chart::new` writes instants in UTC. `Chart::with_zone` writes them in that zone as the company mode. The chart writes `6 Nov 2026`. An instant is `7 Nov 2026, 00:00 +08` in `Asia/Kuala_Lumpur`, or `6 Nov 2026, 16:00 UTC` in UTC. When every value is a date, both texts sit on the axis and in the Data fold, on the same DateTime hook History uses, so the top bar can switch. A mix of an instant and another word stays shortened and does not take the hook on the axis. `local` is filled in by the browser. A calendar day stays on that day. Axis labels use `text-xs` (11 px) and the SVG keeps 1:1 user units without stretching: `ChartFit` (`assets/chart_fit.js`) sizes each axis chart to its container width, turning or thinning labels when needed and scrolling horizontally only when categories need more width than the container holds. A KPI card omits its subtitle when the series name matches the card title. Past the category cap a date axis windows to the latest values, while non-date categories keep the largest and group the rest into Other; pies and donuts past `MAX_SLICES` keep the largest seven plus Other, and series past `MAX_SERIES` keep the largest seven plus Other. A short caption names what is shown, and the Data table keeps every exact row and series. `MAX_CATEGORIES` is the one-series bar cap; a line fits more and grouped bars fit fewer, because each series needs its own bar.

## Icons

**Use one bare icon name in menus, templates and Rust callers**, such as `building-office-2`, `edit` or `bookmark-solid`.

```rust
let edit = bilibi_ui::Icon { name: "edit", class: "size-4" };
```

Templates call the shared `ui::icon` macro with the same name. Prefer a semantic action such as `edit` or `manage` for a familiar action. The Design Library’s Graphic page lists every accepted name and copies it to the clipboard.

| Name | SVG variant | Natural size |
| --- | --- | --- |
| `check-circle` | Outline | 24 px |
| `check-circle-solid` | Solid | 24 px |
| `check-circle-mini` | Solid mini | 20 px |
| `check-circle-micro` | Solid micro | 16 px |

The macro defaults to `size-4` (16 px); pass a size class to change it. If you supply classes without a size, the SVG keeps its natural size. Icons inherit `currentColor`; outline strokes stay at 1.5 units. Busy buttons use the same `arrow-path` SVG with their existing motion class.

`Icons` is the public catalogue facade; `Icons::is_known` asks whether a name resolves without the warning. Cargo embeds the vendored Heroicons and product SVGs at build time, preserving path fill and clip rules. Semantic action and shell mappings live in `assets/vendor/product-icons/catalog.json`. There are no runtime file reads, CSS masks, icon plugins or icon safelists.

**An unknown name renders `missing-icon`**, a neutral dashed box in the caller’s size and colour, and logs one warning per name. At boot the host checks every menu contribution and includes its module in the warning; later rendering does not repeat that warning. Multiple contributing modules each get their own diagnostic. Missing icons never stop boot or panic during rendering. Names are exact: a prefixed or misspelled name gets the placeholder.

## Shell feedback

Use `FlashGroup::success_link` with the saved record’s path when an action leaves someone on a list that may hide the new row. Only the success message becomes a link.

Theme and time-display saves use the shared flash UI through `feedback::local_flash_group`. Success dismisses after eight seconds; saving information and errors remain until replaced or dismissed. Browser-owned flashes dismiss locally without clearing the page’s server-owned flash. Stat-strip value labels use `ink-muted` so they remain readable in both themes.

## Form size

**Every live form shares a 1 MiB limit on its complete JSON event.** The browser measures UTF-8 bytes after JSON encoding, including the request ID. A larger event stays in the browser, keeps its draft and shows a persistent error flash. The host enforces the same limit before calling a page or panel.

- Match each field's `maxlength` to its owner's validation. Character limits are not byte limits: CJK commonly needs three UTF-8 bytes per character, and JSON escaping can need six bytes per UTF-16 code unit.
- Budget the whole form: all field names, values, selected arrays, hidden values and transport metadata. Leave headroom below `bilibi_ui::LIVE_EVENT_LIMIT`; two 10,000-character fields fit even when every code unit needs escaping.
- Existing Platform declarations, including Address's 10,000-character raw input, fit this budget. New repeating forms must bound their total content as well as each field. Use the shared file uploader for larger documents; never put file bytes into JSON.
- **A field's text limit belongs to its owner; read posted text with the checked extractors.** `params::form_values_checked(payload, form, limit)` and `params::string_values_checked(payload, limit)` return `Result<_, params::TooLong>`: a string over `limit` characters is an error, not an empty field. Pass `params::FIELD_LIMIT` (1,024) unless the owner allows more (Address 10,000, a saved query 100,000). Both read every posted field, so a document form may post all its lines in one event; the 1 MiB event limit is the only bound, and it refuses the whole event. Never put your own `.take(n)` on posted fields: it drops the lines after it while the page still shows their old values. Refuse the event with `.map_err(Error::refused)?` (`bilibi_database::Error::Refused`, shown as its message, nothing cleared) and the browser keeps the draft. Never skip the error with `if let Ok(…)` or `let Ok(…) else { return }`: the save then runs on the values the form was opened with (`./bilibi check rules` refuses it, in the Platform and in a mounted Domain or Extension). The owner's validation still reports each field's own, shorter limit on the field. The unchecked `params::form_values` and `params::string_values` have been removed. For period controls, follow the [DateTime event contract](../datetime/README.md). Code that reads `payload` keys directly keeps its own limits.
- Keep using `Form`, `Field` and the shared adapter. Forms, change events, hooks and mounted panels receive the same protection without a module-owned size check or script.

The constants and refusal copy live in [`src/live_transport.rs`](src/live_transport.rs). [Live pages](../../../docs/live-pages.md#transport) defines the server's additional socket cap and reconnect behaviour.

## Colour input

Use **`ColourInput` for a choice of named colours**. Each choice is a chip in that colour's banner surface, border and text colour, with the name inside.

Build it from the form's `Field` and the allowed choices:

```rust
use bilibi_ui::{ColourChoice, ColourInput, ColourRole, Field};

let colour = ColourInput::new(
    Field::named("banner_colour").label("Banner colour").value("info"),
    vec![
        ColourChoice::new("Use role colour", "", ColourRole::Info),
        ColourChoice::new("Blue", "info", ColourRole::Info),
        ColourChoice::new("Amber", "warning", ColourRole::Warning),
    ],
);
```

The label is what people read; the value is what the form submits. The owner supplies the default choice's actual colour. Render with `Html::render(&colour)` or `forms::colour_input(control=colour)`.

- `ColourRole` permits the status roles from `DESIGN.md`. The chip uses the same light and dark surface, border and text tokens as the banner, without inline styles or fixed colour values. `ColourInput` adds the default colour's name to the choice with an empty value, so "Use default" shows as "Use default (Blue)".
- The field label stays small inside the field. `Field` supplies the hint, errors, required and disabled state.
- Arrow keys, Home, End and typing a colour's name move through the list. Enter or Space selects; Escape cancels and Tab leaves the field. Each option keeps its plain name for screen readers.
- A native select owns the form value and reset behaviour. Without JavaScript, the named select remains available.

The source is [`src/colour.rs`](src/colour.rs), the macro is in [`templates/forms.html`](templates/forms.html), and the browser behaviour is `ColourInput` in [`assets/colour_input.js`](assets/colour_input.js). The running specimen at `/assets/ui-components.html#specimen-colours` includes inherited, invalid, disabled and required fields.

## Accent picker

Use **`AccentPicker` to choose the installation accent**.

```rust
use bilibi_ui::AccentPicker;

let picker = AccentPicker { id: "brand-accent", label: "Accent colour", event: "set_accent", value: brand.accent };
```

- **The picker** draws one button per `Accent`: a dot in that palette, its name and a tick on the one in effect (`aria-pressed`). A click raises `event` with the accent's stored value as `key`; the owner saves it and answers.
- **One palette source.** `data-accent-sample` gives a dot the steps that `data-accent` gives the page, so the picker uses no inline style or colour of its own.

The source is [`src/accent.rs`](src/accent.rs), the macro is in [`templates/components.html`](templates/components.html) and the look is `.ui-accent-*` in [`assets/css/theme.css`](assets/css/theme.css). The running specimen is `/assets/ui-components.html#specimen-accent`; [Branding's Brand page](../branding/README.md#change-it) is the running use.

## Worksheet saves

Set `Worksheet::revision` to the version of the displayed rows. The save event carries `rows` and the original `revision` as strings. Check that revision against the record before writing. If a reply went missing and the version moved, verify that the stored rows match before acknowledging a retry.

Return `("worksheet-save", json!({"id": sheet_id, "saved": saved}))` in that request’s `LiveBody.events`. Set `saved` to true only after commit or verification of the stored values. Return false with the reason on refusal. An absent result leaves the edits available to retry. The hook waits for this reply before sending newer edits or opening another page in place.

## Worksheet in a form

Use `Worksheet::in_form(id, field, columns, rows)` for rows that belong to a form which is not saved yet. The form's own button saves them with its other values.

Limits:

- **New records only.** Use it in a form with no stored version. An edit form of a saved record keeps the worksheet that saves by itself, with its `revision`.
- **No live updates.** An untouched sheet in a form does not follow the server's rows.
- **Rows stay after a save.** A re-render does not clear or replace them. After a successful save, leave the page or render the sheet under a new `id`.
- **No reload draft.** Rows are not kept over a reload.

```rust
use bilibi_ui::{params::string_values_checked, Worksheet, WorksheetRow};

let sheet = Worksheet::in_form("order-lines", "lines", columns, rows).max_rows(200);
// In the form's event. All the rows arrive as one field, far past `FIELD_LIMIT`.
let values = string_values_checked(payload, 64 * 1024)?;
let rows = values
    .get("lines")
    .and_then(|posted| WorksheetRow::parse_rows(posted))
    .ok_or_else(refused)?;
```

- **What is sent.** Nothing of its own, and the sheet never reads "Saved". The rows wait in a hidden field named `field`, as the same JSON text an autosave carries in `rows`: one object per row, a string per editable column, plus `_meta` when the row has any.
- **Everything else is the same.** Rows, Excel paste, undo, duplicate, delete, the keyboard and the totals work as in a worksheet that saves by itself.
- **Row limit.** `max_rows` sets how many rows the sheet holds (default 100). A paste that would pass it is refused whole.
- **Text limit.** Read the field with a limit that fits `max_rows` full rows; `FIELD_LIMIT` (1024 characters) holds only about 15.
- **A refused save.** On a live page the cells keep what the person typed. When the owner renders the form again, such as after a reload, pass the posted rows from `WorksheetRow::parse_rows` back as `rows`.
- **Check on the server.** Every value, the row count and `_meta` are untrusted browser input.
- **A form that follows changes.** A paste, an undo or a deleted row raises `change` on the hidden field, so a `data-change` form hears them like any typed value.

The running specimen is `/assets/ui-components.html#specimen-worksheet-form-card`. `examples/worksheet-locale-walkthrough.py` pastes 200 rows into a sheet in a form and checks that only the form field changes.

## Inline form cells

Use `InlineForm` when a read-first table cell needs a complete form, including secret inputs or 2FA, rather than a text fact's automatic save.

- Supply the displayed value, an owner-rendered `Form`, and the open and cancel events. Opening reports the cell's `key`.
- The owner holds `editing` and non-secret drafts, rechecks access on each save, and closes only after a successful write. Pass a refusal through `CommitStatus` so it remains beside the cell.
- Save and Enter submit the form. Cancel and Escape discard the draft. The shared hook focuses the editor on opening and returns focus to the value on closing.
- Keep secret plaintext out of the read value, hint and status. Use `SecretInput::stored` in the form.

Use `InlineSection` when a section's pencil sits in its heading and its editor replaces the facts below it (the Address Geographic location). Wrap the whole section, with the pencil as its first button, and supply `editing` and the cancel event. Escape raises the cancel event, Enter in a field submits the form, the first field takes focus on opening and the pencil on closing. An Escape a field already used, such as closing an open list, does not cancel the editor.

Source: [`src/inline.rs`](src/inline.rs), [`templates/inline.html`](templates/inline.html), and the hooks in [`assets/inline.js`](assets/inline.js). `InlineField` supports native text and date inputs; use `.input_type("date")` with `.display_value(...)` to keep the canonical editor value separate from read text. Date facts commit when the date changes. Use `InlinePicker` for a read-first record fact whose choices are searched on the server (such as a company's parent company; a time zone fact uses [`TimeZoneField`](#time-zone-field)): it opens the shared `Combobox` inside the fact box with no second label or Change button, clears via the combobox's clear icon, and cancels on Escape or focus leaving (`InlinePicker` in [`assets/hooks.js`](assets/hooks.js)). The Design Library includes reading and refused-editor states; `/system/settings` exercises the live lifecycle.

## Inline 2FA code

A protected form uses `StepUpCode` (`templates/forms.html` `step_up_code`, `src/step_up_code.rs`). The label is "2FA required". Six boxes follow it. The `StepUpCode` hook advances on a digit, moves with the arrows and Backspace, fills every box from a pasted code, and accepts the browser's one-time-code autofill. The boxes write one value into `step_up_code`. Without JavaScript that input is the visible field. Each box is "Digit N of 6". A refused code sets `data-invalid`, clears the boxes, focuses the first, and shows one line under them. More than one method passed to it adds a method select named `step_up_method`; a single one is sent under the same name as a hidden field, so the check knows which method the code is for. No method enrolled shows "Set up 2FA". Viewing as someone else shows one line and no boxes.

Render it from `StepUp::inline_prompt`, which says whether to hide it or show the code, setup, or unavailable slot (`StepUpSlot::render`). When it hides, how to present the posted value and how to map a refusal are in the [Step-up contract](../step_up/README.md). The Design Library shows the normal and error states at `/system/design-library` (anchor `component-step-up-code`). The specimen is `/assets/ui-components.html#specimen-step-up-code`.

`ProofInput` inside `StepUp` remains for a factor-method specimen. New protected forms use `StepUpCode`. Neither component starts a challenge. The owner still calls `require`.

## Typed confirmation

**Only for a deletion nothing can undo: a person types "permanently delete <name>" before the button works.** Anything that can be restored, archived or reinstalled with its data intact keeps `ConfirmDialog::destructive`.

```rust
let phrase = bilibi_tenancy::deletion_phrase(name);
ConfirmDialog { /* consequence, detail, confirm, events */ }
    .typed(&ConfirmPhrase::new("item-phrase", phrase).error(&self.phrase_error))?;
// or `.typed_with_key(..., &key)` when the submit also carries a versioned record key
// on confirm_event, which is the dialog form's submit
let scope = request.scope.clone().presenting_deletion_phrase(ConfirmPhrase::posted(event));
// in the owner, where it deletes, before any 2FA check
scope.confirm_deletion(name)?;
```

- **The owner's `confirm_deletion` is the check.** It refuses a phrase that does not match, and refuses anyone but a person in the browser: an AI connection, its review cards, a job and a system principal can never confirm. The `ConfirmPhrase` hook only keeps the submit button off until the text matches.
- Letter case, spacing and curly quotes make no difference.
- Never fill the box from the server, and never put the phrase in an operation's input, an address or a log.
- A form of its own (the approval dialog) renders `ConfirmPhrase` in its body. A deletion decided by approval declares [`permanent_deletion`](../workflow/README.md#approving-a-permanent-deletion) and gets all of this.

Try it on the Design Library's **Typed confirmation** card (Administration › System › Design Library › Components).

## 2FA proof input

`ProofInput` is the method specimen: one `CodeInput` per enrolled method, or a selector when several are enrolled. The [Step-up provider contract](../step_up/README.md#provider) owns registration, challenge starts and verification. The specimen at `/assets/ui-components.html#specimen-factor-proof` shows six-digit and eight-character methods.

## Browser location

Use **`LocationAction` to ask the browser where the person is** before an event that needs it (clocking in, a site visit): one button, no page-owned script.

```rust
use bilibi_ui::{ButtonVariant, LocationAction, LocationReport};

let clock_in = LocationAction::new("clock-in", "clock", "Clock in")
    .variant(ButtonVariant::Primary)
    .value("clock_type", "in")
    .sending("Recording clock event…");
```

Render with `Html::render(&clock_in)` or `forms::location_action(control=clock_in)`. On click the button shows "Finding your location…" while the browser locates, then raises `clock` with `clock_type`, `latitude`, `longitude` and `accuracy`, or with `outcome` `permission_denied`, `unavailable` or `insecure_context`. Decode the event with `LocationReport::from_event` and show `LocationReport::refusal` for a report without a position, adding what the person can do instead on that page. The contract is in [`docs/live-pages.md`](../../../docs/live-pages.md#browser-location); the Design Library's Browser location card is the running specimen.

## Day tiles

A work calendar's resolved day is a `DayTile` (Belimbing's `x-ui.day-tile`): the date as shown, its `DayKind` (`Working`, `Rest`, `Off`, `Holiday`) as a tint and as a word, and plain `lines` such as opening hours or a holiday's name. `description` is the whole day in words for the tooltip and for assistive technology, so the tint is never the only signal. `DayMonth` lays whole weeks of tiles under `WEEKDAYS`, Monday first, as a table that scrolls sideways inside its card when narrower than seven tiles; on a phone (below `sm`) it becomes a list of the month's own dates, each after its weekday. A neighbouring month's date is `outside`: dimmed in the grid, left out of the list. `today` marks the current date (its number on the action colour, `aria-current="date"`), as `Calendar` marks it. A Domain's roster or leave calendar maps its own day type onto `DayKind` and reuses both. The tints are the `day-*` colour roles (`DESIGN.md`); the running specimen is `/assets/ui-components.html#specimen-day-tiles`.

## Calendar

`Calendar` (`src/calendar.rs`, `templates/calendar.html`, hook `Calendar` in `assets/calendar.js`) draws a Domain's records on a day, week, month, agenda, year or shared view (one column per person or resource) without the Domain owning any markup, CSS or JavaScript. The component never writes; the owner does. The running owner is `apps/web/examples/schedule-reference.rs`, and the specimens are at `/assets/ui-components.html#specimen-calendars`.

The owner's side, in order:

1. **State.** `CalendarState::parse(query, today, &lanes)` reads `view`, `date` and `lanes` from the address; return `state.to_params()` as `LiveBody.query` so a reload and a shared link reopen the same view. Take `today` and the zone from `bilibi_datetime::Clock::resolve`, and set `Calendar::follows_browser_zone` when the display mode is `local`, so the page receives `browser_timezone`.
2. **Read the visible range only.** `state.range(zone)` is the half-open UTC range, `state.shown_lanes(&offered)` the lanes of a shared view (at most `MAX_LANES`, 20). Read from your own facade with the sealed scope. Pass up to `MAX_ITEMS` (500) items; one more and the calendar says "The result set exceeds the display limit. Narrow the filter." instead of drawing.
3. **Describe each record.** `CalendarItem::timed(id, title, start, end)` takes instants, `CalendarItem::all_day(id, title, first, last)` takes dates. `.kind(word, tone)` names the kind in words and picks a `cat-1..8` data colour (never a status colour); `.lane(key)` places it in a shared view; `.href(page)` makes the title a link. Call `.movable(version)` (and `.resizable()` for a timed one) **only when the viewer holds the update capability**: an item that is not movable has no drag handle and no Move action, and nothing else hides them.
4. **Handle the four events.** `calendar::MOVE` (a drop or a resize) and `calendar::MOVE_SUBMIT` (the Move dialog) decode with `CalendarMove::from_event(event, zone)` into one `CalendarMove { id, version, when, lane }`: a wall-clock date and minute in the display zone, resolved with the zone's own rules, so a move across a daylight-saving change keeps its wall-clock time (a time in the gap becomes the first valid instant, one in the fold the earlier). The `Err` is a sentence to show. `calendar::MOVE_OPEN` carries the item to open in the dialog (`calendar::item_id`); set `Calendar::moving` and capture the opening zone in `Calendar::move_timezone`. Use that same zone when decoding `MOVE_SUBMIT`, and clear the move state on `calendar::MOVE_CANCEL`. For drops and resizes, check that the event’s `timezone` still matches the resolved calendar zone before decoding. Keep an `Err` of the dialog in `Calendar::move_errors`.
5. **Write through your own operation.** Pass the `CalendarMove` and its `version` to the facade that rechecks the capability and the version inside its `MutationBoundary` and refuses a stale one. Show the result in `Calendar::notice` as a `(StatusKind, Html)` pair. Use `StatusKind::Success` or `StatusKind::Error` and write a message for the person using the calendar. Keep lower-module error text out of the notice. For a notice with a time, include the shared timestamp markup. A refusal must not be an `Error::Forbidden` or `Error::Internal`, which the transport treats as fatal. Re-read after every event: the browser never moves an item itself, so a refused move leaves the item where the server drew it.

6. **Optional: create from a free slot.** Set `Calendar::creatable` only for a viewer who may create the record. A click or a drag down a free time column (a tap on touch), and a click, a tap or Enter on an empty day cell, raise `calendar::SLOT`; check that the event’s `timezone` still matches the resolved calendar zone, then decode it with `CalendarSlot::from_event(event, zone)` (`when` is `Timed` for a time column, a one-date `AllDay` for a day) and open your own create dialog with the time filled in. The create itself goes through your own create operation, as every other key to that door does. A phone draws no free time to tap: if your page draws add buttons above the calendar, also set `Calendar::add_above`, and the phone hint points to them; without it a phone shows no create hint.
7. **Optional: focus the time grid.** Set `Calendar::focus_hour` to the relevant hour (0–23) in the display zone to open a scrollable day, week or shared grid around it. The day headings stay visible, and live updates in the same range keep the reader’s scroll position.
8. **Optional: mark late and soon.** `CalendarItem::urgency(Some(Urgency::Overdue | Urgency::Imminent))` (and `BoardCard::urgency`) tints the item's box and writes "Overdue" or "Due soon" beside its time (a day or week box too short for a second line shows only its title, with these in the tooltip); the owner decides which items qualify and the window. Never use it as the kind colour.

The year view draws twelve small months: each day shows how many items fall on it (with a `!` and the danger colour when one is overdue) and links to that day's view; the month's name links to the month. **Give it `Calendar::day_totals`** (one `DayTotal { date, count, late }` per day that holds something, from one grouped count in your own facade under the same rule as the items) so a year is right however many items it holds; the year is then drawn from the totals and needs no items. Without `day_totals` it counts `items`, which is right only while the year stays under the 500-item bound.

`Calendar::day_marks` puts a `DayKind` tint and word on a week or month cell (the same colours as `DayTile`). Snap is 15 minutes (`snap_minutes` 5, 10, 15, 30 or 60). Positions are classes on a grid of five-minute rows, never a `style` attribute.

Below `md` the grids become an agenda list with the same items and the same Move action. Drag is off on coarse pointers; "Move…" opens the dialog, and is shown when a keyboard reaches it. The month view is a `grid` with arrow keys between days. A timed item that runs past midnight is drawn in each day it touches, and only the part holding its start can be dragged.

**Agenda** (`CalendarView::Agenda`) is that same chronological list at every width: the month's days, each with its items, for a reader who wants the sequence rather than the grid. **The mini month** (`nav aria-label="Mini month"`) sits beside every grid view except Year: one month of days, each linking to its date in the current view, with the previous and next month arrows, a dot on a day that holds something (from `items`, or `day_totals` when the owner gives them), and the today ring. It is hidden below `md`.

**Keyboard shortcuts** are scoped to the calendar: when the focus is in the calendar, or nowhere in particular (after a click on an empty part of a page that has one calendar), and no text field or open dialog holds it, `D`/`W`/`M`/`A` choose the view, `T` goes to today, the left and right arrows step the range and `?` toggles the legend. The legend stays open across the calendar's live updates until it is closed. They activate the same links the toolbar draws, so every shortcut has its visible control. The grid keeps its own keys (arrows between month days, Enter to create), and a text field or dialog keeps every key.

## Board

`Board` (`src/board.rs`, `templates/board.html`, hook `Board` in `assets/board.js`) draws a Domain's records as cards in columns by a status, without the Domain owning any markup, CSS or JavaScript. Like the calendar it never writes; the owner does. The running owner is the `/schedule-reference/board` route of `apps/web/examples/schedule-reference.rs`, and the specimens are at `/assets/ui-components.html#specimen-boards`.

The owner's side, in order:

1. **Columns and the address.** `BoardColumn::new(key, label, total)` carries the column's true `total` (what the heading shows), and `.closed()` marks a status that cannot receive a card. `BoardState::parse(query, &columns)` reads `column` (the column a phone shows); keep the state in the mounted page and call `read_column` on `LiveInput::Params`, so "Show more" survives a Back. The board's filters live in the owner's own `ListState` (`Board::query` carries them into the column switcher's links).
2. **Read a bounded page of each column.** `BoardState::limit(column)` is how many cards to read for it (50, plus 50 for each "Show more"); read from your own facade with the sealed scope. A column with more cards than it shows has a "Show more" button that raises `board::MORE`; answer it with `board::column_key(event)` and `BoardState::show_more`.
3. **Describe each card.** `BoardCard::new(id, column, title)` with up to three fact lines and `.href(page)`. Use `.fact(text)` for plain text or `.fact_html(html)` for shared markup such as a timestamp. Call `.movable(version, targets)` **only when the viewer holds the update capability**, with `targets` the columns this person may move it to (for a workflow subject, the statuses its edges allow them): a card without targets has no drag handle and no Move action, and other columns are not drop targets. The targets are a hint; the operation decides again.
4. **Handle the events.** `board::MOVE` (a drop) and `board::MOVE_SUBMIT` (the Move dialog) decode with `BoardMove::from_event(event)` into `{ id, version, from, to }`. `board::MOVE_OPEN` names the card to open in the dialog (`board::card_id`); set `Board::moving`, and clear it on `board::MOVE_CANCEL`. Keep an `Err` of the dialog in `Board::move_errors`.
5. **Write through your own operation.** Pass the `BoardMove` to the facade that rechecks the capability, the version, that the record is still in `from`, and the edge to `to`, inside its `MutationBoundary`. Show the result in `Board::notice` (`StatusKind::Success`, or `Error` with the owner's own message); a refusal must not be an `Error::Forbidden` or `Error::Internal`, which the transport treats as fatal. Re-read after every event: the browser never moves a card itself, so a refused or stale move leaves the card where the server drew it.

Below `md` the board shows one column at a time with a column switcher whose links patch `column` into the address. Drag is off on coarse pointers; "Move…" opens the dialog, and is shown when a keyboard reaches it. Sorting within a column, swimlanes, work-in-progress limits and grouping several statuses into one column are not part of the board.

## Record references

`RelatedRecord` (a named pill through `RecordLink`, or unavailable) and `RecordPicker` (a server-driven combobox inside the owner's live `Form`) show and choose a reference to another module's record. Base Records resolves names and hits with the reader's permissions; this crate only draws them: [`../records/README.md`](../records/README.md). The picker shares the `Combobox` dropdown and keyboard controls, while typing still posts the search field after a 300 ms debounce. Hits show the record name. `PickerHit::kind_label` is empty when returned matches have one kind, or a singular noun when matches span several kinds. A picker that is a record page's fact (saving a pick or clear at once) uses `in_fact()`: its label is for screen readers and its clear button says Remove. Several pickers on one page share fixed pick and clear events and tell them apart with `key(field)`, sent as `key`. For a picker inside a `data-change` form, pass a field to `form_choice(field)` with the current `kind:id` or an empty value. Picking or clearing updates the hidden input and sends a form change. A picker with its own pick event raises that event alone for a pick: the form's change is not also sent for the query typed to find the record, and typing in the box again sends the search as before. Use `hint(text)` to show guidance before and after selection. A field the form needs uses `required()`: its label shows the required star both while searching and once a record is chosen, and the search box is `required`.

Set `PickerHit::instant` from the reader’s `DisplayContext::render` when a hit needs a timestamp. It appears on its own line below the name, so a truncated name leaves the timestamp visible. The timestamp follows the reader’s time display, including device-local time. Use `detail_below()` to place `PickerHit::kind_label` on a second muted line instead of inline, and `open_on_focus()` to open the dropdown with initial hits as soon as the search box takes focus.

For server-searched inline facts, Escape cancels the `InlinePicker` even while results are open and returns focus to its pencil.

## Coded fields

Use `CountryField::load(geo, db).await?`, `CurrencyField::choices(&current)` or `LocaleField::choices()` from the catalogue owner. Each returns a `CodedField`. Use `.in_form(id, name, label).value(code)` for a searchable `Combobox` or `.inline(field)?` with an `InlineField` holding the saved code for an `InlineChoice`. Both show the catalogue label and post the code. If a saved inline code is absent from the catalogue, the fact uses the field's display value. The record owner validates the code on save.

For staff assignments use [StaffInlinePicker](../../core/user/README.md#staff-choice).

## Time zone field

`TimeZoneField` is the one field for an IANA time zone; a page never lists the zones itself. Source: [`src/time_zone.rs`](src/time_zone.rs).

- **Search on the server.** Typing posts `{form}[{key}_search]`; answer with `bilibi_datetime::timezone_hits(query, current)` (at most 20 zones, each with its UTC offset now), so the page never carries the ~600 zones.
- **In a form** (a create dialog): `in_form(errors)` draws a `RecordPicker` with `form_choice`. A pick fills the hidden `{form}[{key}]` and sends the form's change; the zone then shows with its offset beside Change. Add `hint` and `required` on the returned picker.
- **As a record fact** that saves at once: `fact(TimeZoneFact { .. })` draws an `InlinePicker`; a pick raises its pick event with `record=<zone>`. Core Company's Time zone fact is the running owner.
- **Check on save.** A hit raises the bare zone name; the owner still validates it with `bilibi_datetime::valid_timezone`.
- Pass the held zone with `chosen(zone, offset)`, the offset from `bilibi_datetime::utc_offset_label`.

## File preview

**Show a file in place with `FilePreview { id, src, title }`** (an image, PDF or plain text in a same-origin frame), never a hand-written `<iframe>`, `<img>` or `<embed>` of your own.

- `src` is a route the owner contributes under `DOWNLOADS` and answers with `FileBody::preview(bytes, content_type, filename)`, behind the same authorization and audit as its download. `preview` returns `None` for anything but PNG, JPEG, GIF, WebP, PDF and plain text (`FileBody::PREVIEW_TYPES`, `FileBody::previewable` for deciding whether to offer one), and the route answers not found: the shared contract refuses an SVG or HTML upload, not each owner's own list. The inline policy forbids scripts and framing by another origin.
- The frame adds no write path and no second way to the bytes. Put it in a `Modal` with a Download link beside it; Close and Escape are the modal's.
- Give it a stable `id` (the live patcher keys an iframe by it). The component specimen's File preview card is the running example; Documents' list preview is its first owner.

### A file just chosen, before it is saved

**Show it beside the form with `BesideUpload { id, preview, body }`**, where `preview` is `uploads.preview("<input name>", "<id>")` and `body` is the form.

- The browser draws the file from its own copy as soon as the server accepts the choice. No route serves an unsaved file. For a background read, use [`UploadEntry::share`](../../../docs/live-pages.md#file-uploads) so the same buffer stays within the upload budget until the reader releases it.
- From 1024 px the file sits left of the form and stays in view while the form scrolls. On anything narrower it is one line above the form, always in reach, with **Show file** and **Open**.
- It shows a PDF, PNG, JPEG, GIF or WebP, told by the file's first bytes and never by its name or claimed type. Any other file says it has no preview and still uploads.
- Render `BesideUpload` with `preview: None` too, so choosing a file does not rebuild the form. In a dialog, use `ModalWidth::Document` while there is a preview and the form's own width otherwise.
- The staff site's Content Security Policy allows `blob:` for images and frames for this alone. The public site's does not, so the component is for staff pages.

## Received mail

**Show received mail HTML with `MailFrame::new(id, title, html)`**, never `Html::raw`. `html` is `bilibi_mail::sanitise_html` output, with `cid:` images rewritten by `bilibi_mail::inline_images` (see [Mail](../mail/README.md#received-html)).

- The document is escaped into an `<iframe sandbox srcdoc>`; the sandbox only lets a clicked link open in a new tab, so no script, form or same-origin access.
- The frame keeps the page's CSP and adds its own: images only from `data:`, nothing fetched from elsewhere. Inline `style` attributes are not applied; `/assets/mail-frame.css` gives a paper surface in both themes.
- Give it a stable `id` (the live patcher keys an iframe by it). The component specimen's Received mail card is the running example.

## Where to go next


## MessageThread and MentionInput

`MessageThread` (`src/chat.rs`, `templates/message_thread.html`) renders a paged chronological slice of `ThreadMessage` items with author, metadata, an optional `about` record pill, escaped `status_badge` and `when` (`Html`), plain-text body, optional failure reason, an `EmptyState` when empty, and optional `earlier_href` / `latest_href` navigation links (`<nav aria-label="Message history">`). The owning page parses its cursor query parameter on load and in `LiveInput::Params`, authorizes the viewer before querying, and bounds each slice.

`MentionInput` (`src/chat.rs`, `templates/mention_input.html`) owns the `ChatMention` hook container, handle chips, ARIA listbox (`role="listbox"`, container-prefixed option IDs and `aria-activedescendant`), and textarea form (`Field` with its default-recipient guidance in `Field::hint`). Callers pass typed `choices: Vec<MentionChoice>` once; `MentionInput::handles_json` serializes them for the hook. The owning page rechecks authority, target handle eligibility, and message bounds on submit.

## Softphone

`Softphone` renders a Domain-owned call projection: its last confirmed `CallPhase`, separate `PhoneHealth`, caller, action availability and an escaped `Html` screen-pop. Omit actions the actor cannot use; supply an unavailable reason for a temporarily disabled supported action. The shared control sends the enclosing page or panel its event with `action` and an opaque `version`. The owner binds the call in mounted state, checks the actor, current version and action again, and renders only an authoritative response. It owns transfer and conference inputs, provider I/O and the refusal text. Phone unavailability disables controls while preserving the last call phase and the rest of the page. On reconnect the owner reloads a scoped projection; event wakes are hints and must not be treated as ordered state.

The disposable `softphone-walkthrough` web example is a fake source for manual browser verification; it is not registered by the production application. Its state and action controls exercise the live transport without a phone system.

Several-choice inline editors preserve held code order and append new selections in tick order; opening and leaving an untouched editor sends no write. Contact and Company create forms preserve held order across redraws; selections added within one form event follow checkbox option order.

## Tenant field labels

The host scopes `FieldLabels` to each render; shared form controls and `ListColumns` apply the tenant word at that boundary. The context never survives a render or crosses tenants. UI has no dependency on Grid or the database, and a render without a tenant context uses the owner's default word.

A `Combobox` draws a choice's `detail` after its name; `detail_below()` draws it smaller on a second line in the list and leaves it out of the closed box, while still searching it. `Choice::group(heading)` puts consecutive choices under a heading in the list, such as the currencies already used first; each option names its heading for a screen reader, a heading hides while typing leaves its group empty, and a list whose choices share one group shows no heading.

A page that repeats the same `Combobox` choices in many rows renders them once with `OptionList::new(id, choices)` and points each control at it with `Combobox::options_from(id)` (or `CodedField::options_from(id)` for a catalogue field). The combobox hook copies the shared rows into its own listbox when it opens and drops them when it closes, so a live update to the shared list reaches the next open. The closed control, its label, its detail and its empty state still come from the control's own choices, and a page with one combobox keeps rendering its options in place.

`BuiltinColumn`, `Field`, `Combobox`, `RestrictedField` and `ToolbarControl` accept `grid_field("table.field")`, keeping the field identity separate from the column slot, filter key, input name or DOM ID; a filter applies the tenant word to its label and its chip. `ListColumns::mount` and `projection` default to `list_id.column_id`; declare an explicit identity when those names differ from Grid. `RecordField::builtin` supplies its registered vocabulary identity, which [Grid resolves through the declared column path](../grid/README.md#shared-label-rendering). Composite display columns without a single Grid field keep their owner's label.

### Keeping a live entry page open

Use `Button::in_new_tab()` or `ui::button(new_tab=true)` for a link to a document that must leave the live page open. Downloads still save the file.

For a single product code box, give the text input `data-scan` and the change form `submit_event` and `keep_draft=true`. Enter queues each code independently and clears the box for the next one. Return the query as the field value for an unmatched search. Use this only for repeatable edits to a draft, never to commit a purchase or payment.
