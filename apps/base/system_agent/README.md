# System agent operations

**Use it for:** operation contracts for installation locale, server instance identity, installation policy, and server diagnostics, plus hosting `/system/*` page routes and the `shell.diagnostics` embed over `base/agent_api`.

**Not for:** instance storage, database tables, menu inspector, system info probes (`base/system`), or diagnostics recording and storage (`base/perf`).

[`base/system`](../system/README.md) and [`base/perf`](../perf/README.md) stay independent of `base/agent_api` (and `base/system` depends on `base/perf`), so these contracts and `/system/*` page routes live one module above them, mirroring `base/schedule_agent`. The `/system/diagnostics` actions, System Settings (`/system/settings` for `ui.locale`, `installation.mode` and `instance.role`) and AI Connect (`/mcp`, `/api/v1`) invoke the same `Locales`, `Instances`, and `Recorder` owner methods inside a single `PageContracts` / `Plans` mutation transaction.

| Operation | Capability | Owner call | Step-up |
|---|---|---|---|
| `base.system_agent.locale.read` (read) | `admin.system.localization.manage` | `Locales::resolve_global` | None |
| `base.system_agent.locale.set` | `admin.system.localization.manage` | `Locales::put_global` | None |
| `base.system_agent.instance.read` (read) | `admin.system.instance.manage` (+ Core Administrator) | `Instances::read_stored` | None |
| `base.system_agent.instance.save` | `admin.system.instance.manage` (+ Core Administrator) | `Instances::save_in` | Fresh `base.system.instance.role.change` confirmation when changing `role` |
| `base.system_agent.installation_mode.read` (read) | Installation owner | `Instances::installation_mode_in` | None |
| `base.system_agent.installation_mode.set` | Installation owner | `Instances::change_installation_mode_in` | Fresh `base.system.installation.mode.change` confirmation when changing `mode` |
| `base.system_agent.diagnostics.list` (read) | `admin.system.perf.view` | `Recorder::list_diagnostics` | None |
| `base.system_agent.diagnostics.clear` | `admin.system.perf.manage` | `Recorder::clear_diagnostics_in` | None |

## Running proof

On a migrated disposable database seeded with `BILIBI_ENV=development cargo run -p bilibi-web --locked -- seed-production`:

```sh
BILIBI_DISPOSABLE_SYSTEM_AGENT_DEMO=yes cargo run -p bilibi-system-agent --example system-agent-walkthrough --locked
```

It also checks the Feedback list (`/system/feedback`): feedback submitted by the AI connection stores that connection's name (its display label, `@handle` or agent id, never the signed-in person's name) in Source and is found by searching for it, a page past the end shows the last page, a search that matches nothing says so and offers Clear search and filters, and a search for `\` finds the entry that contains it.
