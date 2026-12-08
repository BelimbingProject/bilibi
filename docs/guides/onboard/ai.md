# Doing this with AI

A connected AI can help inspect the setup and prepare the same reviewed changes a person makes in Bilibi. It acts with your access, so use an account that can reach the company and perform the work.

1. In **My settings → AI Connect**, copy the connection prompt into your AI bot. Follow the sign-in and approval in the browser; approving switches the connection on for that browser. Connection approval is a person's browser step.
2. Give the AI the [onboarding index](README.md), the company to set up, and the accounts, taxes and numbering you have chosen. Ask it to discover the available operations and inspect what is already configured before proposing changes.
3. Review each proposed change and approve it in Bilibi before the AI commits it. The AI cannot give itself permissions you do not hold.
4. Ask the AI to check the book, open fiscal year, receivables accounts, series, tax codes and currency. It can use `finance.receivables.sales_order.page` to inspect waiting orders and `finance.receivables.sales_order.invoice` to prepare a draft after you review the change.
5. For automatic drafts, ask the AI (when your account holds Schedule management) to inspect **Schedule** with `base.schedule_agent.task.list` and enable **Draft invoices from sales orders** through a reviewed `base.schedule_agent.task.enable` write using the fingerprint returned by `task.list`. Check automation access (`base.authz_agent.automation_consent.list` / `.set` and `base.authz_agent.system_principal.list` / `.set`, confirming 2FA in Bilibi if requested) and the worker's permissions as described in [Selling](selling.md).
6. Try a real sale and check the resulting draft. If it does not appear, inspect **Orders waiting for invoicing** for the reason and correct it before retrying.

The AI can prepare work only where the installed modules expose the relevant operations and your permissions allow them. Ask it to report any missing operation or refused step instead of assuming it succeeded.

Next: [Company and book](company-and-book.md).
