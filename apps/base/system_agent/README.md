# System agent operations

**Use it for:** operation contracts for installation locale, server instance identity, and installation policy, plus hosting `/system/*` page routes over `base/agent_api`.

**Not for:** instance storage, database tables, menu inspector, or system info probes (use `base/system`).

[`base/system`](../system/README.md) sits below `base/agent_api` (`base/agent_api` depends on `base/system` for `Instance` identity), so these contracts and `/system/*` page routes live one module above both, mirroring `base/schedule_agent`. Both the `/system/*` browser forms and AI Connect (`/mcp`, `/api/v1`) invoke the same `Locales` and `Instances` owner methods inside a single `PageContracts` / `Plans` mutation transaction.

| Operation | Capability | Owner call | Step-up |
|---|---|---|---|
| `base.system_agent.locale.read` (read) | `admin.system.localization.manage` | `Locales::resolve_global` | None |
| `base.system_agent.locale.set` | `admin.system.localization.manage` | `Locales::put_global` | None |
| `base.system_agent.instance.read` (read) | `admin.system.instance.manage` (+ Core Administrator) | `Instances::read_stored` | None |
| `base.system_agent.instance.save` | `admin.system.instance.manage` (+ Core Administrator) | `Instances::save_in` | Fresh `base.system.instance.role.change` confirmation when changing `role` |
| `base.system_agent.installation_mode.read` (read) | Installation owner | `Instances::installation_mode_in` | None |
| `base.system_agent.installation_mode.set` | Installation owner | `Instances::change_installation_mode_in` | Fresh `base.system.installation.mode.change` confirmation when changing `mode` |

## Running proof

On a migrated disposable database seeded with `BILIBI_ENV=development cargo run -p bilibi-web --locked -- seed-production`:

```sh
BILIBI_DISPOSABLE_SYSTEM_AGENT_DEMO=yes cargo run -p bilibi-system-agent --example system-agent-walkthrough --locked
```
