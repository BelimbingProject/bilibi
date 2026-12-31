# Settings editor (P3)

**Use it for:** showing your settings on the System Settings page (give the setting `editor` metadata), or reading/updating operator and tenant settings via `base/agent_api`.

**Not for:** a settings page of your own.

`/system/settings`, titled **System Settings**, is the operator page for contributed settings. It is its own module because it needs Authz, and Authz depends on `base/settings`: storage stays below Authz, the screen sits above it.

## Operator agent operations

Operators with `base.settings.global.manage` can inspect and change global, tenant-default, and authorized company settings over AI Connect (guide `base.settings_editor.operator`):

| Operation | Capability | Behaviour |
|---|---|---|
| `base.settings_editor.setting.list` (read) | `base.settings.global.manage` | Lists authorized settings at `global`, `tenant`, or `company` scope, including `install_seeded`; encrypted values stay `null` (`write_via: "browser_only"`). |
| `base.settings_editor.setting.set` | `base.settings.global.manage` | Validates and writes one non-secret setting (empty clears the override except on install-seeded global settings), enforcing any dynamic `step_up` guard; refuses encrypted or image settings. |
| `base.settings_editor.setting.clear` | `base.settings.global.manage` | Removes one scope override (allowed for secrets as well, without handling plaintext); refuses clearing install-seeded global settings. |
| `base.settings_editor.settings.restore` | `base.settings.global.manage` | Restores all overridden settings (or a `keys` subset) at the chosen scope while keeping install-seeded global settings (`preserved`), checking live permissions and per-setting step-up. |
| `base.settings_editor.image.set` | Signed in (owner capability rechecked) | Attaches a validated Media raster asset ID to a settings `ImageSetting` or global `ImagePanel`. An agent stores the image first with `base.media.image.upload` (`for`: `kind` `setting`, the `key`, and `scope` / `company_id` as here), which applies the same authorization and the setting's own size limit. |
| `base.settings_editor.image.remove` | Signed in (owner capability rechecked) | Clears a settings `ImageSetting` or global `ImagePanel` override. |

Secret setting values (`encrypted: true`) are written only through the browser `save_secret_setting` event (`Pending::HumanOnly`) so plaintext secrets never enter agent context. Run `operator-settings-walkthrough` against a disposable database to exercise all six operator contracts and browser `PageContracts` / `save_secret_setting` paths.

## Tenant agent operations

The agent uses the caller's tenant and the [settings their owners delegate](../settings/README.md). The guide `base.settings_editor` walks through discovery, review and restore.

- `base.settings_editor.tenant.list` requires `base.settings.tenant.view`. It returns the delegated settings allowed by the caller's live field capabilities, their effective source (`tenant`, `global` or `default`), and whether the tenant has an override (`set_for_tenant`).
- `base.settings_editor.tenant.set` takes an exact key and a string value. The editor trims surrounding whitespace before parsing the string for the declared type. In the review card, choose an available non-secret setting before entering a value. Set creates an override even when the value equals the inherited value.
- `base.settings_editor.tenant.restore` takes an exact key and removes the tenant override so inheritance resumes. Both writes recheck `base.settings.tenant.manage` and the definition's field capability in the mutation transaction, and apply any owner-specific guard. Settings supplies validation and audit.

Encrypted values are always `null` in list, preview and result data. The list reports whether a secret is set. Agent Set refuses encrypted settings and directs the person to the operator's **System Settings** page with its existing checks. Agent Restore of an encrypted setting requires `base.settings_editor.tenant.secret.change` step-up.

