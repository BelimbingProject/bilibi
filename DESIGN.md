---
version: stable
name: Bilibi
description: UI design reference for Bilibi.
---

# DESIGN.md

Bilibi is warm, compact workflow software for long operational sessions. This file is the UI design reference. Architecture lives in [`docs/architecture/`](docs/architecture/README.md). Agents also read `AGENTS.md`.

- **Parent:** Belimbing (Laravel) gives the business meaning.
- **Status marks:** *built* means the code exists and was checked. *planned* means it is not built yet.
- **Authority:** where this file and the code differ, the code wins. Fix this file.

## Overview

Professional, compact, warm, trustworthy. Dense enough for operations, calm enough for judgment.

- The interface is the brand. It is not a marketing site and not generic enterprise gray.
- Less, but better. Every surface, label and control must earn its place.

## Joy bar

A feature is done when a first-time person, or their AI, finishes the real task faster and more easily than with a spreadsheet or traditional software, and then leaves. Passing CI does not prove it.

- **Count the friction.** Walk the task and count the steps, dead ends, waits and unclear messages. Every one you remove is part of the work.
- **Some defects block a merge,** including a refusal, gate, check or confirmation that stops no real risk, and an ugly or inconsistent page: see [`AGENTS.md`](AGENTS.md#productivity-and-joy-are-held-as-strictly-as-security).
- **Prove it from a fresh start.** Run each key journey end to end in a new tenant with realistic, messy data (blank fields, duplicates, odd spellings, a real import file), not only with prepared fixtures.

## Principles

**One thing one door, one door many keys.**

**One thing one door.** Each kind of record has one list and, when needed, one record page, reached from one menu item. If a record page would only edit one field, edit that field in place in the list instead. Its stages (draft, waiting for approval, posted, rejected, archived) and its sources (typed in, imported, created by another module) are columns and filters on that list, never separate pages or menu items. One action creates it ("+ Journal"), wherever it is started. Views of one subject are tabs on its one page, not sub-items in the menu: Currencies is one menu item with Base currency and Exchange rates tabs. Approvals may also surface in a shared queue such as "Waiting for my approval", but that queue links back to the record's one home.

*Example:* journals. Posted entries and manual journals waiting for approval are one Journals list with a status filter, not "Journal entries" and "Manual journals".

**One door many keys.** Inside that door, people can reach the same action in several ways: the button on the list, a row action from another list ("Add as customer" on Contacts or Companies), multi-select, drag and drop between tiles, the keyboard, or their AI assistant. Every way runs the same operation, with the same permission checks, preview, rules and history, so no way is more powerful or less safe than another.

*Example:* adding customers. "+ Customer" with the multi-select, "Add as customer" on a contact or company, dragging rows onto the Customers tile, or asking the AI assistant all end in the one add-customer operation.

## Character

*Ledger geometry:* compact scale, hairline rules, tabular numerals, warm stone base.

- Controls use `rounded-md`. Surfaces use `rounded-xl`.
- The accent marks orientation only: card top edge, active navigation, selection, unseen markers. Accent colours never report status.
- Font: Instrument Sans, vendored locally (SIL OFL). No remote font requests.
- **Default wordmark:** the mark, then "bilibi" in lowercase Lexend SemiBold (600), on one line. Use the shared `wordmark` macro on credential pages and at the top of the workspace sidebar (at the menu-label scale). Capitalise "Bilibi" when using the default product name outside the wordmark. No other text uses Lexend: the vendored file holds only the letters b, i and l (SIL OFL, `OFL-Lexend.txt`). A tenant's portal shows its own title in the interface font, never the wordmark.
- **Adopter brand:** use the shared wordmark and the installation accent. The account menu footer is small and muted. See [Branding](apps/base/branding/README.md#where-it-shows).
- Tailwind CSS 4.3.0 builds one generated stylesheet, embedded by Cargo. Commit its sources only; Node is needed on build machines.

## Tokens

Use semantic roles. Never use arbitrary colors. Values live in `apps/base/ui/assets/css/theme.css`.

| Role | Meaning |
| --- | --- |
| `canvas`, `surface`, `surface-sidebar`, `surface-sunken` | Warm stone base. Sunken is for table headers and code |
| `ink`, `ink-muted`, `ink-subtle`, `ink-faint`, `link`, `muted` | Text hierarchy. Links stay stronger than muted text. `ink-faint` is the quietest text and still 4.5:1 on white, the sidebar and a sunken row |
| `line`, `high-contrast-line`, `low-contrast-line` | Structural lines, ordered by contrast. They separate regions; they do not identify a control |
| `control-line` | Canonical subdued border (`var(--color-line)`) for every input element and secondary button. Do not use `border-high-contrast-line` or any other border style on inputs |
| `focus` | Single keyboard focus indicator: 2 px offset outline on buttons/links, and a single crisp focus border (`outline: none; box-shadow: none`) on all text inputs, selects, textareas, and multi-selects — never double boxes or outer halos |
| `action`, `action-hover`, `action-ink` | Primary buttons and page headings |
| `brand`, `brand-strong`, `brand-surface`, `brand-ink` | Orientation accent. `brand-strong` is the marker (caret, active bar). Small text on the accent, including a section name, uses `brand-ink` |
| `success`, `info`, `warning`, `danger` | Honest status, each with `-surface`, `-line`, `-ink` |
| `scale-1..5`, `cat-1..8` | Data colour for ordered and categorical values. Never read as status. Charts take `cat-1..8` in series order |
| `day-rest`, `day-off`, `day-holiday`, each with `-ink` | A work calendar's non-working days, as quiet tints. A working day stays on `surface`. Never read as status |

- Light and dark themes share the same roles.
- Declare `color-scheme` on `:root` for light, system dark and explicit dark, independent of accent, so scrollbars and native controls match the theme.
- Success and info announce politely. Warning and error announce as an alert.

## Components

Reuse the shared macros and typed models. Do not hand-write markup or copy classes.

| Need | Use | Source |
| --- | --- | --- |
| Page, card, section, stack, cluster, narrowing, removable, button, badge, icon, progress bar (`ProgressBar`) | `templates/components.html` and `src/components.rs` | `apps/base/ui` |
| The brand at the top of the sidebar and on credential pages: the installation's own logo and name, or the Bilibi name beside its mark | `wordmark` over the host's `Brand`, sized by `WordmarkSize` | `apps/base/ui`, `apps/base/branding` |
| The installation accent as a choice | `AccentPicker` (`accent_picker` in `templates/components.html`, `src/accent.rs`) | `apps/base/ui` |
| A secondary or rarely used part of a page as a card whose whole header row opens and closes it ("Move to a new phone?") | `ExpandableCard` and `expandable_card` in `templates/components.html`; contract in `apps/base/ui/README.md` | `apps/base/ui` |
| Company mark or account picture with a fixed-size fallback | `IdentityImage` and `identity_image` | `apps/base/ui` |
| Form control | `templates/forms.html` and `src/forms.rs` | `apps/base/ui` |
| Form layout (`form`, `section`, `fields`, `field_row`, `control_group`) | `templates/forms.html` | `apps/base/ui` |
| Flash, alert, panel notice | `templates/feedback.html` and `src/feedback.rs` | `apps/base/ui` |
| Modal, confirmation | `templates/dialog.html` | `apps/base/ui` |
| Typed confirmation of a deletion nothing can undo | `ConfirmDialog::typed` and `ConfirmPhrase` in `src/confirm_phrase.rs` | `apps/base/ui` |
| Tabs | `templates/tabs.html` | `apps/base/ui` |
| Inline edit | `templates/inline.html` and `src/inline.rs` | `apps/base/ui` |
| List and table | `templates/lists.html`, `flex_table.html` | `apps/base/ui` |
| Chart (KPI, bar, stacked bar, line, pie, donut); `Chart::drill` makes bars and slices raise a page event, with the Data table as the keyboard route | `templates/chart.html` and `src/chart.rs` (`Chart`, `ChartKind`, `Series`) | `apps/base/ui` |
| A resolved day (working, rest, off, holiday) and a month of them, Monday first | `day_tile` and `day_month` in `templates/components.html`, through `DayTile`, `DayMonth` and `DayKind` in `src/components.rs` | `apps/base/ui` |
| Calendar (day, week, month, agenda and shared views of records with a start and end; a mini month beside it; scoped keyboard shortcuts; drag to move, drag the edge to resize, Move… for keyboard and touch) | `templates/calendar.html` and `src/calendar.rs` (`Calendar`, `CalendarState`, `CalendarItem`, `CalendarMove`); owner contract in `apps/base/ui/README.md` | `apps/base/ui` |
| Safe Markdown reading view beside the existing plain-text textarea | `Markdown` in `src/markdown.rs`; syntax and trust boundary in `apps/base/ui/README.md` | `apps/base/ui` |
| File preview (an image, PDF or plain text from the owner's own authorized route, in a modal) | `file_preview` in `templates/components.html`, through `FilePreview` in `src/file_preview.rs`, served with `FileBody::preview` | `apps/base/ui` |
| Chosen file beside its form (a PDF or photo the person types from, shown before anything is saved) | `beside_upload` in `templates/forms.html`, through `BesideUpload` and `Uploads::preview` in `src/upload/preview.rs` | `apps/base/ui` |
| Read-only contributed key facts at the top of a record | `RecordFacts`, gathered through `base/ports` | `apps/base/ui` |
| Status board (columns by a status, cards dragged between them; Move… for keyboard and touch) | `templates/board.html` and `src/board.rs` (`Board`, `BoardState`, `BoardCard`, `BoardMove`); owner contract in `apps/base/ui/README.md` | `apps/base/ui` |
| Message thread and `@handle` mention composer (chronological messages with status badges, failure reasons, earlier/latest history links, handle chips, and ARIA listbox autocomplete) | `templates/message_thread.html`, `templates/mention_input.html`, and `src/chat.rs` (`MessageThread`, `ThreadMessage`, `MentionInput`, `MentionChoice`); owner contract in `apps/base/ui/README.md` | `apps/base/ui` |

- Name variants through the enums (`ButtonVariant`, `BadgeKind`, `PageVariant`), not class strings.
- **A collapsible card is an `ExpandableCard`,** never a `Fold` inside a `Card`: the nesting doubles the padding and puts the toggle in the body. Its header row (chevron, title, quiet summary), at least 44 px high for touch, is the toggle; header actions sit beside it and never toggle it. Keep `Fold` for a rarely used part inside a form or card.
- Icons use bare names from `base/ui` (`edit`, `pencil`, `bookmark-solid`), rendered as inline SVG. Use the Belimbing equivalent for a familiar action; see `apps/base/ui/README.md` for names and missing-icon behaviour.
- Dismiss controls use the X icon (`"close"`), never a “Close” text button; reserve `"close"` strictly for dismissing overlays, modals, popovers, toasts and chips — never for deleting, removing or clearing a table row.
- **Copy, cut and paste are icons, never words.** A clipboard action uses the shared `copy_button` (`CopyButton` in Rust, inside `data-hook="ClipboardCopy"`); making a copy of a record uses `IconButton::duplicate`. No button reads “Copy”, “Cut” or “Paste”; the accessible name and tooltip carry the words.
- Icon-only actions need an accessible label and a title. Inline controls are 24 px; table and toolbar controls are 28 px. Touch sizing follows the [Compact scale](#compact-scale).
- Links navigate; buttons act. Navigation in a page header ("Chart of accounts", "Open book") is the standard `button` with `href`, a link drawn as a button, never a bare text link. Back is always `BackLink`, never a button naming the parent list.
- **On/off is a `Toggle`**, never a badge beside a check-mark action or a button whose label flips ("Enabled" + ✓ → one On/Off switch).
- Destructive actions use a calm tinted danger button (`danger-surface`, `danger-line`, `danger-ink`), never a solid red button.
- Secrets use `SecretInput`. It starts masked. A stored value shows a keep-current mask, never plaintext.
- Specimens: the Design Library (`/assets/ui-components.html`, `/assets/ui-feedback.html`) is the screenshot baseline. Extend it with each new primitive.

## Compact scale

Shared UI sizes follow the sidebar's 12 px text and tight row rhythm; pages do not choose their own density.

| Part | Size |
| --- | --- |
| Body and button text | 12 / 16 px (`text-sm`); sidebar remains 12 / 14 px |
| Hints, badges, table headings and chart axis labels | 11 / 14 px (`text-xs`) |
| Field values and record facts | 14 / 20 px |
| Page title | 16 / 24 px; card and empty-state headings 12 / 16 px; dialog title 14 / 20 px |
| Floating fields | 40 px minimum; toolbar and table fields 28 px (`.ui-compact-controls`) |
| Buttons | 24 px with 8 px side padding on a fine pointer and 40 px minimum on a coarse pointer (`ui-button`); a caller's padding, height and text-size classes are discarded (`button_class`) |
| Header actions | The page header's actions slot is one row: buttons of every variant centred on one line, 8 px apart, wrapping with the same gap at phone width and where they would take more than two thirds of the header. Badges beside the title wrap under it. Callers pass bare buttons, never a wrapper, margin or alignment class |
| Touch targets | `Button`, `IconButton`, sort headings, tabs, pagination and choice labels on coarse pointers: 40 px minimum, with the exceptions under [Lists](#lists) and [Record pages](#record-pages) |
| Menu rows | Sidebar: 16 px on a fine pointer from `lg` up (12 / 14 px type, no vertical padding), 24 px on a fine pointer below `lg`, and 40 px on a coarse pointer. Account, pinned and dropdown rows: 24 px on a fine pointer (4 px above and below a line) and 40 px on a coarse pointer |
| Card | 12 px body padding; header 8 px vertically and 12 px horizontally; table frames stay at zero |
| Feedback | 8 px vertically and 12 px horizontally; panel notices use 6 px vertically |
| Spacing | 4 px steps, owned by the shared layout. See [Spacing](#spacing) |

The scale lives in `apps/base/ui/assets/css/theme.css`. Keep named sizes and shared macros; a caller's padding utilities do not change card density. Standard and compact table row zooms remain available. The `shell-browser` walkthrough measures the sidebar rows and fails above 16 px on a fine pointer or below 40 px on a coarse pointer.

## Spacing

Every page uses these distances, from the shared layout, and no others. A page does not set its own vertical gap.

| Place | Distance | Owner |
| --- | --- | --- |
| Under the page title, before the first group | 12 px | `header` padding. The first group adds no margin |
| Between groups (cards, sections, toolbars, the next group) | 16 px | Page rhythm, and `stack(wide=true)` |
| Under a section heading, before its own group | 12 px | `section_heading` |
| Under a dialog title, before its body | 12 px | `modal`. A description sits 4 px under the title |
| Inside a card, and between fields of a form | 12 px | Card padding; `form` |
| Between a form's fields and its actions | 16 px | `form` |
| Between controls on one row | 8 px | `cluster`, header actions |
| Within a group (a label and its hint, an icon and its text) | 4 px | The component |

`page`, `card`, `form` and `section_heading` discard a caller's `mt-*`, `mb-*`, `space-y-*` and, on `form` and `section_heading`, padding; `form` also discards conflicting flex-container and cross-axis alignment utilities (`items-*`, `flex`, `flex-row`, `flex-wrap`) while `.ui-form` enforces `align-items: stretch`, so horizontal field groups belong on a child wrapper inside the form. Direct buttons inside `.ui-form` keep their own width unless given `w-full`, and a trailing direct button keeps the 16 px action gap. The page rhythm then sets the group gap, including when a template still carries the class. A table placed inside a `Card` drops its outer frame border automatically onto `--color-surface-grid`, and an unframed table reserves clearance for its 14 px notch (`28 px` below a card header border or non-header sibling, `16 px` under a page header's `12 px` padding, or `14 px` on top of a flex stack gap; on coarse pointers the notch grows to `40 px` and its top clearance grows by the matching `26 px`) so the notch keeps clean air above it without adding page-owned margins. `./bilibi check rules` (`scripts/page-spacing.py`) fails a change that adds, to a page template outside `apps/base/ui`, a vertical spacing utility above the within-group and between-controls steps.

## Page layout

Width is a shared decision. Every page uses `PageVariant`. `List` and `Detail` take the full available width on every page and tab, responsive across screen sizes, aligned next to the menu rather than centred. `Form` keeps the same full-width header and tab strip so the title, subtitle, Back link and tabs sit in the same place on every page, while the form below them stops at a narrow reading width (`max-w-2xl`, about two fields side by side).

| Variant | Use |
| --- | --- |
| `List` | Operational index pages. Full available width, responsive |
| `Form` | Create or edit forms. Full-width header and tab strip; the form below them stops at `max-w-2xl` (about two fields side by side) |
| `Detail` | Record pages and the dashboard. Full available width, responsive |

- Never set a page's own max width or centre a page container (`ui::page` discards `max-w-*` and `mx-auto`).
- **Flat, borderless cards.** Cards use `bg-surface` with flat 90° corners and no outer border or shadow; light mode lifts them cleanly off the warm sand canvas (`#f5f1e8`).
- **Never echo an active tab or page title.** The active underlined tab is the section heading; keep any section heading immediately beneath a tab strip `sr-only` (showing only a quiet subtitle when needed), and name card titles by their sub-group rather than repeating the tab name.
- Compact does not mean cramped. Keep related controls close and the primary action clear.
- **Standard gaps only.** Sections, cards, toolbars and tables are spaced by the shared stack and the Compact scale, never page-owned margins. No element touches another; a missing gap is a bug, not a style. The distances and which macro owns each one are in [Spacing](#spacing).
- **Touch screens.** Targets follow the [Compact scale](#compact-scale); every close button and icon button must still sit inside its box (a flash's ✕ once hung outside the message). Check each page in touch mode.
- **Flow.** Every page leads somewhere and never in a circle:
  - No loop between two pages (Book → Chart of accounts → Book). Each link leads forward or Back.
  - A "Go to X" button lands where the person acts (the company's open-book form), not on a list of all of them.
  - After a step is finished, land on the next step.
  - Set a prerequisite in place rather than sending people elsewhere first: a combobox of every currency, the ones already used first, not "Enable it on the Currencies page first".
- Layouts are responsive. There is no separate mobile product.
- **Tabs for long sections.** A page with several long sections (several grids, several groups of settings) puts them in `Tabs`, one tab per section, and keeps the chosen tab in the address (`tab`) so a refresh or Back returns to it. The active tab is the section heading.

## Forms

*One field, one box.* The label sits inside the field, so each field is one element and the value is what the eye lands on. *built* (`apps/base/ui/src/forms.rs`, `LabelPlacement`)

- **Required fields:** Keep the star on the label line, immediately after its text with a small gap and the same colour. A long label wraps at the dialog's width instead of running past it, and the star stays with its last word. `Field::required()`, `RadioGroup::required()` and `FileInput::required()` draw that star and set `required` (a switch sets `aria-required`).
- **Text fields float the label.** Empty, it rests where the value goes. On focus, once filled, or when the browser autofills, it moves up small in muted ink. It never leaves the box.
- **Selects, textareas, date-like inputs and the combobox pin it small at the top.** They always show something (a prompt, a mask, a selection) that a resting label would cover.
- **Multi-selects:** one `MultiSelect` door handles every multi-selection. One box holds the inset label and, once something is chosen, the `(N selected)` count, with removable selected chips beneath. `Choice::group` puts local options under headings. The default keeps complete chips on one line and shows “…” for overflow; `wrap_chips` expands the box onto multiple lines. The chevron stays beside the label. Empty fields show the label and a selection prompt, with no count. For a local option list (`.options(...)`), `MultiSelect` automatically shows a 0ms client-side filter box when the list exceeds `MultiSelect::SEARCH_THRESHOLD` (7 options) and omits it for short lists. In a form or dialog the list opens in the page flow, so it never covers the hints and buttons below; in a list toolbar or an inline editor it floats. For records, `.server_search(...)` on the same `MultiSelect` sends a debounced query to the owner and shows bounded server results, disabled notes (`Choice::disabled(...)`) and an optional trailing create action.
- **A picker searches every name and email a person has.** A staff picker matches the account name, the contact name and each sign-in email, and offers every live staff account of the tenant, not only the ones that already hold access. It uses a server-backed `MultiSelect`, so the owner can find and add themself in one control.
- **Choice chevrons:** selects, toolbar comboboxes and multi-selects use the same 16 px outline chevron, aligned 11 px inside the field's right edge.
- **Colour choices use `ColourInput`.** Each named choice and the selected value are one chip: that status role's banner surface, border and text colour, with the name inside, including the default choice. Chips follow the light and dark themes. The pinned label, keyboard controls and native select keep it usable with assistive technology and without JavaScript.
- **Compact.** A single-value inset box is 40 px with a 14 px value (`text-base`); the floated or pinned label is 11 px. A multi-select starts at 48 px to hold its label and chip row, and grows when wrapping is enabled. Inset fields sit 12 px apart.
- **2FA status:** Before setup say “Not set up”; after setup say “On”. For a lost phone, staff can ask their company administrator or the server owner; customers contact the portal company.
- **2FA method choice:** Settings and Security check show each installed method’s own setup or prompt destination. A single authenticator retains its existing flow. Reading a choice never starts or sends a challenge.
- **2FA before saving:** a protected form uses `StepUpCode` (`base/ui`): the label "2FA required" and six digit boxes, or a setup button when no method is enrolled, or one line when viewing as someone else. Show it only when [`StepUp::inline_prompt`](apps/base/step_up/README.md) is not hidden. The form's own submit button sends `step_up_code`. A refused code clears the boxes and shows one line under them. Keep the rest of the form and its values.
- **2FA step-up for a page:** a protected GET keeps the requested shell, menu, title and layout and floats the shared prompt over the main panel. Draw only skeleton placeholders behind it; never render or send the protected content until the code is accepted, then load it in place without losing the page address or filters. An account without 2FA sets up in the same cover through a compact card. A protected action does not use this cover: the code stays on the form.
- **Sections:** draw a bordered part of a form with `forms::section` (one shared 12 px box and heading), not page-owned box classes. Create Address uses it.
- **Classic label above** stays for a field with no visible label (toolbars, `sr-only`), a field with its own `class` or `label_class`, a long label (over 36 characters, so it wraps instead of clipping on phones and narrow columns), checkboxes and radio groups. Multi-selects keep their canonical inset label and wrap long labels inside the box.
- Placeholder text shows only once the person is in the field, as an example, never as the label.
- **No enable step.** A choice from a standard list (currencies) offers every current entry, the ones this tenant has already used first under their own heading, so the order explains itself; using one is what marks it. Never a table of on/off switches to curate before a first use.
- Help and error lines sit under the box. An error is a sentence that names its field (`error_sentence`): "Parse confidence must be a number from 0 to 1…". In an error summary, `summary_sentence` puts the field first: "Name: Use 1 to 80 characters." Changing a field drops its lines from the summary until the next save, so it never lists a fixed problem.
- After a refused save, `ErrorSummary` lists the problems above the form, each linking to its field. Inline errors stay.
- Keep rarely used parts out of the way: `Fold` folds a part under a one-line summary of what it holds and opens itself on an error; `AddMore` ("+ Add address line 2") reveals one more optional field.
- A greyed field says why, in one line near the field that unlocks it.
- **Show only what saves.** A form that serves several kinds shows the fields the chosen kind saves, and no others. A value typed into a shown field is never dropped (a task once showed Starts and Ends, and saved neither).
- **Open with the likely answer.** A required date or time opens filled with the usual case (a logged call: the last 15 minutes), so the common task saves without typing it.
- **Coded choices are a searchable `Combobox`** showing code and name ("MYR · Malaysian ringgit"), never a plain select of codes. Typing also finds the common name people use (RMB for CNY, RM for MYR); the field stores the standard code.
- **A field that picks another record uses the same combobox,** with no separate search field. It needs no hint telling people to type. See [Record references](apps/base/ui/README.md#record-references) for how `RecordPicker` displays matches.
- **A time zone is the shared `TimeZoneField`,** searched on the server, each zone with its UTC offset ("Asia/Kuala_Lumpur UTC+08:00"); never a list of every zone in the page. See [Time zone field](apps/base/ui/README.md#time-zone-field).
- **Use structured fields for known input formats.** Keep raw database IDs, JSON and comma-separated syntax out of browser forms. [Extension sign-in method configuration](apps/core/user/sso.md#method-configuration) is the exception for protocol settings defined by an Extension.
- **Accept how people write, and normalise on save.** Trim spaces, accept common punctuation and casing (`+60 12-345 6789`, `my`, `1,250.00`), and match common names and aliases (`Malaysia` or `MY`, `RM` or `MYR`). Refuse only what cannot be interpreted, and say what to enter next.
- **Show results live.** A calculator or preview updates as the person types or chooses; no Convert or Calculate button.
- **Familiar patterns win.** A currency converter is two rows of amount + currency, as on Google, with the rate's date and source in one small muted line above them.
- This departs from the label-above layout on purpose; the shared macros own it, so no page styles its own label.

## Lists

*Every list is a `FlexTable`.* Never the plain `Table`.

- **One search per grid.** Every grid has its own search box in its own toolbar, never one page-wide search that narrows several grids; each grid keeps its search, filters and sort in the address under its own prefix.
- **Sortable columns.** Every column a person would order by is sortable from its column header, and the order stays in the address.

- **State:** `ListState` keeps page, search, filters, sort and page size in the URL. Reload and shared links reopen the same view.
- **Filter boxes:** empty filters read “All <things>” consistently, including multi-selects; selected multi-selects show a short summary.
- **Dates in tables:** date and timestamp cells stay on one line in every table and phone card; a long table scrolls inside its own frame instead of widening the phone page.
- **Short phrases in table cells:** a schedule, a result detail, an actor's role and a job context stay on one line instead of stacking one word per line. Table cells keep a 6 px horizontal gutter so columns get that room before the table scrolls inside its frame.
- **Toolbar:** search sits first, with filter boxes to its right, above the table in the open. A list a person reads whole (exchange rates) has no search box. Leave 12 px between the page header and the toolbar. On a phone (below `sm`) only search stays in the row, beside one "Filters" button that says how many filters are set ("Filters (2)"); it opens the filters as a sheet along the bottom, and each set filter shows as a chip whose × clears it — beneath search when search is present, or beside the Filters button when there is no search box (as Gmail, Linear and Shopify Admin do). Filters apply as they change, so the sheet stays open until Done, Close, Escape or a tap outside. Desktop is unchanged. No second card.
- **Date ranges:** a date range is one period filter (`bilibi_datetime::Period` and `PeriodFilter`) in the filter toolbar, never a From/To date pair or custom date inputs. Mount `BrowserTimeZone` on the filter region so local-mode calendar days follow the viewer's time zone, and keep `period`, `from` and `to` in the address.
- **Phone cards:** Cards stay only for lists of records you open. Below 640 px a list is one card per row: the primary name, the status when the list has one, and up to two key fields by default (or up to four when the list declares them explicitly with `phone_columns`). When undeclared, the card uses the record link (or the first column), a status column, and the next two. A column the person switched on beside the page's own is one more field. Tapping the card opens the record; a related-record pill on it opens only the related record, and a card whose one link is a pill opens that pill. The name keeps at least twelve rem (ten rem when compact inline actions share the line), or the whole line when that is narrower, and wraps. A status that does not fit beside the name moves to the next line and wraps there, so a long status cannot squeeze the name down to a few letters. One or two compact icon-only row actions sit on the name line, after the status; text buttons, named actions, three or more actions, and any ordinary column holding row buttons or forms sit in a wrapping full-width bottom row so phone cards never hide row buttons. The table, its columns and saved views are unchanged on a wide screen. Contract: [Shared UI](apps/base/ui/README.md#phone-lists-and-header-actions).
- **Phone tables:** Figures you compare stay a table on a phone (`FlexTable::phone_table`). Below 640 px each record is one row at 390 px and 360 px: the name wraps up to two lines with its code small and muted underneath, figures sit in right-aligned 13 px tabular columns (`tabular-nums`), and only the side with a balance is filled (blank, never `—`). Column headings (`thead`) and the `Total` row (`FlexRow::total`, in `<tfoot>`) stay on screen while scrolling, and rows that open a record keep a 44 px tap target. Statements with a comparison use the same three columns (name, this period, last period). Wider figure tables (such as aged payables or aged receivables) keep the first column put (`position: sticky; left: 0`) while the rest swipe sideways with a visible cue; optional `.phone_columns(...)` may still hide desktop-only columns below 640 px without turning rows into cards. Contract: [Shared UI](apps/base/ui/README.md#phone-lists-and-header-actions).

  ```text
  Trial balance · 22 Dec 2026 · MYR
  ──────────────────────────────────────
  Account              Debit     Credit
  ──────────────────────────────────────
  Cash at bank      2,165.00
    1000
  Trade receivables 3,775.79
    1100
  Trade payables               4,482.29
    2000
  Tax payable                    245.99
    2100
  ──────────────────────────────────────
  Total            10,260.79  10,260.79
  ```
- **Create:** "+ Noun" in the header (`CreateButton`) opens the form in a `CreateDialog`. The dialog is rendered only while it is open. A form does not stay on the page above the list. On a phone a form dialog fills the screen and scrolls; a confirmation dialog (`ConfirmDialog`) stays compact and centred over the page.
- **Row links:** Below `sm` (640 px) or on a coarse pointer, every row link has a real tap target at least 44 × 44 px; targets never overlap.
- **Rows:** `py-0.5`, `px-2`. Headers `py-1`, sunken background, `text-xs font-semibold`.
- **Wide grids:** Scroll horizontally within their container, keeping headers aligned with their columns; never widen the page.
- **Numbers:** tabular numerals for IDs, counts, dates and amounts.
- **Dates:** show instants in the time zone selected in the top bar. Calendar dates keep their original day. Use one date format, "6 Nov 2026", and one date and time format, "6 Nov 2026, 09:13" plus the zone, on every page, in every field and in every display mode the top bar offers. Never ISO `2026-11-06`, `06/11/2026` or the browser's own order. A calendar heading or a day tile may name the weekday or spell the month out ("Wed 3 November 2026"); it keeps the day, month, year order. A time alone is "14:30" (24-hour). Show a date through `bilibi_datetime` (`render_date`, `render`, the `instant` markup) and take one with the shared date, date-and-time or time input, which reads "6 Nov 2026", "6/11/2026" (day first), "2026-11-06" or "2:30 pm" and shows what it understood.
- **Corners:** table frames are square. A card is flat only where it frames the table.
- **Pagination:** attach `Pagination` directly to `FlexTable` with `table.pagination(pager)` so the top-of-grid record count beside the customize notch and the bottom pager stay in sync automatically. The results count shows whenever there are rows; the rows-per-page selector shows while the results outnumber the smallest page size, so a larger size the person chose can always be changed back; the pager shows only when another page exists; an empty list shows neither. They live in the component.
- **Settings:** the operator and company settings table opens each Value cell as a form with Save and Cancel (`InlineForm`). Enter saves; Escape cancels. Protected values ask for 2FA in the row.
- **Empty:** `EmptyState` says why and offers the fix itself: a button straight to the form that clears it. Its words stay true: "Add the first rate" shows only while there is none. Hide an add control when it cannot add anything; do not explain its absence with an empty state.
- **Counts:** a summary badge equals the sum of the counts on what it opens. Never link to an empty list, and never show an unlabeled "See all".
- **Every row has a next step.** A row whose obvious action is not visible gets one ("Open book" on a company without a book).
- **Row actions:** a *local* action works on the row's own record where it stands (edit, delete, duplicate, archive, an on/off). It is a plain icon button on the row, with a tooltip that names it (`IconButton`). Standard row actions use the semantic constructors so every table shares one icon and tone: `IconButton::delete` (`delete` icon, `IconKind::Danger`, `IconContext::Table`), `IconButton::edit`, `IconButton::duplicate` and `IconButton::archive` (`IconKind::Neutral`, `IconContext::Table`). Reserve `"close"` (`×`) strictly for dismissing overlays, modals, popovers, toasts and chips — never for deleting, removing or clearing a table row. On a phone card, where no tooltip exists, an action whose name matters shows the name beside its icon (`ui-named-action`). An action repeated on every row names its record in `aria_label`, the same words plus "for <record>" (label "Open queue work", `aria_label` "Open queue work for Support"): the phone shows the short name, the tooltip and screen reader say which row, and nothing gets a second name. A *cross-module* action takes the record to another module or kind of record ("Invite as customer" from a contact, "Add as customer" when Finance is mounted); other modules register them for that kind of record (`AddToMenu` in `apps/base/ui/src/drops.rs`). When only one cross-module action is available, `AddToMenu` renders it directly as a one-click icon link (`plus`, tooltip = the action's label, named on phones with `ui-named-action`) rather than hiding one item in a menu. When two or more are available, they sit in one "More actions" icon button (`ellipsis-vertical`) on the row and on the selection bar. A row with no cross-module action shows neither. Cancelling the target page's review dialog returns to the source list (`return_to`). No row of separate text action links.
  - Before: an exchange rate row had a menu button whose only item was Delete, so deleting took two clicks and hid what the row can do; a company row had a "Non-local actions" (↗) menu hiding a single "Add to list" item and stranding the user on Lists after Cancel.
  - After: the rate row shows its delete icon (tooltip "Delete rate") and no cross-module action. A company row with only "Add to list" shows a direct `+` link (tooltip "Add to list") that returns to Companies on Cancel; with two or more targets it shows "More actions" (`ellipsis-vertical`).
- **Bulk actions:** a list whose records may be exported or changed together sets `FlexTable.selection`: a tick at the start of each row and one for the page, and, while anything is ticked, a bar above the table saying how many, offering every row the filters match, a Clear, and the bulk actions. The page keeps the ticks on the server and clears them when the filters or sort change. People who may take no bulk action see no ticks.

### Flexible columns

- A small "Customize table" notch on the table edge opens the **table tab**. Leave at least 8 px between the notch and preceding content.
- **The database table is the source of truth.** A list offers every column of its record's table. One is left out only for a reason its code states ([Table columns](apps/base/table_columns/README.md)).
- **Three sections, side by side** on a wide list and stacked on a narrow one (below 672 px of the list's own width). No search box, counts, sample values or help text:
  1. **Columns:** every column of the record, shown or not, each with a switch. Drag a row to reorder: with the mouse at once, with a finger after a short hold. A hidden column keeps its place while the page is open. The last shown column cannot be switched off. A column with more than one lens (value, bar, colour band, trend, change since a date) has its lens menu beside the switch.
  2. **Add linked columns:** the records this one refers to, as a tree that opens a level at a time. Pressing a column adds it to Columns. The section is absent when nothing is linked.
  3. **View:** row height on three lines (Normal, Compact, then − px + for the heights between), the date of a change-since lens while one is on, whom a saved view is for, then Reset and Save view.
- Many-links become rollup cells that expand in place.
- A compact row is one line. A phone card has no row height, so the tab leaves it out there.
- The arrangement is remembered per account and page (`PageColumns`). An address that carries it wins. "Reset to default columns" forgets it.
- Every scalar detail field is available in the table tab under its detail label; shared `RecordField` definitions keep them together. Existing defaults stay unchanged. Long text, files and nested collections stay on the detail page. Restrictions apply to the tab and cells as they do to the record.
- Catalog and field contract: `apps/base/grid/README.md`.
- **Saved views are named by the system**, from the filters then the sort ("Bug · By Submitted ↓"), with 2, 3 … after a name that is taken. Nobody types a name. See [Grid's shared list views contract](apps/base/grid/README.md#saved-and-shared-list-views-686-1651).

## Record pages

*Read first, edit in place.* No Edit button and no separate edit route for the same facts.

- **Named actions on phones:** Header icon actions show their names beside the icons below `sm` (640 px) or on a coarse pointer, with targets at least 44 × 44 px. The same controls keep their events, links, disabled states and destructive colours; no action depends on a hover tooltip.

- A detail page is the header plus a stack of sections. See the [live panel layout contract](docs/live-pages.md#server-declared-panels-and-background-updates).
- **Urgent state and its action lead the record.** Put current status, owner, any overdue or blocked reason (naming what is due and when), and the primary action that clears or advances it in the header or first card, never below capture metadata.
- **Group facts by subject and fold blank enrichment.** Keep each `Facts` group to one subject (6 to 8 fields). Put street, postcode, locality and country in `core/address` or their own `Facts` row so an address never splits across unrelated columns. Fold mostly-empty enrichment fields into `Fold` or `ExpandableCard`.
- **One control per job.** Every editable fact on a record page opens from its value and pencil (`InlineEdit`, `InlineChoice`, `InlinePicker`), including when unassigned, never an `Edit` mode button or a `Change` button beside pencils. On/off is always `Toggle`. The `"close"` (`×`) icon only dismisses overlays and never deletes or cancels a row.
- **Earn every panel, heading and number.** Never repeat the page title, status or active tab in a subtitle or child heading. Keep [secondary history](apps/base/ui/README.md#history) closed by default. Show every score, priority or rank with its scale or reason, and hide `0` when no scoring rule applies.
- A section is a card with a heading, optional count, description and actions, then its facts or table. When the actions do not fit beside the heading (four buttons on a phone), they move to their own row under it; they never cover the heading.
- Facts wrap long identifiers without changing the copied text. They read like the filled-in form without its boxes: a small muted label (the floated label's size and ink) over the value, no dividers. They flow on a grid that follows the card's width: one column on a phone, two on a normal screen, three on a wide one. A long text or `pre` value takes the whole row. Split a card's facts into several `Facts` to start a new row, as Address Details does for its street lines.
- A small facts table (labelled columns, not a list of records) uses the shared compact `StackedTable` over a `Table`: figure columns align right with tabular numerals on desktop, and on a phone each row stacks its cells with the column label above each value.
- An inline editor opens as the floating field in the fact's place and size, so nothing moves between reading and editing (`[data-fact]` in `assets/css/record_facts.css`).
- **Text facts:** `InlineEdit`. Enter or leaving commits. Escape cancels.
- **Long text:** `InlineLongText`. Saves on blur.
- **Choices:** `InlineChoice`. The read state is the trigger.
- The field shows "Saving…" where the person typed. A refusal is never a silent revert.
- Outcomes use `CommitStates`. A saved write shows the standard success flash and nothing beside the fact (no "Saved" badge); a refusal or failure stays beside its fact until it is fixed. A refused write must not return a fatal error. Contract: `docs/inline-editing.md`.
- Back is a plain link (`BackLink`). Every page that edits saved records has **History** first in the title row's actions, for whoever may edit there, with the number of entries once there are any. The page's owner [declares it](apps/base/authz/README.md#history-of-a-page) and the host draws it. Never place it in the page, and never show changes as a tab or a table.
- A quiet action that submits uses `ActionLink` with `href` and `method`.

## History

Use the shared `bilibi_ui::history::History` component for a chronological record of events. Each day has one normal-weight date at its first entry and one closing line. Leave the space between entries open. On narrow screens, put the date above its entries as a small heading.

- Start each entry with an 18 px unfilled circle, then show the bold time, normal-weight status, person, optional position and department, and tags. Keep Details (the information icon) at the right. Dates and times follow the top-bar zone. Write AI attribution as `AI@handle`.
- Use a check for done, a red cross for rejection or failure, a number for a step, an exclamation mark for attention, an empty grey circle for a neutral event, a pencil for an edit and a plus for creation. Every circle has a text alternative and tooltip.
- Give the comment its own line. Let status, tags, comments and change values wrap. Show changes as field name and from → to, using the field labels from the record. Mask sensitive values before display, including in Details.
- Show a failure reason and its available action in one quiet amber line.

## Calendar

*Built.* A calendar is another way to look at records that already have a list and a record page; it keeps nothing of its own. See `apps/base/ui/README.md` for the owner contract.

- **One door, many keys.** An item links to its record's one page. Dragging, resizing, the Move dialog and an AI agent all reach the same operation of the owning module, with the record's version; the calendar only asks. A refused or stale move leaves the item where it was and the page says why in the owner's words.
- **Views.** Day, week (Monday first), month, year and shared (one column per person or resource, at most 20). The year is twelve small months; each day shows how many items it holds and links to its day view. The address holds the view, the date and the lanes, so Back, reload and a shared link reopen the same view.
- **Time.** Times are drawn in the display zone, and the page says which. A drop names a wall-clock time, so a move across a daylight-saving change keeps it. All-day items are dates.
- **Colour is a kind, not a status.** An item's colour is a `cat-1..8` data role on its left edge, and the kind is also written in words. A day mark uses the `day-*` tints with its word.
- **Late and soon are marks, not kinds.** The owner may mark an open item `Overdue` (danger tint) or `Due soon` (warning tint) with `Urgency`; the tint sits on the item's box, the kind colour stays on its left edge, and the word is always written beside the time. A board card carries the same two marks.
- **Create from a free slot.** A calendar the viewer may create in (`Calendar::creatable`) reports `calendar_slot` for a click or a drag down a free time (a tap on touch) and for a click, a tap or Enter on an empty day; the owner opens its own create dialog with the time filled in. A viewer who may not create gets no such events, and the page says what to do beside the title.
- **Hidden, not refused.** Someone who may not update a record sees no drag handle and no Move action on it.
- **Keyboard, touch and small screens.** Every movable item has a Move action that opens a dialog with date and time fields; the month is a grid with arrow keys. On a phone the grids become an agenda list, drag is off on coarse pointers, and Move is the path.
- **Bounded.** At most 500 items are drawn; past that the calendar asks for a narrower filter. The year is the exception: its numbers come from the owner's count of each day, so it is right however many items the year holds.

## Board

*Built.* A board is another way to look at records that already have a list and a record page; it keeps nothing of its own. See `apps/base/ui/README.md` for the owner contract.

- **One door, many keys.** A card links to its record's one page. Dragging, the Move dialog and an AI agent all reach the same status operation of the owning module, with the record's version; the board only asks. A refused or stale move leaves the card where it was and the page says why in the owner's words.
- **Columns are statuses.** Each heading carries the column's true total. A column shows 50 cards and "Show more"; the board's filters are in the address through `ListState`.
- **Only the allowed columns accept.** A card's targets are the statuses its workflow allows this person; other columns do not take the drop. This is a hint, and the operation still decides.
- **Hidden, not refused.** Someone who may not move a card sees no drag handle and no Move action on it.
- **Keyboard, touch and small screens.** Every movable card has a Move action that opens a dialog with the columns it may move to. On a phone the board shows one column at a time with a column switcher, drag is off on coarse pointers, and Move is the path.

## Dialogs and feedback

| Pattern | Rule |
| --- | --- |
| Modal | Native `<dialog>`. Focus enters, stays, and returns. Escape and Cancel are one action. A click on the backdrop does nothing. Every popup can always be closed (Close or Cancel, and Escape) in every state: loading, after an error, after a dismissed error |
| Confirmation | `ConfirmDialog` for irreversible actions: consequence first, Cancel beside the destructive verb. Its shared macro accepts a body for a reason field. Never `window.confirm` |
| Typed confirmation | Only for a deletion that cannot be undone. The person types "permanently delete" and the thing's name, and the danger button waits until it matches (`ConfirmDialog::typed`). Typing it needs a human: an AI connection cannot type it for the person and is sent to the page. Anything that can be restored, archived, reinstalled with its data intact or otherwise reversed keeps the ordinary confirmation |
| Flash | Every flash outlet uses one fixed rail at the bottom right, above the status bar, so a message never shifts the page and never covers header actions. Inside a tiled workspace, framed tiles forward their flashes to the outer shell's single rail and deduplicate identical active notices (including connection banners, owned once by the outer shell). A redirect message joins that same rail. Info, warning and error stay until dismissed. Success clears after 8 s |
| Shell preferences | Theme and time-display saves use the shared floating flash, with the same success timeout and persistent errors |
| Success | Only for a completed write |
| Info | Informs without confirming a write |
| Panel notice | Where a panel cannot reach the page flash |
| Banner | Banners are for page-level states. A problem with one item (one message, one row) is a quiet inline line with icon and plain reason, never a filled banner |
| Connection | One "Connection interrupted" banner announces a dropped socket that stays down longer than two seconds; a shorter drop resumes quietly. A planned stop (update, restart) shows the neutral "Bilibi is updating" banner instead, from the server's restart close; on return a flash says Bilibi is back, naming the new version when it changed, and an outage over a minute says how long it has lasted and what to do. The page reconnects with backoff and picks its state back up in place. When a page event was still unanswered at the drop, the shared flash says after the reconnect: "That click was not confirmed. Check whether it went through, then try again if it did not." The same words are shown inside a dialog the server still has open, because that dialog's top layer covers the toast on a phone. |
| Error pages | A signed-in staff page shows the error card inside the workspace shell (`apps/web/src/page_outcome.rs`). Signed-out visitors and requests that are not pages keep the standalone card from `apps/web/src/errors.rs`. Every card shows the HTTP status number beside its heading ("404 Page not found"), and that number is the status the response actually sends, passed at render time rather than written into the copy. Debug detail only in debug builds, and a debug server error stays that standalone page |
| Server role | The status bar shows a Dev badge when the role is Dev and a Staging badge when the role is Staging. Production shows none. No banner or notice names the role. No instance label or address sits beside the badge. A role may still change what a page does or warns about (a Production pause, a Dev-only tool). Say the warning in plain words without naming the role. The role is a setting on [Server Instance](apps/base/system/README.md#instance-identity-srcinstancers). |

- A failure says what happened, what it cost, and what to do next.
- Recover before reporting. Users are not an error channel.

## Shell

*Three shells, all minimal.*

- **Credential layout** (`templates/credential.html`): calm, balanced, one clear action. One centred column, 384 px at most, with no navigation, on sign-in, password recovery, invitation and the 2FA step alike.
  - Above the card, centre the wordmark, with the installation owner's company on sign-in. Stack an adopter logo above the display name when both are available.
  - The card is a 16 px stack: a heading with one sentence, notices, the fields 12 px apart, full-width primary actions, then demoted links centred below it ("Forgot your password?", Back, Cancel). Sign-in shows no heading: the wordmark and the button already say it. When a company sign-in link offers SSO, both sign-in buttons use the primary style.
  - A password the person types has a show/hide eye. It starts masked and is masked again as the form is sent.
  - A signed-in OAuth review shows the wordmark, then the guarded live review card. Connecting an app with a code (`/oauth/device`) is the same card in three steps: one field for the code, then "Approve this app?" naming the app with the code to compare, then the outcome; a complete code in the app's link opens the second step. When the sign-in policy requires 2FA, a second card shows enrolled methods, explicit start/resend, code entry and Cancel before opening the workspace. Reading it sends no challenge.
- **Portal layout** (ADR 16, `templates/portal.html`): what a tenant's customers see on `/portal`. A top bar, at least 28 px high and taller on touch screens, with the tenant's portal title and logo, the customer's name, My account and Sign out; the portal menu as one row of links below it, in its owners' `order` (not alphabetical), the longest route that is the page or its ancestor marked current; below `sm` (640 px) that row is one full-width "Menu" button, naming the current page, that opens the whole list in place, so no item is cut off; an item its owner's visibility check hides is left out; a signed-in customer's 404 (a missing record, a part turned off, an address no route matches) is the error card inside this layout, with the menu and "Return to the portal"; pages take their width from `PageVariant` like staff pages. The tab reads "page · portal title" with the tenant's logo as its icon. No sidebar, pins, tiles, search, bell, company switcher or status bar. Its anonymous pages use `PortalCard` for the portal site's title and logo and `PortalForm` for the form and links. *built*
- **Workspace shell:** compact top bar, sidebar menu, status bar. Below `sm`, when a tenant switcher or company label is shown, pins and secondary controls sit on a separate row so they leave room for it. Below `sm`, or on a coarse pointer, the shell scrolls with the page, so the top bar and status bar scroll out of the way instead of covering content; the off-canvas drawer stays fixed to the viewport.
  - Top bar: sidebar toggle, the current company (when selected or selectable; nothing is shown when no desk is active and no switcher is offered). Then pinned pages, search, notification bell, timezone and clock selector, theme selector. A saved time-display choice updates the selector and timestamps that follow it even while a page is loading. Earlier live replies leave the choice in effect. The same protection applies to a saved theme.
  - The operator hosts tenants, each a separate customer with its own users, data, trading contacts and portal. A tenant may run one company or a group of legal entities. Desks switch between that group’s own companies; customers and suppliers are never switch targets. A person who belongs to more than one tenant switches between them with the tenant switcher in the top bar.
  - **Contacts you trade with, workplaces you work in.** **Switch desk** opens **Your desks**, marks the selected desk and offers a type-to-find box past eight. A person with one desk sees a plain label. Tenant-wide pages show the selected desk as a plain label. An archived desk has an Archived badge in the list and beside the selected label. Choosing a desk reloads the page, and other tabs reload at their next action. Lists can offer a Company column and filter. A create form defaults to the selected desk when that company is eligible. See [Desk context](apps/web/README.md#desk-context) and [Managing desks](apps/core/user/README.md#desks).
  - Sidebar: the wordmark at the top (it opens the dashboard; when hidden on desktop, no brand or mark icon appears in the top bar), the menu, and the account entry at the bottom. A group opens when it contains the current page. Every other group stays as the person left it, including on the dashboard, where no group is forced open. On a fine pointer from `lg` up, the pin and tile buttons appear when the row is hovered or focused, or while that page is pinned, and they do not keep a gap while hidden, so a long name is not cut, and the row stays one line. Below `lg` a row has no tile button. Below `lg`, and on a coarse pointer, every sibling (container, routable group and leaf) aligns to the same left edge with nested levels indented along a vertical guide and expand/collapse chevrons in one trailing column, unpinned rows hide their pin buttons until **Pin pages** in the sidebar header is toggled on (already-pinned rows stay marked), and a long page name wraps onto more lines beside the row buttons so the whole name can be read. Opening the phone menu from a pointer focuses the sidebar, not the wordmark, so the logo does not look selected. A keyboard open still moves focus to the wordmark, and that focus mark stays visible.
  - Status bar: the server role badge (`Dev` or `Staging`; omitted in Production) sits on the left. Staging and Production show the [packaged application version](apps/web/README.md#versions-bilibi-web-status). Dev shows the working version, a marker for uncommitted changes, and the build time (with component commits on hover). The version label links to Software for viewers with access to the page, which shows installed Domain and Extension versions. On a phone the status bar wraps onto a second row rather than squeezing a tag or truncating the version. See `docs/versions.md`.
  - [Server diagnostics](apps/base/perf/README.md#server-diagnostics) uses the shared status-bar tag, with the shared copy icon in its panel's top row beside Close. From `sm` up, the disclosure aligns with the left edge of the tag. The tag uses the severity’s semantic colours and names the severity in words.
  - In the status bar's centre, the AI tag: the text AI in a bordered box, drawn like the role tag. A faint border means every AI Connect app is off or none exists; when an administrator turns AI Connect off for the current tenant, the faint tag reads **AI · Off**, its tooltip says an administrator turned AI Connect off in this tenant, and the panel header shows **Off in this tenant** with a notice that connections and permissions are kept; the success colours (green surface, line and text) mean at least one is switched on; the warning colours (amber surface, line and text) with the label **AI · Direct save** mean at least one switched-on app with an available working tenant uses **Save without asking** or **Full access**. The tooltip names the state, so colour is never the only cue. It stays visible at phone width. When the person can open AI Chat, clicking the tag opens the workspace with the current page in the main tile and the chat page in a narrower tile beside it ([ADR 42](docs/architecture/decisions/42-ai-bot-chat-window.md)). When the workspace is already open, the click adds that chat tile or focuses the chat tile that is already there. Unsaved changes on the current page ask before the page leaves; the dialog uses Discard changes and Cancel. On the chat page opened alone, and when the person cannot open AI Chat, clicking the tag opens a panel upward: when nothing is connected, the prompt to paste into an AI bot and the server address, each with the shared copy icon, a link to enter the code a cloud app or bot shows, plus a note to use an AI program on this computer when the server is a Dev copy or not reachable from the internet; when connected, under the heading Connected AI the connected apps, each with its own on/off pill toggle, its current **Permissions** level and a Change button, including when switched off. The choices up to the account's role cap are **Ask before saving**, **Save without asking**, and **Full access**. Raising a level opens Bilibi's confirmation page; lowering applies immediately. The third choice says "Actions that always need 2FA still ask for it." For a portable sign-in, connected apps and their switched-on browser state follow the person across tenant switches, moving switched-on apps into the chosen tenant. Switching tenants keeps the connection's permission level, subject to the destination tenant's role limits. Company sign-in sessions show and control only that tenant's connections. Each row also shows its last use in the current tenant as the shared datetime component in the time zone chosen in the top bar, the client it was approved from, and its latest refusal in words with its timestamp while newer than its last use. The footer links to **AI Chat** (`/ai/chat`, only with `agent.chat.view`) and **AI Connect settings** (`/settings/ai-connections`). The same prompt is on the chat page, folded under **Prompt for your AI bot**. Recent activity is newest first and scoped to the current tenant. Each activity line says what the AI operated on ("Read 12 companies", "Saved a change to Company Acme Sdn Bhd", "Prepared a change to 3 invoices for you to review"): the kind of record, how many and, for one record, its name as the reader's own field access and company reach show it, never a masked or out-of-reach name. A refused MCP tool call says it did not save, prepare or read the change, and names the refusal. Asking what the AI can do or how an action works is left to the full activity page, which the heading links to for readers who can open it. The panel follows new requests and connection changes live. Approvals and bot notifications are later stages.
  - Below `lg` the menu is an off-canvas drawer.
- Pages never render chrome. The host wraps them (`apps/web/src/shell.rs`).
- The bell has **To do** and **Notifications** tabs, with separate counts for actionable work and unread notifications. [Base Notifications](apps/base/notifications/README.md#to-do-sources) owns how To do groups are ordered. The bell count combines actionable work and unread notifications. Each row opens its record, and See all, where a list has one, opens the full list. There is no approvals sidebar entry. Opening the bell or marking notifications read never completes a to-do. Notifications continue to follow new deliveries live.
- Search is the button before the bell, or `/` when not typing in a field. It opens a dialog that finds every page the person may open that has a name (its page title or menu row): menu pages, account pages and pages with no menu row. A query matches a page's name or any place it lives under, ignoring case and common singular or plural endings, or else matches all meaningful words across the page's names, common-task keywords (`Page::keywords`) and the help line under the page's title. Each result shows where it lives (`Administration › Security › Access › Roles`, `Account › My settings › Password`) without cluttering the row with keywords. A section result shows its title and the page path. Opening it goes straight to that section, on the right tab when the page has tabs. Use ↑/↓ and Enter to open a result. Escape or a click outside closes the dialog. On a phone it fills the screen.
- Complete names and parts of names appear in Pages or Account, followed there by pages found by common-task keywords, cross-field words or their help line. Close spellings appear in Close matches, below the other results.
- For a person who may search records, the same dialog lists records between Pages and Account once the query is two characters long: a group per kind (Contacts, Companies, a Domain's kinds), each row the record's name with its facts underneath, a record that is no longer current marked with its state, and "All results" for the `/search` page. Records come from the server (`apps/base/search/README.md`); "Nothing found" waits for them.
- Theme, clock mode and pins belong to the account. They are not `localStorage`.
- Pinned pages are a row in the top bar from `lg` and the Pinned pages dropdown below it. Drag a pin to reorder, or use its Move earlier and Move later buttons, shown beside it with Open in a tile and Unpin (in the bar, while the pin is hovered or focused). After a move, focus stays on the pin and a screen reader hears its new place ("Moved Contacts to position 1 of 3."). Pinning or unpinning from the sidebar, the page header or the bar is announced the same way ("Pinned Contacts.", "Unpinned Contacts."). A pin, unpin or move that does not save shows the error flash "Unable to update pinned pages." and leaves the saved pins drawn. Other open tabs of the account follow a pin, unpin or move without a reload.
- "Viewing as … · Stop" appears only while impersonating.
- A platform-operator row appears in the account menu. Operator-only screens carry their own caution where reach is unfiltered.
- Navigation groups shared records (Addresses, Companies, Contacts, Documents, Products, Reports, Teams) under Core. Chevrons toggle groups, the active route uses the installation accent, and its ancestors are accented. A page joins the menu when it ships. Staff items follow the `order` their module declares, then the label, the same rule as the portal menu. A tenant's own sibling order still comes first. See [the menu contract](apps/base/menu/README.md) and [tenant menu order](apps/base/menu_order/README.md).
- An empty menu says no destinations are available and names the recovery.

## Tiled workspace

`/workspace` shows several pages side by side. *built* (`apps/base/tiling/README.md`)

- Each tile is a same-origin frame of a normal page. Framed pages render without chrome.
- The tree is in the address. Back, Forward and copied links work.
- Pages open by splitting the tile with the most room.
- Pin a named layout to the top bar; its address holds the tile tree.
- Keyboard mode: `Ctrl+.` enters, single keys move, swap, resize, flip and close. Escape leaves.
- Each tile has Move, Flip and Close controls. Tiles can follow a record selected in another tile.
- Below `lg` one tile shows at a time. The chat tile is a tab there; focusing it shows the chat, and the previous page stays a tab.
- Inside a tile, pages never write `history` themselves.
- The AI tag opens the chat page as a narrower tile beside the current page. The existing tile keeps about two thirds of the width. A chat tile that is already open is focused instead of opened again.
- The AI bot shows a page with `core.agent.chat.show`. It moves the main tile only after the person asks to be shown a page. Otherwise it offers a Show link in the chat or opens a new tile. One Back step returns to the previous page. The path is a page on this Bilibi that the person can open. When no chat tile is open, the answer says so and is not an error. See [ADR 42](docs/architecture/decisions/42-ai-bot-chat-window.md).

### Drag and drop between tiles *built* (`apps/base/records/README.md`, Drop targets)

- **A shortcut, never the only way.** A row of a list, or every ticked row, can be dragged onto a tile that accepts that kind of record. Every drop target that is a page is also offered by `AddToMenu` on the row and on the selection bar (a direct icon link when there is one target, or a "More actions" menu when there are several), a plain link that opens the same review and returns to the source list if cancelled, so a phone, the keyboard, a screen reader and an AI assistant reach it without dragging.
- **Only tiles that accept the records light up** while a drag lasts (a dashed selection-line outline and the action's name); the one under the pointer fills. A tile that does not accept them shows no change and refuses the drop.
- **A drop opens the target's own review**, the dialog its button opens, with the record chosen. Nothing is written until the person confirms, and the confirm runs the target's existing operation: its permission check, rules and history. A drop carries references only (`kind:id`) and the target re-reads every record under the person's own scope.
- **Rows are draggable only when a page the person may use accepts their kind;** the menu shows the same targets. A target that takes fewer records than are ticked stays in the menu, greyed, saying how many it takes.
- **A target inside a panel has no page of its own.** The company Desks panel takes staff dropped on it, and its **+ Desks** button is the way there without dragging. It has no `AddToMenu` item, because a source row cannot name the company the panel belongs to. A drop opens the same **Add desks** review with the person chosen, and the panel says why it refuses (no permission, already has a desk).
- **Touch has no drag, and the button is its equivalent.** Browsers do not offer HTML5 drag and drop on a coarse pointer, so on a phone or tablet the person assigns desks with the **+ Desks** button and its searchable multi-select. Nothing is lost: it runs the same review and the same operation as a drop.

## Writing and tone

Interface copy follows [ASD-STE100](https://www.asd-ste100.org/) Simplified Technical English, adapted for screens. Bilibi does not use the aerospace word list. Use the words in [docs/GLOSSARY.md](docs/GLOSSARY.md).

**No AI-speak. It blocks a merge.** This covers subtitles, section descriptions, field hints, empty states, dialogs and messages.

- **Default to no subtitle or help text.** Add one only when a person would otherwise make a mistake. One exception: a term only Bilibi uses may take one short sentence saying what it is.
- **Then one short sentence** a colleague would say aloud, about what the person gets or does next.
- **No internal words:** principal, capability, scope, effective, bounded. The glossary keeps some of them as labels on administration pages; help text never uses them. One exception: the sentence saying what a term is may name that term, and no other internal word.
- **No unasked reassurance** ("Your data stays safe", "You can change this later").
- **No explaining how the system works** behind the page: how filters relate to the top bar, how reports roll up, which rows are hidden.
- **No stacked clauses.** One idea, no semicolon chain.
- **Keep a warning that prevents a mistake,** such as "This cannot be undone."

The rest of the standard:

- **One sentence, one instruction.** A sentence gives one instruction or one fact. Write an instruction in the imperative and in the active voice.
- **Short.** A procedure stays within 20 words. A description stays within 25. A title, label, badge or hint is usually much shorter. Titles and section headings are short noun phrases, never sentences.
- **One topic.** A paragraph, a hint and a dialog have one topic.
- **One word, one meaning.** Use the glossary word for that thing on every screen. A word does not take a second meaning. Technical names and technical verbs are allowed: tenant, posting, journal, SST, e-invoice. Do not replace an existing term with a longer description of it. A roundabout description makes the reader guess which term is meant. Name the thing.
- **No doubtful pronoun.** Do not write it, they or this when the reader could point at two nouns. Repeat the noun.
- **No possessives on things.** Write "the desks of this person" or "desks in this company", not "its desks" or "the company's desks". People own things: "your password".
- **No stacks.** Do not use a verb's -ing form as a noun. Do not put more than three nouns in a row.
- **Literal sentences.** This is part of the same standard. Write short, plain, literal sentences. Avoid a long abstract rule, clauses chained with semicolons, a riddle for a closing line, and a clever cadence. "One choice covers every schedule below; withdrawing it stops work before it starts." names nothing. Write "Turn this off to stop every schedule below."
- **Scan before reading.** Headings, labels, badges, counts and table structure carry the workflow. Do not explain what a visible label already says.
- **Put information where it acts.** A page title stays true across tabs. Tab guidance lives in the tab.
- **Consistency.** Same thing, same look, same place.
- **Sentence case.** Titles, buttons, labels, options and badges raise only the first word, proper names and acronyms ("Set up", "Past due", "Step-up 2FA", "AI Connect", "Tax ID"), never "Set Up" or "All Events". The shared badge raises the first letter of a stored lower-case value ("draft" reads "Draft") and nothing else. Stored data such as role names stays as written.
- **British spelling.** Use British spelling across every screen: "customise", "customisation", "finalise", "finalised", "ageing", "organisation" (when referring to external organisations), "colour", "cancelled". Keep code identifiers, URLs, JSON keys and HTML standard attribute values (such as `autocomplete="organization"`) as their protocols expect.
- **Labels and names.** Use “Label” for display text someone chooses for a defined thing, with an example such as “Example: Sales Manager”. Keep “Name” for people, companies, tenants, products and files.
- **Calm.** No urgency, no badge spam, no dark patterns.
- **Values.** Values say what they are: never show a lone code, number, date or word the reader has to decode; put what it is beside it.
- **Details.** Every expandable summary names what it contains.
- **Name what is inside.** Tabs, cards, folds, columns and buttons name the concrete nouns they hold (`Activities`, `Contact & address`, `Kind`), never catch-alls (`Everything else`, `Extra fields`, `Other figures`, `Metadata`, or `Details` on a lone primary card) or internal type names (`Shape`).
- **People act.** Describe actions as things people do, not things companies or other objects do.
- **Plain language.** Write for the person doing the work. Show the idea, not its internal code. Name a thing for what it is: a calculator is a "calculator", commands to install something are "Installation commands".
- **Never "your developer".** A label or sentence never sends the reader to another person ("Code for your developer", "Ask your developer to test it first"): the reader may be that person, and the others learn nothing. Say what the thing is and let the reader decide who acts.
- **Facts, not advice.** State what is true in one short line ("Works with Bilibi 0.2.1") and stop. No paragraph of cautions, and no instruction for a step the control already makes plain ("Run these in your local code folder, then test it in the browser").
- **True words.** Fact-check every word against what this page does for this reader: "Manage" on a read-only page is false; "Add the first rate" is false once a rate exists.
- **No product notes.** Notes for builders ("Draft, awaiting accountant review" on a template) never show to users.
- **2FA.** Say "2FA", not "two-factor" or "MFA".
- **Permission refusals.** Use `bilibi_ui::forbidden("...")` (`You do not have permission to {action}. Ask your administrator if you need access.`), `bilibi_ui::forbidden_without_permission("...", "...")` (`You do not have permission to {action}. Ask an administrator for the {permission} permission.`) when naming the specific permission to ask for, or `EmptyState::forbidden("...")` for tenant-level refusals, and `bilibi_ui::forbidden_server_owner("...")` only for server-wide settings such as software updates. Say "Ask your administrator" (or "Ask an administrator" in `forbidden_without_permission`), never "operator", "tenant owner", "session manager" or "your admin".
- **Stale records.** Use `bilibi_ui::stale_record()` (`Someone else changed this. Reload and try again.`) when another edit changed the record first.

| Before | After |
| --- | --- |
| Which operations ask for the account holder's 2FA code before they go ahead | Set the actions that require 2FA. |
| Every live company in this tenant | *(removed: the title says it)* |
| Lowercase letters, digits and underscores. Unique within this tenant. | Lowercase letters, digits and underscores. Must be unique. |
| One choice covers every schedule below; withdrawing it stops work before it starts. | Turn this off to stop every schedule below. |
| This filter does not change the current company in the top bar. Each account opens in its named company. | *(removed: explains internals)* |
| Reports roll amounts up in the base currency. A company can use its own. | *(removed: explains internals)* |
| Companies you cannot work in are not listed. A row shows one company in its own currency; figures are never added across companies… | *(removed: explains internals)* |
| The book and fiscal calendar of each company you can work in | Company books you can access |
| Leave empty to set it when you issue. | Leave empty to use the actual date of issue. |
| The numbering the document takes when it is issued | Issued ref no, settings *(with a link icon to the setting)* |
| A draft has no number and posts nothing until you issue it. | Draft: no ref no and no posting until issued. |
| Not set. Conversions to the base currency are refused until you choose one. | Required for currency conversions. |
| No exchange rates yet. Enable the currencies you trade in, then add a rate. | No exchange rates yet. *(with an "Add a rate" button; no step before it)* |
| Check a conversion / Try the conversion other modules use… | Currency conversion calculator *(no hint)* |
| Code for your developer | Installation commands *(a row icon that opens them with a copy icon)* |
| Version 0.2.0 supports Bilibi 0.2.1. There is no test record for the exact code running here. Ask your developer to test it first. | Works with Bilibi 0.2.1 |
| Run these in your local Bilibi code folder, then test it in the browser. | *(removed: the commands say it)* |

The Interface copy check (`scripts/interface-copy.py`) warns on these tells in the text a change adds (answer each warning under `## Interface copy` in the pull request) and fails on newly added hand-typed `"You do not have permission"` strings outside `apps/base/ui/src/feedback.rs` and `apps/base/ui/src/lists.rs` unless `--warn-only` is passed. `python3 scripts/interface-copy.py --whole-tree` reports all tells for every user-visible string in the checkout, including a mounted Domain or Extension, grouped by file, and exits 0.

## Page review checklist

Run this on every page you changed, in the browser at `APP_ORIGIN`, once with a mouse and once in touch mode (DevTools device emulation, coarse pointer). Every answer must be yes.

1. Is every subtitle and hint needed to prevent a mistake or to say what a term only Bilibi uses is, and is it one short sentence a colleague would say aloud? A sentence saying what a term is may name that term, and no other internal word. Remove the rest.
2. Is every word true for this page and this reader (no "manage" on read-only, no "first" once done)?
3. Is every text free of internal words (except a term in the sentence saying what it is), unasked reassurance, stacked clauses, product notes and how the system works behind the page?
4. Does the copy use the glossary word, one instruction or one fact per sentence, in the active voice, with no roundabout description, no doubtful pronoun, no "your developer" and no advice paragraph where one fact does?
5. Does every page lead forward, with no loop between two pages and no dead end?
6. Does every "Go to X" land on the exact place to act, and does a finished step land on the next one?
7. Does every empty state and every list row offer its next step?
8. Is every prerequisite settable in place, rather than "do it on another page first"?
9. Can every popup be closed with Close and Escape in every state, including after an error?
10. Is every on/off a `Toggle`?
11. Is header navigation the standard button, and Back the standard `BackLink`?
12. Is every coded choice a searchable combobox with code and name, finding common names too?
13. Do results update live, with no Convert or Calculate button?
14. Does `AddToMenu` ("More actions", or a direct icon link when there is only one) hold only actions that take the record to another module, with local ones (edit, delete, archive, on/off) as plain icon buttons on the row?
15. Do sections, cards, toolbars and tables keep the standard gaps, with nothing touching, and do icon and close buttons stay inside their box on a touch screen? Do cards in a row line up? Can you read every summary value in full?
16. Does every refusal, gate, check and confirmation stop a real risk, and does the page pass the rest of the [friction test](AGENTS.md#productivity-and-joy-are-held-as-strictly-as-security)?
17. Does the page pass the [design rule](AGENTS.md#productivity-and-joy-are-held-as-strictly-as-security), with desktop and phone screenshots in the pull request?

How to build each part with the shared components: `apps/base/ui/AGENTS.md`.

## Accessibility and resilience

Shared shell and controls meet WCAG 2.2 AA, except target size (SC 2.5.8, 24px) for sidebar rows on a fine pointer, which the owner waived on 2026-12-11 for the compact sidebar; a coarse pointer keeps 40px. `scripts/contrast.py` checks the text and focus tokens after `./scripts/build-assets.sh --check` ensures asset dependencies are installed; CI runs it. A page-level scan is not in that job: the unmounted platform has no database, session or mounted domain. For running local pages, `scripts/rendered-page-checks.mjs` measures desktop and phone widths and prints layout warnings without failing a build; see [Rendered page checks](docs/runtime-parity.md#rendered-page-checks).

- Text, including `ink-faint`, is at least 4.5:1 on `surface`, `canvas`, the sidebar and a sunken row, in light and dark.
- A section name and the current choice use `brand-ink`. The caret and the inset bar stay the lime marker.
- Focus is a 2px `focus` outline, 2px outside the control, at least 3:1 on white, the sidebar and a sunken row. A field's focus border stays `brand-strong`.
- The shell and the portal open with "Skip to content", which moves focus to the main panel.
- A sidebar row is 16px on a fine pointer from `lg` up, 24px on a fine pointer below `lg`, and 40px on a coarse pointer. The account control and a status-bar tag are at least 24px on a fine pointer and 40px on a coarse pointer. A sidebar pin or tile button stays one line tall on a fine pointer, so the row stays 16px from `lg` up, and 40px on a coarse pointer. Below `lg` there is no tile button. The row's type stays 12px.
- Dialogs trap focus and return it when they close.
- Loading, empty, error, disabled and permission-denied states are part of the design.
- `prefers-reduced-motion: reduce` collapses CSS motion at the platform level. Components add no motion variants.
- Pages stay understandable when a connection drops. Server-rendered content stays, and a drop that lasts longer than two seconds is announced; a shorter one resumes quietly.

## Planned

| Item | Status |
| --- | --- |
| Distributed notification fan-out | Not built. Broadcasts are process-local |
| TLS for PostgreSQL connections | Not built |
