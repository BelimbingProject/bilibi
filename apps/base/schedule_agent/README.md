# Schedule agent operations

**Use it for:** operation contracts for Schedule reads, task enable/disable/pause/resume/run-now/timing/retention writes, and connecting `/system/schedule` to `base/agent_api`.

**Not for:** schedule definitions, recurrence, occurrence claims, or execution (use `base/schedule`), or system-principal capability grants (use `base/authz_agent`).

`base/schedule` sits below `base/session` and `base/agent_api`, so these contracts live one module above both, just as `base/dashboard_agent` sits above `base/dashboard`. Both `/system/schedule` and AI Connect (`/mcp`, `/api/v1`) call the same owner facade methods (`Schedule::set_enabled_in`, `suppress_in`, `resume_in`, `run_now_in`, `run_now_for_tenant_in`, `set_time_in`, `reset_time_in`, `set_keep_days_in`) under one `PageContracts` / `Plans` transaction.

| Operation | Capability | Owner call |
|---|---|---|
| `base.schedule_agent.task.list` (read) | `admin.system.schedule.view` | `Schedule::tasks` |
| `base.schedule_agent.run.list` (read) | `admin.system.schedule.view` | `Schedule::run_page` |
| `base.schedule_agent.retention.read` (read) | `admin.system.schedule.view` | `board::keep_days` |
| `base.schedule_agent.tenant_task.list` (read) | `admin.schedule.tenant.view` | `Schedule::tenant_tasks` |
| `base.schedule_agent.tenant_run.list` (read) | `admin.schedule.tenant.view` | `Schedule::run_page` |
| `base.schedule_agent.task.enable` | `admin.system.schedule.manage` | `Schedule::set_enabled_in(..., true)` |
| `base.schedule_agent.task.disable` | `admin.system.schedule.manage` | `Schedule::set_enabled_in(..., false)` |
| `base.schedule_agent.task.pause` | `admin.system.schedule.manage` | `Schedule::suppress_in` |
| `base.schedule_agent.task.resume` | `admin.system.schedule.manage` | `Schedule::resume_in` |
| `base.schedule_agent.task.run_now` | `admin.system.schedule.execute` | `Schedule::run_now_in` |
| `base.schedule_agent.tenant_task.run_now` | `admin.schedule.tenant.execute` | `Schedule::run_now_for_tenant_in` |
| `base.schedule_agent.task.set_time` | `admin.system.schedule.manage` | `Schedule::set_time_in` |
| `base.schedule_agent.task.reset_time` | `admin.system.schedule.manage` | `Schedule::reset_time_in` |
| `base.schedule_agent.retention.set` | `admin.system.schedule.manage` | `board::set_keep_days_in` |

Installed tasks are enabled already; enable undoes a disable. Run-now previews include `active_overlap` and a warning when work is already active. For overlap history, see [Schedule](../schedule/README.md#claims-coalescing-and-overlap).

## Automation access for scheduled work

Scheduled work runs as installed ([ADR 47](../../../docs/architecture/decisions/47-an-installed-module-works.md)). `task.list` shows what a person switched off: `enabled`, `paused` and `denied`, the permissions that stop a task.

- `base.authz_agent.automation_consent.list` / `.set` (`kind: "schedule"`) withdraws, or gives back, the shared `scheduler` principal's `admin.system.schedule.execute` in the operator tenant or `admin.schedule.tenant-work.execute` in another tenant.
- `base.authz_agent.system_principal.list` / `.set` denies, or clears a deny of, any other key: `admin.tenancy.tenant.list` of `scheduler` in the operator tenant (needed for each-tenant fan-outs), and each task-specific `execution_principal`'s keys.

Both automation-access writes enforce Base Step-up (`base.authz.system_principal.set`), returning a `/ai/confirm/{id}` link in Staging and Production so the person enters their 2FA code in Bilibi.

## Running proof

On a migrated disposable database seeded with `BILIBI_ENV=development cargo run -p bilibi-web --locked -- seed-production`:

```sh
BILIBI_DISPOSABLE_SCHEDULE_AGENT_DEMO=yes cargo run -p bilibi-schedule-agent --example schedule-agent-walkthrough --locked
```
