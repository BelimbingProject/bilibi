# ADR 51: Retail counter sales reuse Sales orders and cross Domains by events

**Document Type:** Architecture Decision Record
**Status:** Accepted
**Agents:** antigravity/gemini-carbon-high (author)
**Scope:** Four-root placement of counter sales, walk-in buyers, tax-inclusive shelf pricing, payment tenders, 80 mm receipts, one-tap undo, day-end cash counts and their cross-Domain events
**Last Updated:** 2026-12-25

## Context

Retail shops, bakeries, pharmacies, cafes and trade counters sell over a counter on a phone or tablet: most buyers walk in unnamed, shelf prices include tax, payment is taken on the spot across cash, card or QR (often with cash change or split payment), the buyer takes an 80 mm receipt, a mis-tapped sale needs an instant undo without confirmation gates, and staff count the cash drawer at closing.

Bilibi already posts a counter sale in `commerce/sales` by creating and confirming a sales order and creating and delivering its delivery order in one transaction, so stock deduction in `factory/inventory` and customer invoicing in `finance/receivables` follow existing events. Adding retail checkout could have tempted a parallel POS module, retail fields on `core/product`, nullable customer keys across Domains, or direct calls between Commerce and Finance. Each of those would break the four-root dependency order (`Base ← Core ← Domains ← Extensions`) or duplicate document, tax and stock rules.

## Decision

**Keep retail counter sales on the existing Sales orders door, split responsibilities strictly across the four roots, and coordinate Finance and Factory through versioned Base events.**

| Layer | Responsibility |
| --- | --- |
| Base (`apps/base/*`) | Existing mechanisms only (`base/agent_api`, `base/database`, `base/audit`, `base/ports` `TAX_CODES`, `base/events`, `base/queue`, `base/templates` custom-paper `PrintContract` and `base/artifacts` PDF rendering, `base/settings`, `base/ui`, `base/locale`). No retail concepts enter Base. |
| Core (`apps/core/*`) | `core/currency` owns tax-inclusive line rounding (`Places::tax_inclusive`, [ADR 48](./48-one-money-rounding-rule.md)). `core/person` supplies the company's default walk-in buyer record (`walk_in`, auto-created on first counter sale when unset) so every order, invoice, return and receipt keeps a valid Core party identity. `core/product` stays unchanged ([ADR 22](./22-shared-products-in-core.md)). |
| Domains — `commerce/sales` | Owns counter selling defaults and per-product selling rules (`default_tax_code`, `quick_pick`, mounted on `/products/{id}` via `core/product` record embed), `price_includes_tax` line facts, payment tenders and cash change on `commerce.sales.counter_sale.post`, one-tap full reversal (`commerce.sales.counter_sale.undo` driving a received sales return so order, delivery, return and receipt numbers stay in history), the 80 mm `commerce.sales.counter_receipt` print contract, day-end drawer counts (`commerce.sales.cash_count.*`), and the `Orders`, `Counter` and `Cash counts` tabs under the single **Sales orders** menu item. Commerce stores tender methods (`cash`, `card`, `qr`, `other`), never Finance ledger account IDs, and works when Finance or Factory is not mounted. |
| Domains — `finance/receivables` and `factory/inventory` | `finance/receivables` honours `price_includes_tax` through `Places::tax_inclusive`, maps tender methods to asset or clearing accounts, auto-issues and settles counter-sale invoices from `commerce/sales.counter_sale_posted` (version 1), reverses invoice and tender receipts from `commerce/sales.counter_sale_undone` (version 1), and posts non-zero drawer over/short entries from `commerce/sales.cash_counted` (version 1). `factory/inventory` continues to issue and restore stock from `commerce/sales.delivery_delivered` and `commerce/sales.return_received` (version 1). |
| Extensions (`apps/extensions/*`) | Card terminals, dynamic-QR acquirer callbacks, USB/Bluetooth/network ESC/POS printers, cash-drawer kick pulses and external POS bridges live in Extensions ([ADR 28](./28-tenant-customisation-is-data-on-shared-servers.md)). |

## Rejected alternatives

- **A separate POS ledger or separate POS menu tree.** Duplicates order numbering, stock deduction, returns, tax calculation and audit, and violates "One thing one door, one door many keys" (`DESIGN.md`).
- **Adding tax codes, `prices_include_tax` and quick-pick flags to `core/product`.** Violates [ADR 22](./22-shared-products-in-core.md) and burdens Factory-only compositions ([ADR 25](./25-core-modules-on-demand.md)) with retail selling rules.
- **Nullable `customer_id` across Commerce and Finance.** Breaks party invariants across Receivables invoices, receipts, returns, aging and control-account tie-outs, whereas a designated walk-in Core `person` keeps every document and event uniform and lets walk-in AR prove `0.00` balance on paid counter sales.
- **Passing Finance `deposit_account_id` into Commerce operations, or calling Finance synchronously via a write port.** Couples Commerce to Finance's chart of accounts and prevents standalone Commerce installations from recording counter tenders and cash counts.
- **Keeping a confirmation dialog before posting a counter sale.** Adds friction on every customer in a queue without preventing an irreversible loss; one-tap `Undo` on the post-sale notice reverses stock and money cleanly while keeping document numbers in append-only history.

## Consequences

- A retail shop can ring up a walk-in sale on a phone in two taps (product, tender), print or share an 80 mm receipt PDF, undo a mis-tapped sale in one tap with full audit history, and count the drawer at closing.
- Commerce, Finance and Factory remain independently composable ([ADR 46](./46-unmatched-subscriptions-outside-dependencies-are-switched-off.md)); when Finance is mounted without complete tender-account setup, the blocked settlement surfaces an actionable notification rather than failing silently ([ADR 47](./47-an-installed-module-works.md)).
- Any other trade selling over a counter or front desk (pharmacies, hardware counters, workshops, clinics, cafes) reuses the same contracts and events.

## Revisit when

- High-volume offline till operation requires store-and-forward batch sync while disconnected from the Bilibi server.
- A fiscal jurisdiction requires synchronous hardware fiscalization signatures before printing a counter receipt.
