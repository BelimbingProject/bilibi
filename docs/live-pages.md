# Module live pages and panels

The shared contracts are in `apps/base/ui/src/page.rs`; socket dispatch and guards
are in `apps/web/src/live.rs`. Company implements the contracts in
`apps/core/company/src/web.rs`. Base UI keeps the context/error types generic so
it does not import Security or Core.

Contribute the same `PageService<Scope, Error>` used by HTTP. Implement
`Page::mount` to return a fresh `LiveState` for each socket mount; enable
`PageBody.live` only for a page with a mount adapter. Store typed business state
in that owner, decode a bounded module event enum there, and render escaped HTML
through its templates. The default mount adapter declines live operation.

Every update receives a freshly guarded scope and the server-owned credential. The owner still authorizes record reads and mutations through its service APIs. State should change only after validation and successful reads or writes.

A failed action leaves the page and draft open, including when the action needs a permission the reader lacks or the chosen item is missing. A denied parent route or a background read that loses access to the record returns through the HTTP guard. A temporary server failure keeps the mounted state.

Base Session announces a session ended on purpose (logout, an operator's termination, a credential change) or removed by the expiry sweep. Each socket returns through its page and closes. The guard forwards the browser to sign-in with the expiry message. A signed-out staff page goes to `/` instead ([Base Session](../apps/base/session/README.md#ending-a-session)).

The socket boundary is bounded per server by Base Session's operator settings, on `/live` and `/portal/live` alike (`live::Limits`). A session may keep `session.live.sockets_per_session` sockets open (default 16); a portal customer may keep `session.live.sockets_per_customer` across all their sign-ins (default 16). Staff and portal each have an independent `session.live.sockets_total` capacity (default 5,000 each), so portal traffic cannot take staff places. One more upgrade is refused with 429; closing a socket releases its session, account and side places. A session may send `session.live.messages_per_minute` text messages across its sockets (default 240); an excess one is answered with a non-clearing error, naming its `request_id`, before it is decoded, so it reaches no route admission, Authz decision, owner or session activity, and a socket that keeps sending past the budget is closed after 100 refusals in a row. Binary upload chunks have their own `session.live.chunks_per_minute` budget (default 6,000); exceeding it closes the sending socket before storage or owner work. The upload bytes every page on a server holds in memory, staff and portal together, fit `session.live.upload_buffer_bytes` (default 1 GiB): a chunk that would pass it marks its entry `busy`. Empty chunks and completed-entry replays do no work and never re-run owner refreshes; zero-byte files finish at registration.

## Transport

**Two sides, two sites** ([ADR 16](architecture/decisions/16-customer-accounts-and-portal.md), [ADR 34](architecture/decisions/34-two-sites-listener-boundary.md)). Staff pages use `/live` with `__Host-bilibi_session` on the staff listener; a tenant's customer portal uses `/portal/live` with `__Host-bilibi_customer` on the public listener. The page names its socket on its `[data-live]` element (`data-live-socket`, default `/live`; the portal layout sets `/portal/live`). The portal socket mounts only portal routes and `EmbedContext::Portal` panels, never the shell's panels, and draws the portal layout; a step-up a portal page owes floats the portal's own prompt (`/portal/account/two-factor/confirm`) over placeholders at the requested address, then mounts the page in place. Everything below holds for both; `live::Side` in `apps/web/src/live.rs` is what differs.

`/live` validates cookie and Origin and proves the signed-in session. It does not
require a Company capability. The page is selected by the discovered GET route,
using the same literal/parameter precedence as HTTP, and its framing/access
requirements are checked before mount. Paths are local absolute paths, without
query or fragment; query values travel separately. Percent-encoded path segments
are decoded once and encoded path delimiters, control bytes and invalid UTF-8
are refused. Public HTTP pages remain independent of this authenticated socket.

Client intents use these shapes (an optional unsigned `request_id` is echoed):

```json
{"type":"mount","path":"/companies","params":{"q":"Company"},"request_id":1}
{"type":"navigate","path":"/companies/1","params":{},"in_place":true,"request_id":2}
{"type":"params","params":{"page":"2"},"path":"/companies","request_id":3}
{"type":"event","target":"page","payload":{"type":"sort","field":"name"},"request_id":4}
{"type":"event","target":"counter-a","payload":{"type":"increment"},"request_id":5}
{"type":"step_up_setup","request_id":6}
```

Mount/navigation creates new state and drops old state/subscriptions. Params
updates the current owner; its optional `path` is the browser's pathname after
Back or Forward, which keeps the mounted state when the same service and
operation serve it (its route parameters join the params, after the query) and
mounts the named page otherwise. A page may also move itself among its own
routes by returning `LiveBody.path` (the workspace opening a published layout at
`/workspace/shared/{shared}`): Web resolves it, requires the mounted page's service and
operation, guards the new route's access and refuses any other page's path. `page` targets its state; any other module target must
be a mounted panel ID: a server-declared page panel, or a shell panel. Outside
framed pages Web mounts permitted `EmbedContext::Shell` contributions once per socket under the element ID derived from each slot. For example, `shell.search.records` maps to `#app-search-records`. The optional `shell.diagnostics` embed has a two-second budget for shell rendering, mounting and refresh. A failed diagnostics mount skips the embed. A failed diagnostics refresh, including an access refusal, sends an empty panel. Web drops other shell panels when access is refused. Client payloads cannot choose an embed, operation, service, tenant, account or record binding.

Responses are `page` (complete `#app`, an `unchanged: true` acknowledgement when the initial mount carried a matching `body_digest` or to close a [page opened in place](#pages-opened-in-place), a `body_only: true` `#app-content` update on same-path `params` updates, on a person's event that wrote nothing and on a person's event that left the shell unchanged, canonical URL, notice and row count), `fragment` (one panel's complete root element with its existing ID), or `error` (message, target and clear flag). Accepted user events echo the request ID; background updates use null, and one that would repeat what the browser already holds is not sent. A rejected intent with a valid request ID also acknowledges that ID. Canonical query values are encoded by Web, never supplied as a client URL. A mount or Back keeps the browser's address while the page's canonical query only adds values it left out, so a list opened at its bare path stays there; a page that drops or corrects a value the address carries replaces it with the canonical one. After that the URL is written only when the canonical address changes: user navigation/query changes push history, background refresh and history corrections replace it. A popstate that changes only the fragment leaves the page as mounted, since a remount would drop what was typed, so an ordinary `href="#id"` link keeps its native behaviour. A link marked `data-focus-link` (an error summary's link to its field) takes focus to its target instead, opening any closed `details` around it, with no history entry. Browser Back opens the historical URL [in place](#pages-opened-in-place), except within a page that owns panel query namespaces (same pathname only) or marks an element `data-history="params"` (the tiled workspace): there a Back or Forward is a `params` update of the mounted state, so the DOM it keeps is reconciled rather than rebuilt. A page inside a workspace frame never adds a history entry: its address changes are replaced, a plain same-origin link click becomes `location.replace`, and `bilibi:location` is raised on its `window` after each address change so the workspace can record where the tile went.
`page` and `fragment` also carry the owner's `LiveBody.events`, which the
browser dispatches after patching as `window` events `bilibi:<name>` with the
pushed detail; the stored-secret reveal uses
`secret:reveal`. Never push a value the owner has not just reauthorized.

A non-empty `LiveBody.notice` (`Option<(StatusKind, String)>`, carried on the wire as `null` or `{"kind", "message"}`) appears in the shared flash with that kind (`Error` for refusals and failures, `Success` for completed writes, `Info` for informational notices), unless the reply already rendered the same visible feedback. The fallback `#feedback` region is screen-reader-only, so a notice never changes the shell's height. A page that already renders a typed flash or panel notice keeps its own message and kind. The host records refused and failed page events in Base Audit ([Refused actions](../apps/base/audit/README.md#refused-actions) says which it sees), so a page sends a refusal of its own as that `Error` pair on `notice` and never calls `record_action` for it. Mounted states take or clear `notice` after emitting it so refreshes and unrelated actions never revive a stale notice; the browser also deduplicates repeated non-event notices for the same page or panel, while the reply to a person's own event shows the notice again after dismissal if no flash with that text is showing, and a reply for another page path clears the live flashes.

A reply that sets `LiveBody.redirect` to a local path may also set `LiveBody.flash`
(kind plus the source's copy, e.g.
`Success`, "Company created."). The host holds it for that session
(`apps/web/src/landing.rs`, 60 seconds, text never leaves the server) and the
session's next navigation to that path renders it once in the flash group. A
flash without a redirect is dropped; an OAuth callback never carries one.
Closing that message only hides it: it belongs to no page, so the page it
landed on receives no `clear-flash` event and needs no handler for it.

The browser adapter supports `data-target` on event buttons/forms; a button or
form without one reports to the nearest `data-target` ancestor (a mounted
panel's root element), else to the page. It also supports these DOM events:

```js
document.dispatchEvent(new CustomEvent('bilibi:event', {
  detail: {target: 'counter-a', payload: {type: 'increment'}}
}));
document.dispatchEvent(new CustomEvent('bilibi:navigate', {
  detail: {path: '/companies/1', params: {}}
}));
```

The socket processes events sequentially. **A complete encoded JSON intent may contain at most 1 MiB of UTF-8 bytes**, including its request ID (`bilibi_ui::LIVE_EVENT_LIMIT`). This budget is independent of upload chunks and carries multiple long-text fields. The browser serializes and checks every intent before queueing it, including while disconnected. An oversized intent is never sent: its source settles, its callback receives an error, and a persistent shared error flash explains that the draft is kept and asks the person to shorten the text or use a file upload.

Web rechecks the encoded length before decoding a module event. A stale or custom client above the event budget receives an `error` with its valid request ID, target and `clear: false`; no module handler runs and the socket remains usable. A separate 2 MiB frame/message cap (`bilibi_web::live::FRAME_LIMIT`) bounds socket allocations while allowing these refusals. A peer exceeding that hard cap may be disconnected; Web attempts an error reply, and the browser keeps drafts on an unconfirmed disconnect. Binary uploads still carry at most `CHUNK_SIZE` (64 KiB) plus their eight-byte header, checked independently.

Form authors follow [Shared UI's form-size rule](../apps/base/ui/README.md#form-size): field limits must match owner validation, and their combined encoded content must fit the event budget. A per-field character maximum alone cannot bound a repeating form's event.

## Pages opened in place

**A plain link to another workspace page, Back and Forward open the page inside the shell already on screen** ([ADR 49](architecture/decisions/49-pages-open-in-place.md)). The browser sends `navigate` with `in_place`, the server mounts the page as for any mount, and the reply replaces the old page's content.

A page author does nothing for this. What to know:

| Question | Answer |
| --- | --- |
| Which links? | Every same-site `<a href>` clicked plainly. A modified click, `download`, `data-method`, `target` and another site keep the browser's own behaviour. |
| Which pages? | Live pages in the workspace shell. A page with no live state, a page that asks for 2FA, a standalone review, a workspace tile, the portal and public pages load in full. |
| What if the server cannot mount it? | It answers `{"type":"page","redirect":"<address>","in_full":true}` and the browser loads the address. HTTP then draws the refusal card, the 2FA cover or the missing record's redirect. The browser remembers the path and sends the next click straight there. |
| When do the page's panels come? | Right after the page. A page with panels is sent as soon as its own body is drawn, and its panels follow in a second reply to the same request, so a slow panel never holds the page back. An `unchanged: true` page ends that reply and carries the settled address. |
| The tab's title? | A workspace page's full `page` reply carries `title: {page, product}`. `page` is the name from `Page::title`. It is null for a route with path parameters, and the browser then takes the page's `h1`, so a record page shows the record's name as its heading. |
| Scroll and focus? | A link starts at the top, or at the fragment it names. Back returns to where the page was left. Focus goes to the page's visible `autofocus` control, else to `#app-content`, and `#page-announcer` says the title. |
| Drafts and dialogs of the page left? | They go with it. The old content is removed whole before the new page is put in, and until the reply arrives the old page's events, params and uploads are not sent. A submit, button or other press that is not sent says so, also on the page that follows. Debounced typing and the browser's own reports (`passive: true` on a hook's `bilibi:event`) are dropped quietly. |
| No answer? | A page change never waits longer than a full load would need to start. With no page after 3 seconds, or when the same link is pressed again, `live.js` drops the socket and loads the address the ordinary way (Back and Forward reload it). A late answer is not drawn. |
| Another navigation while a page is opening? | When the page on screen may stay (a download, a mail link), `live.js` drops the socket and reconnects, so the server holds the page shown before anything more is sent from it. Back or Forward to a page that cannot be drawn in place is an ordinary load instead: the page left closes its socket for good and sends nothing more, and a press on it after 10 seconds loads the address shown. |
| After an update? | A full `page` reply carries `assets` (`bilibi_ui::Assets::document_version`). When it differs from the document's `<meta name="bilibi-assets">`, the next link and Back load in full. |
| A dropped socket, or an error instead of the page? | The page change in flight loads its address in full. While the socket is down every link is an ordinary link. |
| When does the address change? | With the content, just before the new page is put in, so its hooks read their own address. `bilibi:location` follows once the page is in. |

A reply to `navigate`, or to a `params` Back that named another page, carries `mounted: true`. That flag is what tells the browser to replace the content. A reconnect's `mount` reply is still reconciled into the page on screen, so drafts stay.

`bilibi:navigate` opens its page the same way, and falls back to a full load when the page on screen cannot ask.

## Compressed replies

**A live reply of 1 KB or more goes out compressed, about a tenth of its size.** `live.js` asks for it (`deflate=1` on the socket address) when the browser has `DecompressionStream`; any other client, such as a walkthrough or an old browser, keeps getting plain JSON text. A compressed reply is the same JSON as raw deflate in one binary frame. The page unpacks replies in the order they were sent, and handles the close of the socket after the last of them.

Web applies credential protections in `apps/web/src/live_frame.rs`:

| On the page | How it is sent |
| --- | --- |
| Session form tokens and signed media credentials | Stored separately from the compressed parts of the reply |
| A key, a password or an access link | The whole reply goes out uncompressed. The element carries `data-secret-shown` (`bilibi_ui::SECRET_SHOWN`) |
| Everything else | Compressed, each reply alone: nothing is carried over from an earlier reply |

`SecretInput`, any password field with a value and `copy_box(secret=true)` mark themselves. A page that shows such a value another way puts `data-secret-shown` on the element.

## Browser adapter

`apps/base/ui/assets/live.js` and the `live_*.js` files beside it, served together as `/assets/live.js`, are the browser half. It owns the following behaviours:

- **Queue and request IDs.** The browser sends new intents in order with increasing `request_id` values. Except for password submissions described below, a retry of an unanswered action on the same control with unchanged values reuses its ID and sets `retry: true`. The form keeps its other submitted values, including generated defaults, across remount. Events raised offline wait for remount. The server echoes the ID and processes one action at a time. Each mounted instance keeps the last 32 action receipts when the socket resumes. A repeat returns the original notice or redirect with a fresh authorized view. An older ID or one reused with different input cannot run again. A retry without a receipt, including after a restart, asks the person to check the record. Any reply, a refusal included, ends the retry: the next press is a new action.
- **Current password on named submits.** With a named `data-submit-event` (excluding `params` and `save`), an `autocomplete="current-password"` field goes only in the explicit submit event. The browser excludes it from change events and validation snapshots. A submission carrying a password requires an open socket and clears the field once accepted into the queue. If the connection drops before the reply, the browser keeps no password for retry. Check whether the change went through before submitting again with a fresh password entry and request ID.
- **Submit once.** A submit holds its form from enqueue to reply, including alternative submit buttons and Enter. A button that writes holds just itself: it declares `data-working`, is a `role="switch"` toggle, or, for an icon, carries `data-role="write"`. View controls (pager, sort, filters, open and close) and buttons meant to be pressed repeatedly are never held. The guard also covers navigation after a redirect. `ui.js` holds a plain POST form (no `data-event` or `target`) while the browser navigates, for at most 10 seconds. A refusal or disconnect releases the control. Typing and changes continue to queue independently.
- **Keyed patch.** A `page` reply is reconciled into the existing `#app` (a
  [page opened in place](#pages-opened-in-place) replaces the old content
  instead), a `fragment` into its panel root. Elements with an `id` keep their identity (a
  keyed element found elsewhere under the root is moved, not recreated);
  unkeyed siblings pair by position, and only attributes and text that differ
  are written. The browser's own dirty flags keep typed values, so an unfinished
  draft survives any patch, and the hidden inputs of a form holding a draft keep
  their values (a record version still conflicts on save); in a `data-change` form a value changed after the request being answered was sent also stays, whether the person or a shared control filling it in for them changed it, until a request sent after that change is answered; a date box's posted value is the exception and follows the server whenever the box does. The form whose submission was accepted is reset to the stored values unless it holds a newer refused draft. A refused draft stays protected from older replies, uploads and button actions until a later complete form snapshot is accepted; an older reply's redirect also stays on the draft. On an existing element
  the patcher leaves an iframe's `src`, a `<details>`/`<dialog>` `open` and a
  `data-live-ignore` subtree (except its `data-*` attributes) alone, keeps the
  `aria-expanded` a person gave the trigger of a `data-live-expanded`
  disclosure (a multi-select whose checkboxes raise a `data-change` event stays
  open through the reply), and never
  descends into an iframe; a frame whose id and order are unchanged keeps its
  document, including when keyed siblings before it leave (they are removed
  around it rather than it being moved, since a moved frame reloads). Focus and selection are restored by id when the focused element was
  replaced; scroll positions of `id`-bearing containers and the window are
  restored after ordinary patches. When an explicit form submission answers with validation errors or an error alert inside that form or its open dialog, the browser opens any closed fold around the error, scrolls the error summary and first invalid control (or the refusal alert) into view, and moves focus to the first invalid control. A new mount scrolls to the URL fragment
  when it names an element on the page. Other navigations start at the top, except [Back to a page opened in place](#pages-opened-in-place). Hooks are
  mounted and destroyed by the `ui.js` mutation observer; the patcher reports the
  hooks whose attributes it rewrote through `BilibiUI.patched`, so each receives
  one `updated` per patch.
  A successful top-bar preference save protects its shell attribute
  (`data-theme-choice` or `data-display-mode`) through live patches. In a
  visible tab, the browser queues a visibility refresh after the save. The
  first full `page` reply whose request ID matches an intent queued after
  the save releases that attribute and reconciles the page even when its HTML
  is identical to the previous reply.
- **Busy state.** The control that raised an intent carries `aria-busy="true"`
  and `data-live-busy` until its acknowledgement, and is not patched meanwhile;
  a server-rendered `aria-busy` is never touched. `data-working` labels (see
  `ui.js`) are restored at the same moment. Page-level round trips after the
  initial load (`navigate`, `params`, `Back`) show the vendored topbar after
  300ms; the initial mount leaves the bar hidden because the page is already on
  screen.
- **Keep-alive.** The server pings every live socket (staff and portal) every
  30 seconds and the browser answers on its own, so a quiet page is never idle
  long enough for a proxy to close it (Cloudflare drops a WebSocket after about
  100 seconds without a frame). A socket that has said nothing for 75 seconds,
  not even a pong, is closed at the next ping and its place freed (`KEEPALIVE`, `SILENCE` in
  `apps/web/src/live.rs`).
- **Reconnect.** A closed socket retries with
  backoff (500ms doubling to 5s; `online` and window focus retry at once), then
  remounts the current URL into the existing DOM and sends the intents raised
  meanwhile. The drop itself raises `bilibi:dropped` at once, once per drop:
  a hook that carries work across it (the file input) resets on that signal.
  A drop repaired within two seconds is otherwise quiet: `bilibi:disconnected`,
  the connection banner and the status text appear only when the outage lasts
  longer. A planned stop is not a fault: before the server stops on purpose
  (Ctrl-C, a systemd stop, an update or a rebuild) it closes every socket with
  the WebSocket restart code (1012), and the page shows the neutral "Bilibi is
  updating" banner at once instead of the error one. It reconnects the same
  way, and on return a flash says Bilibi is back, naming the new version when
  the shell's version changed. An outage that lasts a minute says how long it
  has lasted and what the person can do. The remount after a drop never shows
  the loading bar, however long
  the outage was. Intents that were in flight when the socket dropped
  cannot be confirmed; when one of them was an event, the shared flash says
  "That click was not confirmed. Check whether it went through, then try again if it did not."
  and the same words are placed inside a dialog the server still has open, because
  the toast sits outside the dialog's top layer and a phone dialog covers it. A reconnect does
  not reload the page: the remount patches the existing DOM and keeps scroll, focus and
  drafts, and a dialog the server still renders stays open. The browser names
  its page instance on each mount (`resume`), and a reconnect to the same
  address, identity and framing resumes the page, panel and dialog state that
  instance's last socket mounted instead of mounting it anew; the state stays
  on the server for two minutes, is bounded, and is forgotten when the session
  ends. So an event-opened dialog with typed values comes back, and one the
  page closed on purpose stays closed: the page, not the browser, decides. The
  server can still send the page back through its address when the session
  ended or its company changed. Only a refused panel receives a `clear` error. The page stays open.

Forms raise intent with `data-event`: `params` sends the form values as a
params update, `save` the Company edit shape, and any other name an event of
that type carrying the form values; `data-target` picks a mounted panel. A
control named with a `[]` suffix (a multi-select's checkboxes) posts every checked value as one JSON array under that
name; any other name carries its last value. A form
also marked `data-change` raises the same intent as
its values change: at once for a select, after a control's `data-debounce`
milliseconds of typing, and at once on commit or Enter; identical values raised
twice within 500ms are sent once, and the form is not reset afterwards. A reply sets every control of a `data-change` form to the
rendered value except the focused one and one still waiting for its answer
(see Keyed patch above), so Clear and Back reach the filters while typing
continues undisturbed. Such a form submits as one more change,
unless `data-submit-event` names the event its submission raises instead: the Geonames postcode dialog
validates as values change and saves on Enter or Save. A text control in a live form may name a boolean intent field with `data-edited-marker`; once the person types in that control, every later change (in a `data-change` form) and submission sends that field as `true`. Server patches and value equality never set the marker. Buttons
send their `data-*` values (`data-page="3"` becomes `page: "3"`), and so does an SVG shape that carries `data-event` (a chart's bar or slice, `bilibi_ui::Chart::drill`), which cannot be a button; only Company's
relative pager (`page` with `data-delta`) and `sort` with `data-field` keep
their fixed shapes. A `bilibi:event` may carry `{target, payload}` or the controller shape
`{event, ...values}`, which becomes `{type: event, ...values}` aimed at the
nearest `data-target` ancestor. A controller that must know when its own
intent is answered (the inline editors' "Saving…") adds `onReply`, a function
that stays in the browser: it is called once, after that reply is patched, with
the reply message, or with an `error` if the socket drops before the reply.
A controller whose intent only records where something already is (the
workspace's frame reports) adds `history: 'replace'`, so a changed canonical
URL replaces the address instead of pushing an entry.

In a `data-change` form with a separate submit event, mark a search input with `data-change-on-enter` so Enter applies the filter without submitting the form. A form given the session token posts (`method="post"`, hidden `csrf` and `_event`) so that submit runs when JavaScript is off: the host checks the token against the session and dispatches `_event` as the page's live event. A form without the token still has no method.

A form marked `data-preserve-newer-draft` keeps its rendered controls and local values while an edit awaits a complete form reply or a transport refusal remains unresolved. This also protects an edited draft across a socket remount. When such a form comes back after 2FA setup and it is a `data-change` form, it sends its values once, so controls drawn from the server's state (the code field, a waiting button) are current again. A check that reloads the page on the way back (company sign-in) keeps only a form rendered with `Form::submit_event_keeping_draft_over_reload`: the text in its text areas waits in the tab's `sessionStorage`, returns for the same person at the same address, once (signing out or switching tenant deletes it), and a `data-change` form sends it again. A protected action asks for its code on the form with `StepUpCode` when the window does not hold, and the same submit performs the write. For an inline save, return `data-draft-saved` on the form to clear the recorded edit markers and reset the draft once the save reply can be applied.

## File uploads

Uploads are `bilibi_ui::upload`
(`apps/base/ui/src/upload.rs`): the owner keeps an `Uploads` in its mounted
state, declared at mount with one `UploadSpec` per file input (name, `accept`,
`max_entries`, `max_file_size`), and returns it from `LiveState::uploads`. It
renders each input with the `forms::file_input` macro through
`Uploads::input`, which lists the entries and errors the state holds, and in
the event that acts on the files takes the completed bytes with
`Uploads::consume`; an empty result
means nothing has finished arriving. The Design Library's File input card is the running specimen.

Use `Uploads::ready` to borrow completed bytes during an event. For a short read that must leave the form responsive, `UploadEntry::share` gives the mounted state a read-only handle to the same complete buffer. The process counts it once until both the entry and the last reader let go. Release the handle before any further work, cancel the reader on replacement or close, and check the entry ID and current access again on the guarded refresh. Never put the bytes in a job or wake message.

For a single-file form where choosing a file is the action, `FileInput::immediate()` draws its label as a button and submits the enclosing form after the file arrives. A refused or interrupted upload does not submit. The form's event consumes the file as usual.

`FileInput::change_event(event)` is for single-entry inputs. While the input holds a valid entry, **Change file** takes the place of the picker and sends the owner's event with the key `change_file`. The owner clears the entry and discards any file it has already stored before the picker returns. An invalid entry still offers **Remove**.

The host owns the stream. A chosen file is announced as an `upload` intent
(`{"type":"upload","target":"page","upload":"statement","entries":[{"ref":"1","name":"x.csv","size":1200,"content_type":"text/csv"}]}`),
queued and acknowledged like any other; the host registers each entry under
the target's spec or refuses it (`too_large`, `not_accepted`, and
`too_many_files` for the surplus over `max_entries`, which stays an
input-level error), answers `{"type":"upload", "entries":[{"ref":"1","id":7,"chunk":65536,"received":0,"done":false}, …]}`
with the id to stream each accepted entry under, and re-renders the target so
the rows appear. A single-entry input replaces its entry on a new choice, as
the browser control does. The browser then sends binary frames of
`u32 id, u32 offset, bytes` (at most `CHUNK_SIZE`), one chunk in flight per
socket; each is answered by `{"type":"chunk","id":7,"received":65536,"size":…,"done":false}`
(no `request_id`), which `live.js` relays as the window event
`bilibi:upload`. A chunk that does not continue where the last ended, or
overruns the announced size, marks the entry `interrupted`. A chunk the
server has no memory budget for (`UploadBudget`,
`session.live.upload_buffer_bytes`) marks it `busy` and gives back what the
entry held. Consuming or removing the file or closing the page releases its
reservation as soon as any reader of the same buffer lets go. A completed or
refused entry re-renders its owner under the owner's guard; **Remove** sends the
`upload_cancel` intent (`{"type":"upload_cancel","target":"page","id":7}`).
Ids are unique per socket, so a frame never reaches another state's entry,
and a dropped socket ends every stream: the remounted state holds no bytes.
The `FileUpload` hook (`apps/base/ui/assets/upload.js`) does the browser's
part and holds a form's submit until every file of its input has arrived.

To show the chosen file while the person fills in the rest of the form, wrap the form in `BesideUpload` with `Uploads::preview` ([File preview](../apps/base/ui/README.md#a-file-just-chosen-before-it-is-saved)). The `UploadPreview` hook draws it from the browser's copy.

### Resumable uploads

A spec declared with `UploadSpec::resumable(name, max_file_size)` (issue 141) survives a dropped connection, a restarted server and a reloaded page.

- The input carries `data-resumable`. The hook hashes each chosen file (SHA-256, in 4 MiB slices), and the `upload` intent carries the hashes by entry ref: `"sha256":{"1":"<64 lowercase hex>"}`. Entries are announced as for any input.
- The host registers the entries as usual, then places each accepted one (`Uploads::place`). While Media has a staging disk (`media.upload.staging_disk`, `apps/base/media/README.md`), an entry with a hash is staged in a private file bound to the tenant, the account (and impersonating operator), the page service, the input, the size and that hash. Every reply entry carries `received`, the offset to stream from: for a staged entry, the bytes a dropped connection already left there; otherwise 0.
- The size limit is the spec's own, at most `MAX_RESUMABLE_FILE_SIZE` (512 MiB) and Media's `Staging::limit`: `media.max_bytes`, never below `MAX_FILE_SIZE` (64 MiB). `Uploads::place` refuses a larger file before any byte is sent, by the same figure the staging file checks. Without a staging disk the spec acts as `UploadSpec::new`: bytes in the state, at most 64 MiB.
- When the last byte arrives the host checks the hash, then hands the bytes to the entry, which holds them in memory until the owner consumes them with `Uploads::consume`, like any other; they count against `session.live.upload_buffer_bytes` from then, and a file the budget has no room for is marked `interrupted`. A first mismatch empties the file and answers `received: 0`, so the browser sends it again; a second marks the entry `interrupted`.
- A submit raised while files are being hashed, or while resumable files wait for the remount, is held like one raised mid-stream. A one-file input announces only its latest choice, and a file over the input's limit is not hashed.
- After a drop (`bilibi:dropped`, raised the moment the socket closes), the hook keeps the files the server still listed. Once the page is remounted, `live.js` raises `bilibi:remounted` right behind the mount intent, and the hook announces them again, which picks up their staged bytes. Choosing the same file again later finds them too, until `media.upload.staging_hours` passes.
- The staging file goes when its entry does (consumed, removed, replaced, or its state dropped on this socket) and stays when the socket closes. An account keeps at most 20, and its files nobody wrote to within `media.upload.staging_hours` are removed when it stages another and by the `base/media-staging-sweep` schedule.
- Files waiting to resume count as a draft when the connection drops, so the status line says the draft is kept (`BilibiLive.hold`).
- A resumable input in a panel resumes only when that panel is mounted with the page; otherwise the person chooses the file again, which still continues from the staged bytes.

## Browser location

The location hook is `bilibi_ui::LocationAction` (`apps/base/ui/src/forms.rs`, macro
`forms::location_action`), since a Domain owns no JavaScript. The owner
renders a button with its event, label and any `value(key, value)` pairs the
event should carry; the `LocationAction` hook (`apps/base/ui/assets/widgets.js`)
asks `navigator.geolocation` on click (high accuracy, no cached fix, 15 s
unless `timeout_ms` says otherwise) and raises one `bilibi:event` per click:
the values plus `latitude`, `longitude` and `accuracy` (metres), or the values
plus `outcome` `permission_denied`, `unavailable` or `insecure_context`. The
button is busy (disabled, `aria-busy`, `data-live-busy`) with the `working`
label while the browser locates, with `sending` once the event is raised, and
settles when the owner's reply arrives, then takes the disabled state the
reply rendered. The owner decodes the payload with
`LocationReport::from_event` (a position, or `None` for a payload this control
did not raise; coordinates off the globe are `Unavailable`) and answers a
refusal in words through `LocationReport::refusal`, adding the page's own way
out. The event's `type` is the event name, so a value key is never `type`,
`outcome`, `latitude`, `longitude` or `accuracy`. The Design Library's Browser
location card is the running specimen; `/assets/ui-components.html` shows the
variants.

## Server-declared panels and background updates

`LiveState::panels` returns up to 32 unique `PanelSpec`s (`PanelSpec::MAX_PER_PAGE`), each with a stable HTML element ID, a contributed embed ID and owner-supplied path and query arguments. Live embeds implement `Page::mount` using `PageService<Scope, Error>` for staff or `PageService<PortalScope, Error>` for the customer portal. The rendered fragment must contain the root element named by the panel ID. The owner must validate the embed's subject arguments on every update. Shell embeds use the same contract. Web renders them into the shell with `Page::render` and mounts them with `Page::mount` (`apps/web/src/shell.rs`, `live.rs`).

### What a click redraws

- **A click that may have written** answers with the page and, when the shell changed, the shell around it, and refreshes every panel. A write whose rendered shell matches the one the browser holds (the shell digest it had on load or from the last full page) patches only the page body; the panels still refresh because a write may change them.
- **A click that wrote nothing** (open or close a dialog, search, sort, page, start an edit) answers with the page body only. The shell and the panels keep what they show, and follow their own wakes and the 15-second refresh.
- **When Web cannot tell, it redraws everything.** An event counts as a write when it takes `db.get_mut()`, opens an audited transaction, an `Independent` unit or `Background` work, or runs under a `Pending` page write, even if it is then refused or rolled back.

What a module does:

| Your event | Do |
| --- | --- |
| Reads in a transaction (one snapshot for a list and its count) | Take `db.get_mut_to_read()`. With `get_mut()` every sort and search redraws the shell and all panels. |
| Writes on the shared connection (`db.get()`), or changes memory the shell or a panel shows | Call `bilibi_database::page_write::note()`, or the shell keeps the old value until the next write or refresh. |
| Changes what one of its panels should show, without a write | Return a changed `PanelSpec`, which remounts that panel. |
| Declares panels | Draw each target with `LivePanelStack` or `LivePanelAnchor`. A target written by hand still works, but it is refreshed on every click. |

On staff live pages for a Domain’s [registered records](../apps/base/records/README.md#register-a-kind-owner), Web adds the wildcard `record.activities` and `record.documents` panels below the page. Register the kind with its detail path. Web takes the kind and canonical ID from `Records::record_on_path` and supplies `panel`, `kind` and `id`. A page that already places either embed keeps its placement. Each panel counts toward the 32-panel limit, with the page’s own panels taking priority. Portal pages and other wildcard slots keep their own placement rules.

On record pages, render `bilibi_ui::LivePanelStack` with the rendered sections as `parts` and only the bottom-stack `PanelSpec::id` values as `panel_ids`, both in display order. Render each panel target once. Use `bilibi_ui::LivePanelAnchor` for a standalone target. The host adds the header's History panel itself for a page that [declares one](../apps/base/authz/README.md#history-of-a-page); the page neither places nor returns it. Keep the page header and host dialogs outside the stack.

Each bottom-stack provider renders its own card without an outer margin. The wide stack uses the [standard section spacing](../DESIGN.md#compact-scale) between rendered sections and mounted panels. Empty anchors, including refused mounts, take no space.

Give each conditional host section a stable ID on its outer element so inserting or removing it keeps neighbouring panels in place during a parent refresh. The shared anchor puts `data-live-ignore` on the keyed `<id>-slot` wrapper and leaves the inner `<id>` target available for fragment patches.

Each instance owns separate state, even for the same embed or service. An unchanged spec preserves that state across a parent refresh. A changed or removed spec drops it. Web checks each panel's access on mount and refresh; a click on the page that wrote nothing refreshes no panel, so a withdrawn permission shows at the next refresh. It rechecks both the parent route and panel access before panel events and background callbacks. A panel refusal removes its state and sensitive HTML while retaining an empty DOM anchor, leaving the parent and siblings usable. A refusal (`Forbidden` or `NotFound`) during a parent mount, event or refresh is sent as that empty anchor beside the parent's own reply, with no error notice; the person did not act on the panel. A restored permission can mount it again during a parent refresh. `apps/web/examples/live-panel-refusal-walkthrough.rs` is the running proof (`BILIBI_DISPOSABLE_LIVE_PANEL_REFUSAL_DEMO=yes`).

An embedded list can override `LiveState::query_prefix` with its `ListSpec.param_prefix` (a stable namespace ending in `_`) and return `ListState::to_params()` as `LiveBody.query`. Web replaces only that namespace, preserving the page and sibling panels' keys. Prefixes must not overlap, and a page cannot return panel-owned keys. Web sends `Params` before a new panel's first render and on history restoration; replace only `ListState`, retaining mounted columns and the subject from `PanelSpec.path`. Ordinary parent refreshes send `Refresh`. Shell panels cannot own query keys. Empty prefixes keep local-only state. Prefer `omit_defaults` for embedded lists so an untouched sibling adds no defaults to the address. The `desks_` list state works without making the parent depend on discovered owners.

Return `Subscription`s from the mounted state's `subscriptions` method. Publish
`Change` only after a business transaction commits, with its tenant and optional
recipient account. Web drops a `Change` for another tenant or another
recipient where the socket hears it, before it costs anything: only a change
for the socket's own tenant and account becomes a wake. Wakes travel through a
bounded 64-entry channel; the wakes waiting there are merged into one per
target, so a burst refreshes a panel once per round, not once per change. For
each wake Web rechecks scope/access, discards stale mount generations, then
refreshes only the target. A mount, a move, a refresh or a wake asks each access
question once ([one page load](../apps/base/authz/README.md#one-page-load-asks-once));
an action asks every time, and the page, panels and shell drawn after it ask
once among themselves. Broadcast lag causes a guarded
refresh rather than treating a lost message as current data. Dropping the mount
aborts subscription tasks and releases receivers. Modules that own additional
tasks/resources must release them when their state drops.

Because the tenant and recipient decide who pays for a change, always name the
recipient when a change is one person's; a tenant-wide `Change` (`user: None`)
runs a session guard on every open socket of that tenant that subscribes.

A notification is such a `Change` with its recipient: it wakes that account's
bell panel and `/notifications` state only, never the page underneath. The
15-second fallback revalidates the page, its child panels and each shell panel
(so a notification another process wrote shows in the bell). It sends only what
changed: a page body equal to the one the browser holds sends no `page` and does
not render the shell, and an unchanged panel sends no `fragment`; a wake follows
the same rule. The shell is drawn on a mount, a navigation and a person's own
event that [may have written](#what-a-click-redraws), and is sent only when one
of those changed it. A tab out of view sends `{"type":"visibility","hidden":true}`
(`live.js`, on `visibilitychange`); the server answers `ack` and stops that
socket's timer until `hidden` is false, which it answers with a fresh `page`.
Wakes still reach a hidden tab. Neither notification, subscription nor
timer refresh records session activity. Only accepted user navigation/events do.

## Running reference specimen

Use an isolated migrated database as described in
`docs/runtime-parity.md`, then run:

```sh
DATABASE_URL='<isolated database URL>' \
APP_ORIGIN='http://127.0.0.1:4315' BIND_ADDR='127.0.0.1:4315' \
./bilibi cargo run -p bilibi-web --example live-reference
```

Log in with a walkthrough fixture account, visit `/live-reference`, increment either panel and
announce from the page. Each counter retains independent state and subscriptions;
Company pages are served by the same app. This is a manual specimen command,
not a test suite or a product route. Its two panels require the fixture capability `companies.view`;
the parent requires only sign-in, allowing independent revoke/restore and
Company-denied socket demonstrations. The normal app does not register this route.

The page also carries the browser-adapter checks: click Increment twenty times
as fast as possible and the count reaches twenty; type in the scratch note
without pressing Keep, announce or wait for the 15-second refresh, and the typed
text, caret and focus stay; scroll the box and the scroll position stays through
the same patches; increment inside the island iframe (`/live-reference/island`,
its own live page) and its count survives every parent patch because the frame
is keyed by id and never replaced.

`apps/web/examples/live-upload-walkthrough.rs` is the running proof of the upload memory budget (`BILIBI_DISPOSABLE_LIVE_UPLOAD_DEMO=yes`).

`apps/web/examples/live-wake-walkthrough.rs` is the running proof of who a `Change` wakes and of the keep-alive. With a disposable, migrated `DATABASE_URL` and `BILIBI_DISPOSABLE_LIVE_WAKE_DEMO=yes`:

    ./bilibi cargo run -p bilibi-web --example live-wake-walkthrough   # every case, exits non-zero on a FAIL

It opens three sockets (two accounts of one tenant, one of another) on a fixture page that counts its refreshes, then announces one person's change, a tenant-wide one, another tenant's, 100 at once and 4,000 in a burst, and last a change for a person whose session has expired (the guard still runs and sends the page back through sign-in). It goes on to a second fixture page whose body never changes: a wake and the 15-second timer render it and send nothing, a tab reported out of view is not refreshed on the timer, and coming back into view refreshes it at once. It ends with the keep-alive, which takes about two minutes: an open page is pinged about every 30 seconds without sending anything, a page that never answers is closed by the server, and the page that answers stays open.