This module contributes a **Company settings** [customisation section](../labels/README.md#what-can-be-changed-agents), so `base.labels.customisations.discover` lists every delegated setting with its source, declared limits and whether this tenant overrides it; a secret's value is restricted there too. Each setting this tenant overrides is a row on **Administration › Customisations** with **Restore standard setting**, which calls `base.settings_editor.tenant.restore`. It does not add a tenant settings screen.

Run the `tenant-settings` [walkthrough](../../../docs/runtime-parity.md) to exercise list, Set and Restore against two fixture tenants. It checks source reporting, mutation audit, secret masking and refusal of encrypted Set in the shared review card.

## Table

Settings appear in the shared `FlexTable`, with Setting, Value, Applies to and Area columns. Applies to names whose value the row shows, so no edit lands on the wrong scope: the picked scope (the company's name, This tenant or Global) when it holds its own value; otherwise where the value comes from, as "This tenant (inherited)", "Global (inherited)" or "Default (inherited)", and "Global (default)" under Global. The company picker uses the same table; per-person settings do not use this module.

- Search matches a setting's name, key, description and current non-secret value as you type. Secret values are never searched or decrypted for the table.
- Area and Module filters follow search, then Settings for, in the shared toolbar, wrapping below it on narrow screens. Options come only from settings the person may see in the selected scope; search and both filters combine before sorting and pagination.
- Click a heading to sort; click again to reverse. `ListState` keeps search, area, module, sort, company and pagination in the URL.
- Click a Value cell to open only its editor. Save or Enter saves; Cancel or Escape discards the draft. A successful save returns to reading. Validation and 2FA refusals stay beside the value.
- A protected save, reveal or restore shows `StepUpCode` on that form when [`StepUp::inline_prompt`](../step_up/README.md) is not hidden. The same submit sends `step_up_code`. A refusal stays on the row or dialog with one line under the boxes.

## Fields

A field is every `base/settings.definitions` contribution with `editor` metadata, a concrete key (no wildcard) and the selected scope (global, tenant or company), shown as rows in the table. Declaring such a setting is all a module does to appear here. A field whose `editor.capability` the actor does not hold right now is withheld: it is not rendered and a forged submission naming it is ignored. When every field is withheld the page names the missing capabilities instead of claiming nothing was contributed.

Values are read with `Settings::resolve_masked`, so an encrypted value is never decrypted to draw the page; a stored secret shows the keep-current mask. Without a valid `BILIBI_SETTINGS_KEY` an encrypted field is read-only (it can still be cleared by Restore Defaults, which needs no key).

A module can contribute `ImageSetting` under `base/settings_editor.image-settings` with the same ID as one of its settings, in whichever scope that setting has (a company's image). The row shows the current image as a thumbnail; its Value editor becomes a PNG/JPEG/WebP file input backed by Media, with Upload and Remove actions. Real bytes are inspected and the stored setting is the Media asset ID, which the page never shows. Image settings are operator-only: boot refuses `.manage_capability(...)` on an `ImageSetting` key (`validate_image_delegation`), and `base.settings_editor.company.{list, set, restore}` excludes them in favour of `base.settings_editor.image.set` and `.remove`.

### Choice controls

A module can supply the choices for one of its settings by contributing `ChoiceSetting` under `base/settings_editor.choice-settings` with the setting key as the ID. The definition stays the one source of label, validation, capability and storage; the contribution only says how the value control draws and reads it.

```rust
inventory::submit! { Contribution::new(bilibi_settings_editor::CHOICE_SETTINGS, "your.setting", provenance!(), &bilibi_settings_editor::ChoiceSetting {
    control: bilibi_settings_editor::ChoiceControl::Select(
        bilibi_settings_editor::ChoiceSource::Fixed(&[("Fast", "fast"), ("Careful", "careful")]),
    ),
}) }
```

- `Select` draws one choice for a string setting, `MultiSelect` any number for a list setting, and `Keyed { keys, values }` one choice per row for a map setting.
- `TextList { choices, separators }` draws any number of choices for a string setting that already holds them as separated text, so the value need not become a list. The text is split at any of `separators` and joined with the first; saving the same choices keeps the stored text. When the owner offers no choices (nothing loaded yet), the row keeps the text field, so the value can still be typed.
- `ChoiceSource::Fixed` names `(label, value)` pairs. `ChoiceSource::Owner(read)` is an async function of the reader's sealed scope, the settings target and a `ReadClient`, for choices that come from the owner's own tenant data.
- Boot refuses a contribution that names no exact setting, is not from that setting's owner, has no editor metadata, is encrypted or an image setting, has no global, tenant or company scope, or whose control does not match the declared type and default shape.
- The stored value format is unchanged. A stored value the control cannot read keeps the text field, and a current value the owner no longer offers stays as an option so it is not lost.
- MultiSelect and TextList post `settings[key][]`; keyed rows post `settings[key][k<row>]` and `settings[key][v<row>]`. The editor assembles them into the same JSON string the text field would have sent, so the definition still validates and stores it. A MultiSelect keeps the stored order. Unticking every value, or setting every keyed row to None, is a blank: it clears this scope's override.

The source is [`src/choices.rs`](src/choices.rs).

### Image setting on its owner's page

**Contribute an `ImagePanel` and mount `IMAGE_EMBED` to change one Global image setting on your own page**, beside the thing the image belongs to, with no settings row. Branding's Brand page changes the installation logo this way.

```rust
inventory::submit! { Contribution::new(bilibi_settings_editor::IMAGE_PANELS, "branding.logo", provenance!(), &bilibi_settings_editor::ImagePanel {
    label: "Logo", capability: MANAGE,
    image: bilibi_settings_editor::ImageSetting { directory: "branding", max_bytes: LOGO_MAX_BYTES },
}) }
```

```rust
PanelSpec {
    id: "brand-logo-panel".into(),
    embed: bilibi_settings_editor::IMAGE_EMBED.into(),
    path: HashMap::from([("panel".into(), "brand-logo-panel".into()), ("key".into(), "branding.logo".into())]),
    query: HashMap::from([("return".into(), "/admin/brand".into())]),
}
```

- The `ImagePanel` contribution's ID is the setting's key (`base/settings_editor.image-panels`). The setting declares no `editor` and no `ImageSetting`, so System Settings draws no row for it.
- Render `LivePanelAnchor { id }` where the control goes and return the spec from `LiveState::panels`. `key` names a Global setting with an `ImagePanel`; `return` is your page's own path.
- The panel draws the current image, **Add** or **Change** and **Remove**, named after the panel's `label`. It checks the file in Media and stores or clears the setting as an image row does.
- **Your capability alone opens it.** The embed needs the platform operator's standing, the panel draws only for a holder of `capability`, and each write asks `authorize_operator` for it again. `base.settings.global.manage` is not needed.
- A saved change reloads `return` with one "Saved." message. A refusal stays in the panel. A reader who may not change the setting gets an empty anchor, so show the image yourself for them.

The source is [`src/image_panel.rs`](src/image_panel.rs).

Saved overrides and runtime state live in `base_settings`; inherited module defaults have no stored row.

## Writes

Route access is `OperatorCapability(base.settings.global.manage)`, extended by `admit_page` to staff who hold a module's delegated `manage_capability` and a desk in at least one company (`PartyProofs::work_target`). Every Save and Restore re-checks operator standing (`authorize_operator`) or delegated company authority (`work_target` + live Authz grants + unarchived company standing) both before planning and inside the `MutationTransaction` before acting; a refusal flashes and redraws, it never clears the page. A Save is planned in full, then applied in one `MutationTransaction` (shared mutation audit): a blank clears this scope's override (except install-seeded global settings, which must be replaced with a new value instead of cleared), the mask keeps a secret, and a value equal to what the field already shows is not written. Messages say what happened ("1 setting updated, 1 override cleared."). Restore confirms through the shared dialog, which counts every restorable changed setting in the current scope, including rows hidden by search or on other pages, keeps install-seeded global settings (labelled "Set by installation"), and deletes only restorable overrides that are still overridden. Changing the scope from the URL or Back drops a pending restore.

A setting that a Base Step-up operation guards (`Operation::guards_setting`, declared `.always()`) asks for a fresh 2FA check every time before Save or Restore touches it. The row asks for a code, unless one check from the last five minutes is still unused, and keeps a refused save open; while viewing as someone else it says the setting cannot be changed instead. Restore uses the host confirmation page. Other fields ask for nothing.

## Stored-secret reveal

"Show stored value" appears only on Global settings for a platform operator holding `base.settings.secret.view` by name (`authz::explicitly_granted`; `grant_all` does not count) when the key is configured; delegated company administrators never see it and secrets in company settings remain strictly write-only. Showing it is the Base Step-up operation `base.settings_editor.secret.reveal` ("Show a stored secret setting"), on the installation floor; it replaced the password prompt. When the session owes a check, the Value cell asks for the code inline and the person submits again; the authenticator locks repeated failures. Every attempt, including a forged request, records a retained `settings.secret.reveal` audit action without the value, and a reveal whose audit row cannot be written shows nothing. The value reaches the browser only as a `LiveBody.events` push to the `SecretStored` hook (`bilibi:secret:reveal`), which re-masks it after the definition's `reveal_duration_ms`.

A definition whose editor sets `NEVER_REVEALED` (`base/settings`) has no "Show stored value", and a request to reveal it is refused and recorded like a forged one.

## Tenant scope

The scope picker offers **This tenant** after Global for platform operators (`base.settings.global.manage`): the defaults the operator's own tenant gives its companies, over the global ones. Issue 130 asks for tenant defaults (Search's `search.kinds` and `search.boost`).

- It lists the definitions with the tenant scope (Search's settings, Datetime's `localization.timezone`), notes "Inherited from global" or "the default", and labels the restore button "Clear overrides".
- Writes go under `Target::Tenant` as `settings.tenant.save`/`restore`, authorized by the route capability that every write already re-asks (`authorize_operator`); Settings binds the tenant from the scope, so no other tenant changes.
- The page sets the operator tenant's defaults. For delegated customer tenant settings, see [Tenant agent operations](#tenant-agent-operations).

## Company scope and delegated module settings (K15)

Platform operators (`base.settings.global.manage`) always see Global and This tenant in the **Settings for** combobox. Operators with `base.settings.company.manage` also see the companies Tenancy's organisation directory (`PartyProofs::selectable_organisations`, bound by Core Company) says this actor may manage with that capability: their current workplace, or every company of the tenant with `admin.company.tenant-wide.manage`. Other desks do not widen company-record administration.

A module can also delegate one exact, company-scoped editable setting to company administrators by declaring `definition.manage_capability("your.settings.manage")` (see [`base/settings`](../settings/README.md)). Staff without `base.settings.global.manage` who hold a desk in a company and a live grant of that `manage_capability` there (`PartyProofs::work_target` -> Core Company's `authorize_work_target`) may open `/system/settings` (for example from a module setup page link `/system/settings?company=<id>&module=<owner>`) and call `base.settings_editor.company.{list, set, restore}`:

- They see and edit **only** the delegated company-scoped settings whose `manage_capability` (and any `editor.capability`) they hold in that company — never Global, never This tenant, never non-delegated or image settings, never other modules' settings, and never sibling companies without both a desk and a live grant.
- Every read, scope switch, preview, and mutation transaction re-verifies `work_target` and live Authz grants; revoking the capability or desk blocks further reads and writes immediately.
- Stored secrets remain masked (`null` in agent responses, keep-current mask on the page) and strictly write-only for delegated administrators ("Show stored value" is never offered and forged reveal requests are refused and audited). Agent Set refuses encrypted settings so secrets are never echoed in plans; Agent Restore of an encrypted company setting requires `base.settings_editor.company.secret.change` step-up. Delegated Restore on `/system/settings` clears overrides atomically in one `PageContracts::submit_many` transaction and requires 2FA enrollment before clearing an overridden encrypted setting.
- Archived companies remain readable through `base.settings_editor.company.list` and existing sessions, while every write and switch refuses with "This company is archived and read-only, so its settings were not changed."

`keys` on the same address limits which settings are listed. A token that ends with `.` keeps keys with that prefix. Any other token keeps that exact key. Several tokens are comma-separated. An empty `keys` does not filter.

Run the `company-settings` walkthrough (`scripts/run-walkthroughs.sh company-settings`) to exercise delegated company-admin reads, secret writes, cross-module/global/sibling refusals, archived-company write refusals, and live capability/desk revocation across `/system/settings` and `base.settings_editor.company.*`.

## Manual walkthrough

On a disposable migrated database, install the walkthrough fixture (`cargo run -p bilibi-walkthrough-fixture`; tenant 1 is its operator), set `BILIBI_SETTINGS_KEY` to 64 hex characters, run the app and sign in as a tenant 1 account with `base.settings.global.manage` (an admin role with `grant_all`). Then:

1. Open **Administration → System → Settings**. Each Value cell says "Set here" or names the inherited source.
2. Open a number's Value cell and Save: one setting updated. Blank it and Save: one override cleared. Type `abc` into a number: "<Label>: must be a whole number", nothing stored.
3. Save two rows, press Restore Defaults: the dialog counts two changed settings; Restore clears them.
4. Grant the account `base.settings.secret.view` directly and store an encrypted editable setting (the walkthrough in `apps/web/examples` or any module's encrypted definition). "Show stored value" asks for 2FA; a refused check shows nothing, an accepted check shows the value briefly, and `base_audit_actions` holds one `settings.secret.reveal` row per attempt.
5. Deny one field's capability (`principal_capabilities ... is_allowed=false`) and reload: that row is gone; deny all and the page names them.
6. Pick **This tenant** and set Search's "Kinds of records" to `{"companies": false}`: the row says "Set here" and Global still inherits. The search box of a tenant 1 account finds no companies, while tenant 2's `manager@other.example.test`, granted `base.search.records.list`, still finds its own company. "Clear overrides" restores it.

A setting protected by the current 2FA policy uses the shared `bilibi_ui::StepUp` form. Before setup its control stays disabled beside an in-place 2FA setup button; other settings can still be saved. Restore is replaced by the same setup prompt when it would clear a protected override. Every write keeps its existing authorization and 2FA checks.
