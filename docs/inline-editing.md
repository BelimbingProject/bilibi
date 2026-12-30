# Inline editing

A record page edits its facts in place: there is no separate Edit button or
`/:id/edit` route. The shared pieces are in `apps/base/ui`:

- `src/inline.rs` — the typed models `InlineField`, `InlineEdit`,
  `InlineLongText`, `InlineChoice`, `CommitOutcome`, and the per-fact outcome
  bookkeeping `CommitStatus`/`CommitStates`.
- `templates/inline.html` — the `inline_edit`, `inline_long_text`,
  `inline_choice` and `commit_status` macros.
- `assets/inline.js` — the `InlineEdit`, `InlineLongText` and `InlineChoice`
  hooks, and `SavedFlash`, which raises the success flash for a save. It is
  served with the form hooks at `/assets/hooks.js`.

## Lifecycle

The fact is read-first: a trigger button shows the stored value (an em dash, or
the owner's `placeholder`, when empty) with a pencil on hover/focus.
`InlineField::hint` adds one short plain sentence under the fact, like a
field's hint; the trigger and the editor are described by it.
The trigger's name is the owner's label. In a list of like editors, where the
label alone repeats on every row, call `InlineField::name_with_text()` with a
label that names the row's item: the trigger is then named "label: shown text"
from the page itself, so it holds its visible text and follows it after a save.

| Fact | Opens on | Commits on | Cancels on |
| --- | --- | --- | --- |
| `InlineEdit` | click, Enter, Space, F2 (caret at end), a typed character (replaces text) | Enter, blur; native date inputs commit on change | Escape |
| `InlineLongText` | click, Enter, Space, F2, a typed character (replaces) | blur (Enter adds a line) | Escape |
| `InlineChoice` | click, Enter, Space, F2 | `change` of the editor control named by the field | Escape, focus leaving the editor |

Enter and Escape return focus to the trigger; a blur commit leaves focus where
the person put it. An unchanged value sends nothing, and an emptied text value
sends nothing unless the owner calls `allow_empty()`. Text is trimmed;
long text and choice values are sent as entered.

A commit raises the field's `save_event` (default `save_field`) through the
queued transport with `{id, field, value, fact, original}`. While its own reply is
outstanding the fact is `aria-busy` and shows "Saving…"; an unrelated patch
never ends that state. The server renders the read value, and the hook never replaces it with typed text, so a refused save leaves the stored value on screen.

For a date-time field, set `InlineField::timezone` to the zone used for the edit value and use `display_html` for the shared timestamp markup. The hook shows the zone captured when the draft opens and sends it as `timezone` with the commit. Interpret the input in that zone even if the reader changes the top-bar setting during the edit.

## Owner responsibilities

The owner authorizes, validates and persists every intent; the browser draft is
never treated as stored.

1. Render each fact with a stable `id` and its stored edit value. If the
   owner needs a record version for its write contract, supply it through
   `InlineField::version`. The live endpoint reads the current fact and
   compares its `comparison_value` (or edit value when absent) with the editor's `original` before passing
   the current record version to the owner. A stale write triggers a fresh
   field check before another attempt. The server makes at most three write
   attempts. For date-time fields, set `comparison_value` to the exact stored instant so two occurrences of the same clock time during a daylight-saving change still count as different.
2. Re-check the capability on every save. A forbidden write is the whole
   outcome: call `CommitStates::clear_saved`,
   re-render the facts the actor can no longer edit with `readonly()` (which
   discards the browser draft) and say why in the `LiveBody` notice. Do not
   return `Error::Forbidden` or `Error::Internal` for a refused write: the live
   transport treats those as fatal and clears the whole page.
3. Record each outcome with `CommitStates::put`. A success (`CommitStatus::Saved`) draws nothing beside the fact: the browser answers it once with the standard success flash ("Saved.", cleared by itself after the flash timeout), which every page with in-place editing gets without raising a flash of its own; do not add a badge, a "Saved" line or a page flash for the same save. The flash comes from the status being drawn: the inline editors and `InlineForm` draw it themselves, and a fact with no inline editor draws `CommitOutcome` beside it (`CommitOutcome::saved` beside a picker or select that shows its own refusal). A refusal stays on its fact until that fact is committed again. Word refusals with `CommitStatus::refusal(label, submitted, reasons)`, which repeats at most 60 characters of the rejected value, or names the field when the value was cleared. A reason in lower case continues the field (`"+60 3" was not saved: Phone should be at most 3 character(s).`); a reason that starts in upper case is its own sentence (`Address line 1 was not saved: Enter at least one address fact: a street line, a locality, a postcode or a country.`), and the refusal ends with one full stop either way. Never pass a secret as `submitted`. A write that failed for a reason with no noun of its own reports `CommitStatus::failure()` on its fact.
4. For a choice, render the editor with the shared `Field` select or
   `Combobox` (no `data-event` of its own) and pass its committed label as
   `display`. For several choices, render a `MultiSelect` named exactly as the
   field (it appends `[]`), with `in_fact()` so the fact's label takes the
   heading's place, with the held codes as `values`, the field's value
   being those codes joined by `,`, and `allow_empty()` so all can be
   unticked: ticks keep the editor open, and leaving it or Enter commits the
   ticked codes joined by `,` (`bilibi_custom_fields::codes_value` reads
   them). The choice vocabulary and its validation stay with the owner.
   Give the editor no width of its own: inside a fact it fills the fact's
   floating-field box (`[data-fact]` in `assets/css/record_facts.css`). The owner may change the available choices on every render; no client-side vocabulary or separate refresh event is needed.

The choice shell retains its editor while active, while a reply is outstanding, or while a refused/unconfirmed draft is kept. An idle shell adopts the latest owner-rendered editor, including background changes; a kept draft is released only by its confirmed save or cancellation. This refreshes both native select options and Combobox choices without replacing the trigger or moving focus. A background patch never acknowledges a pending write or replaces an active
draft's original value. The live transport sends commits in order and matches
each reply to its draft. A later save on the same fact waits for the earlier
reply so its baseline can advance on confirmed success.

## Outcomes

| Outcome | Where it shows | Lasts |
| --- | --- | --- |
| Saved | The shared success flash (`SavedFlash` in `assets/inline.js`, outlet `#live-feedback`), announced politely by the flash's live region | Until the flash clears (`AUTO_DISMISS_MS`) |
| Refused, failed, conflict | Beside its fact, `role="alert"`, described by the trigger | Until that fact is committed again |

`CommitStates::put` gives each save a unique number (`data-save-seq`), so a patch or a redrawn list never flashes the same save twice. A bare `CommitStatus::Saved` that does not pass through `put`, or a recorded save that no shared component draws, flashes nothing.

## Draft recovery

A validation refusal or an unconfirmed commit in `InlineEdit`, `InlineLongText` or `InlineChoice` keeps its draft and original value; `InlineLongText` reopens with the refused draft visible so multi-line text never appears lost, while single-line and choice facts restore the draft when opened again. Escape discards the draft and hides the refusal without swallowing a second Escape. A field conflict shows the stored winning value and clears the refused draft so the next edit starts from that value.

For server-searched facts, see [`InlinePicker`](../apps/base/ui/README.md#record-references); the owner handles its search and save outcomes.

## Running specimen

`apps/web/examples/u5-inline.rs` serves `/inline-reference` with an in-memory
record per tenant (no unit-test runner). Run it against an isolated, migrated
database (it installs the walkthrough fixture itself):

```sh
DATABASE_URL=… APP_ORIGIN=http://127.0.0.1:4100 BIND_ADDR=127.0.0.1:4100 \
  ./bilibi cargo run -p bilibi-web --example u5-inline
```

Sign in, open `/inline-reference`, and exercise: commit by Enter and by blur,
Escape cancel, an unchanged value, a too-short name (validation refusal and
reopened draft), `Unavailable` as relationship, `server-error` in a text
fact (failed write with draft kept), "Make readonly" after a refused save (the kept
draft is discarded; a save still in flight is refused with a notice and the
page stays), "Refresh facts" while a draft is open (draft survives), and the
same fact saved from two tabs (field conflict).

The relationship select cycles Customer → Vendor → Partner → Customer; the region Combobox cycles Malaysia → Singapore → Australia → Malaysia. Each render offers the current and next choice plus Unavailable (always refused). Commit two successive changes without reloading: the second choice must come from the updated owner vocabulary. While another tab changes the record, keep an active query or a refused draft open, then verify that its focus, value and original field value survive; Escape discards it and exposes the latest choices. Reopen during Saving, queue a second choice, and verify that an earlier reply does not settle or replace the later draft.
