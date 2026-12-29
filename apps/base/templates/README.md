# Templates

**Use it for:** declaring, previewing and publishing wording for a workspace or company.

**Not for:** choosing recipients, building attachments or sending messages.

Ask an AI assistant to draft and preview wording through the template operations, then review and approve the change. **Administration → Customisations → Templates** lists every template and whether it is customised; see [See every template](#see-every-template). **Administration → Customisations** shows each override’s current text and sample preview and offers **Restore inherited wording**.

## See every template

**Administration → Customisations → Templates** (`/admin/templates`, `base.templates.view`) lists every wording template and print layout. It is read only and holds no editor.

- **Status:** Standard, or Customised with each place it is customised: the company or Workspace, then the language. Wording the platform controls reads Fixed and is left out of the Standard filter.
- **Published but not in use:** a print layout made for an earlier version of its document, or wording that can no longer be filled in, does not count as customised. Such a template reads Standard and names the unused customisation, because new documents and messages use the standard version.
- **Used for:** only what a template declares: its audience and, when it has one, its portal notice output. A print layout declares neither, so the cell is empty.
- **View:** the view action opens one block per customised version and one for the standard version in the base language: wording with its sample preview, or a sample PDF for a print layout.
- **Reads:** the page calls the same reads an assistant does: `base.templates.catalogue.list`, `base.templates.override.list`, `base.templates.print.list`, `base.templates.print.overrides` and `base.templates.template.get`.
- **Sample PDFs:** on-demand downloads, rendered when opened and not stored. A customised version uses the one **Administration → Customisations** links to. The standard layout has its own, because no read renders its PDF without a write: `base.templates.print.preview` stages an artifact, which a read-only page event may not do, and previewing a given layout text needs `base.templates.manage`.

## Declare a template

Contribute a static `Template` through Module Registry. Use `bilibi_templates::CATALOGUE` for editable wording and `bilibi_templates::PLATFORM_CATALOGUE` for packaged-only wording. Use `<domain>.<module>.<purpose>` for the key. Base and Core use their layer name in place of the domain. Give each packaged language an explicit version and declare a base language. The registry checks duplicate keys, slot and variable IDs, and whether the defaults render.

- Declare which slots a variable can appear in and give it a sample of the same type as the runtime fact. The first slice supports text and calendar dates.
- Pass the sealed scope and the authorised business record's company to `Templates::wording` to select and render business wording using language preferences. For explicit language selection, use `Templates::resolve` and pass the resolved slots and typed facts to `Template::render`.
- Use `{{variable_id}}` for substitution. The renderer treats every supplied value as text, and makes control characters in subject values spaces. A missing required fact stops rendering of a slot that uses it. The error identifies the field.
- The sending module owns recipients, attachments, access, and delivery. Its approved wording can be snapshotted before the job queues.
- `Slot::subject()`, `Slot::text(id, label)`, `Variable::text(..)` and `Variable::optional_text(..)` build the common shapes. `bounded(text, max_bytes)` shortens a fact (a title, a name) that must fit a subject.

## Word a module's own mail

**No message text in code: declare a template and ask for its wording.**

```rust,ignore
let text = templates.platform_wording("core.user.password_reset", &[])?;
let link = build_trusted_link();
let message = Message::text(to, text["subject"].clone(), format!("{}\n\n{link}\n\n{}\n", text["intro"], text["closing"]));
mailer.deliver_linked_for(tenant, &message, Some(&link)).await?;
```

- `Templates::wording` renders scoped mail with the authorised record's company. Pass the message's existing locale as the context fallback. `Templates::tenant_wording` reads the preferred language of a tenant the caller proved from its own record. `Templates::platform_wording` renders packaged mail, such as security mail, in its base language without a database connection.
- Supply full facts for mail. If the rendered subject exceeds its byte limit, delivery shortens the text facts in that slot and preserves body text.
- A published override that cannot hold the real facts gives way to the packaged wording, with a log line, so the message is still sent.
- **Links stay in code.** A slot is prose before or after a link; the sending module builds the link and fixes the order of the parts. Security messages use packaged wording. Publish and restore refuse those keys.
- A line some messages lack (a place, an end date) is its own slot with an optional variable; Pass omitted slots to `Templates::wording` when the message leaves out those lines.
- Use the registered [workspace mailer](../mail/README.md#branded-workspace-mail) for the sender name and branded HTML layout.

| Module | Templates |
| --- | --- |
| `core/user` | `core.user.password_reset`, `core.user.sign_in_locked`, `core.user.invitation`, `core.user.email_verification`, `core.user.new_device_sign_in`, `core.user.two_factor_reset`, `core.user.two_factor_reset_request`, `core.user.notification` |
| `core/portal` | `core.portal.registration_confirmation`, `core.portal.invitation` |
| `core/activity` | `core.activity.invitation`, `core.activity.guest_reminder`, `core.activity.reminder` |
| `core/document` | `core.document.share` |
| `base/reports` | `base.reports.scheduled_report` |
| `base/workflow` | `base.workflow.approval_requested` |

## Word a portal notice

Contribute `Output::PortalNotice`, then render with `Templates::wording` after authorizing the customer page. Use the company from the portal proof and put the prose through `Html::text`. The portal home uses `core.portal.welcome_notice`; its surrounding actions and links belong to the page.

## Declare a print contract

Contribute one `PrintContract` per document type through `bilibi_templates::PRINT_CATALOGUE`, using the same owner-prefixed key convention as wording. Give the contract a version, printable lifecycle states, typed fields with synthetic samples, and a versioned packaged layout per supported language. Mark mandatory output with `required_output`, independently of whether the fact may be absent. Layouts must show required fields and tables outside presence conditions and include every required column in each use of its table. The registry compiles each default and renders its samples at boot.

- Resolve the packaged layout by exact locale, base language, optional business fallback, then the contract's packaged base. The result includes the language and packaged version. Print resolution uses the same per-language scope order as wording. The company override wins, then the workspace override, then the packaged layout.
- The owning module authorizes the source, chooses the versioned business snapshot and passes the state and typed facts to the compiled layout. Text, calendar dates, integers, exact decimals, currency amounts, booleans and multiline addresses are supported. A `Date` prints as `20 May 2026` in the layout's language (`20 Mei 2026` in Malay). An owner that writes a date or an instant inside a `Text` fact takes it from `CompiledPrint::date` or `CompiledPrint::utc`, never `to_string()`, so one document reads one way. A `Money` value takes the currency's decimal places and prints as `MYR 1,250.00`; it also prints a unit price, whose extra decimals stay (`MYR 0.0125`), and it never rounds. A repeat field has a named row schema. Required facts and row fields are checked even if a layout omits them.
- Layouts are JSON with a `blocks` array, compiled into HTML by Templates. Blocks are `heading` and `paragraph` with `text`, `field` with `field` and `label`, `section` with `heading` and `blocks`, `if_present` with an optional `field` and `blocks`, and `table` with `rows` and `columns` (each with a row `field`, `heading`, and an optional `numeric` flag). Integer, decimal and money columns align right. A text column aligns right only when `numeric` is true, and that wording is printed unchanged. Required scalar fields and required table columns take their wording from the owner’s field labels for the selected layout language. Omit their layout `label` or `heading`. Pass the resolved language when compiling a packaged layout. Layout wording and record text are escaped. Templates supplies the markup.
- A layout is bounded to 48 KiB, 160 blocks, eight levels and 16 columns per table. A table holds up to 2,000 rows. A fact string holds up to 16 KiB, and there is a 4 MiB budget each for facts and rendered HTML.

### Print through Artifacts

A layout may set `"paper":"letter"` or `"paper":{"custom":{"width_mm":100,"height_mm":150}}` (each dimension 20–1000 mm). The default is A4. The compiler rejects other sizes and keeps required output in the document flow exactly once. Required labels and headings come from the contract's selected language.

Use `CompiledPrint::document` for authorised owner facts or `preview_document` for declared samples. It produces a complete HTML document with the contract label as its metadata title, embedded Instrument Sans, the installation accent from `Branding::accent`, and print styles for wrapping and repeating table headings (plus compact custom-paper styles when `paper` is `custom`). The layout holds no CSS, executable fragments or resource URLs.

For a checked business logo, supply PNG, JPEG or WebP bytes as a `Raster` field. A `QrCode` field takes a trusted HTTPS validation URL from the document's owner and generates the print mark locally. Images are inline, and only scalar fields can contain them. A field may be optional as data and required in the layout. Its block stays in the layout, and renders whenever the owner supplies the fact.

Pass the document to `Artifacts::for_owner(...).render_inline_document(...)` with the source reference and provenance versions. Artifacts uses its offline Chromium renderer and private storage. The owner supplies its actual record number, issue state and values without changing the record during rendering.

Run `cargo run --locked -p bilibi-templates --example print-contract-walkthrough` to exercise registry validation, packaged English and Malay selection, optional fields, escaping, repeated rows and custom paper validation.

The first tenant owner's invitation (`bilibi tenant-owner`) keeps fixed text: it is sent before the workspace exists.

## Review and restore a print layout

Read `base.templates.print.list` and `base.templates.print.get` for the contract, sample facts, current and inherited layout, and the exact revision. Use `base.templates.print.preview` to open a private sample PDF for either the effective layout or a proposed draft. It expires within a day. The owner can resolve a published layout for an authorised record with `Templates::resolve_print`.

Use the reviewed `base.templates.print.publish` and `base.templates.print.restore` operations. Pass the `review` token from the print read when publishing or restoring. Each change appends an audited revision, and approval is refused if the current or inherited layout has changed. **Administration › Customisations** shows current overrides, their inheritance source, a **Preview PDF** action and **Restore inherited layout**.

## Which wording is used?

Set **Wording language** (`templates.language`) through the delegated [tenant settings operations](../settings_editor/README.md#tenant-agent-operations) or choose the company under **System Settings → Settings for**. Restore the setting to inherit. It accepts a language tag such as `ms-MY` and applies to business email and portal notices. It leaves the interface locale and the language of platform security mail as they are.

1. Try the record company's preference, the workspace preference, the consumer's requested locale, and finally the template's packaged base language. Try the exact tag and then its base language at each preference.
2. At each language, try the company override, the workspace override and the packaged text. The first match supplies every slot and reports the language and version or revision.

Template inspection and publication still address the scope and language given explicitly in the operation.

## Publish through the operation

Use `base.templates.catalogue.list` and `base.templates.template.get` to find slots, allowed variables, current wording and revision. An agent uses `base.templates.template.publish` and `base.templates.template.restore`. They append audited revisions and require the exact revision the editor read. A restore appends a marker so an author holding a draft from before a restore cannot overwrite a later change.

Company changes require access to that company. The Company customisations page lists published overrides and can restore them through the same operation.

## Check the statement cover

With Finance mounted, the `receivables-companies` walkthrough checks the Finance draft operation, two companies in the same workspace, the audit and stale revision checks, and restoration. Set `BILIBI_PDF_CHROMIUM` to a Chromium binary and `BILIBI_MAIL_DIR` to a private empty directory to run its delivery assertion against Base Mail's development mailbox as well.

Run `scripts/run-walkthroughs.sh templated-wording` for the language chain and the resulting mail. To inspect the light and dark layout, run the `wording-walkthrough` example on a migrated disposable database with `BILIBI_WORDING_DEMO=disposable`, `BILIBI_WORDING_PREVIEW` set to an existing private directory, and a separate development mailbox. Open `mail-preview.html` from that directory. The preview comes from the delivered MIME and substitutes its inline image for the browser.
