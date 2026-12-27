# bilibi-dashboard

**Use it for:** contributing widgets and sections to the `/dashboard` landing page.

**Not for:** a landing or summary page of your own.

The workspace landing page at `/dashboard`. Installed modules contribute its
widgets and sections; this module owns the catalogue, the page and each
account's arrangement, and reads no contributor's tables.

## Missing desks

Home shows an error to staff without a desk and an **Open Users** link with the affected count for desk managers who can list users. [Core User](../../core/user/README.md#desks) answers the count through the optional `core/user.missing_desks` port. Home omits the count when it is zero, unavailable or outside the reader’s permissions.

## Contributing an entry

Two declarations in the module that owns the data (list `base/dashboard` in its
dependencies):

```rust
bilibi_dashboard::contribute!(
    "core/orders",
    Widget::new("orders-open", "Open orders", "orders.dashboard-open") // id is stored in each account's layout: never rename
        .order(60).requires("orders.list").refresh(60_000)            // .section() / .size() / .on_default_home() are optional too
);
inventory::submit! { Contribution::new(EMBEDS, "orders.dashboard-open", /* provenance */, &Embed {
    slot: "dashboard.orders-open", context: EmbedContext::Dashboard,
    service: "core/orders.dashboard", operation: "open", access: Access::SignedIn,
}) }
```

Boot fails when an entry names an embed no module contributes with the `Dashboard` context, a capability the vocabulary lacks, or a duplicate id. The entry's capability *offers* the entry; the embed's `access` still guards every panel mount and refresh. Contributed entries are opt-in by default (offered in Customize only) so installing a module does not bloat every user's Home page; call `.on_default_home()` only for core Home essentials. Grid entries honour `Widget.size`: on desktop (`xl` and above, 3 columns), `Size::Small` takes 1/3, `Size::Medium` takes 2/3, and `Size::Large` spans the full row; on medium viewports (2 columns), `Small` takes 1/2 and `Medium`/`Large` span the full row; on phones, every entry spans the single column.

## Run-time entries (providers)

Entries that exist only at run time (an operator's saved reports) come from a provider instead of `contribute!`:

```rust
bilibi_dashboard::provide!("base/reports", Provider {
    prefix: "report",                 // entry ids are report-<key>: never rename
    embed: "base/reports.dashboard",  // an Embed with the Dashboard context
    placement: Placement::Grid, capability: Some("reports.view"), refresh_interval: 60_000,
    entries: panel::entries,          // fn(&Client, &Scope, placed keys, offers) -> Provided entries
});
```

- Dashboard calls `entries` with its SQL client, the reader’s sealed scope, the provider’s placed or proposed keys, and `offers`. Use that client for access checks and metadata reads so a review can revalidate a proposal inside its transaction. Answer only entries the reader can see. Read the unplaced offer list only when `offers` is true (Customize or the agent arrangement read). A provider without relevant keys is skipped when there are no offers. Every placed key it still answers stays, however many entries sort before it; at most `MAX_PROVIDED` others per provider are offered in Customize.
- A `Provided` entry carries its `key`, `label` and an optional `revision`. Owners can batch access checks with discovery and supply a revision that changes whenever the cached panel becomes stale or unsafe. Dashboard carries it in the server-owned panel spec; a change remounts that panel and drops its cache. It is not stored in the arrangement. Reports uses this to build one reader catalog per provider call, not one per panel.
- Provided entries are offered in Customize and placed only by the reader, never by default, so a new report does not appear on everyone's dashboard. A placed one that is no longer offered drops out like a contributed one.
- A page holds at most 32 panels, counting hidden stored pins so restoring access cannot overflow the limit; adding past that is refused with a message.
- Boot fails for a prefix that begins a contributed entry's id, a duplicate prefix, an embed without the `Dashboard` context or an unknown capability.

## What a panel is

The embed's service is a `PageService<Scope, Error>` whose `mount` returns a
`LiveState` (one independent instance per panel). `PanelArgs::from_request`
reads what the dashboard passed (`editing`, `refresh`, optional `revision`); `update` renders **one
root element whose id is `PanelArgs::id()`**. Withhold links while `editing` is
true (the page lays move/remove controls over the corner). `PanelCache` keeps
the last rendering so the dashboard's frequent refreshes do not become reads:
it answers the stored HTML until `refresh_interval` passes (for good when it is
zero). Web refreshes every panel on every parent update and on its 15 s tick,
so that tick is the floor of `refresh_interval`.

## Behaviour

- **Arrangement** is the per-user `ui.dashboard.layout` (grid) and `ui.dashboard.sections` settings, written in an audited transaction. Without a stored row the page shows only the authorized default-home entries (`on_default_home = true`), while opt-in contributed entries and provided entries are offered in Customize. A stored row keeps its exact saved entries and order — including opt-in entries already placed — and hides ids the account can no longer see without forgetting them. Edits replace only the visible slots: reorder preserves hidden slots, removal deletes only the named visible slot, and additions append. Restoring access brings hidden entries back even after intervening edits. Migration `base-dashboard-001-home-panels` added `my-work` and `recently-opened` to the front of grids saved before those panels existed, where the 32 panel limit left room.
- **Editing** (Customize/Close) is mounted state. Add, remove, move, drag reorder and Reset layout (shown when either region is customised) persist immediately; a drag is validated as an exact permutation of the current ids, so a stale or forged report changes nothing.
- **Permission loss** is per panel and rechecked on every update: an entry whose
  capability is gone leaves the page (its panel state is dropped) and returns in
  its stored place when the grant does; an embed whose own access is refused
  empties only its anchor while siblings keep running.

## Agent operations

Use `base.dashboard_agent.read` for the account's placed, available and default entries, plus the current version of each region. `base.dashboard_agent.set` takes the desired order for the grid or full-width sections and preserves hidden entries. `base.dashboard_agent.restore` clears the saved region. The connector and dashboard page use the same owner checks and audited settings writes. **My dashboard** under My settings › Customisations shows each saved region and offers **Restore default**.

## Try it

`apps/web/examples/dashboard-reference.rs` contributes five entries (read once,
every second, capability-gated, guarded embed, a section). Run it as described
in `docs/runtime-parity.md` and open `/dashboard`:

```sh
cargo run -p bilibi-web --example dashboard-reference
```
