# Schedule agent operations

**Use it for:** operation contracts for Schedule reads, task enable/disable/pause/resume/run-now/timing/retention writes, and connecting `/system/schedule` to `base/agent_api`.

**Not for:** schedule definitions, recurrence, occurrence claims, or execution (use [`base/schedule`](../schedule/README.md)), or system-principal capability grants (use [`base/authz_agent`](../authz_agent/README.md)).

`base/schedule` sits below `base/session` and `base/agent_api`, so these contracts live one module above both, just as `base/dashboard_agent` sits above `base/dashboard`. Both `/system/schedule` and AI Connect (`/mcp`, `/api/v1`) call the same owner facade methods (`Schedule::review_in`, `suppress_in`, `resume_in`, `run_now_in`, `run_now_for_tenant_in`, `set_time_in`, `reset_time_in`, `set_keep_days_in`) under one `PageContracts` / `Plans` transaction.

| Operation | Capability | Owner call |
|---|---|---|
| `base.schedule_agent.task.list` (read) | `admin.system.schedule.view` | `Schedule::tasks` |
| `base.schedule_agent.run.list` (read) | `admin.system.schedule.view` | `Schedule::run_page` |
| `base.schedule_agent.retention.read` (read) | `admin.system.schedule.view` | `board::keep_days` |
| `base.schedule_agent.tenant_task.list` (read) | `admin.schedule.tenant.view` | `Schedule::tenant_tasks` |
| `base.schedule_agent.tenant_run.list` (read) | `admin.schedule.tenant.view` | `Schedule::run_page` |
| `base.schedule_agent.task.enable` | `admin.system.schedule.manage` | `Schedule::review_in(..., true, expected_fingerprint)` |
| `base.schedule_agent.task.disable` | `admin.system.schedule.manage` | `Schedule::review_in(..., false, None)` |
| `base.schedule_agent.task.pause` | `admin.system.schedule.manage` | `Schedule::suppress_in` |
| `base.schedule_agent.task.resume` | `admin.system.schedule.manage` | `Schedule::resume_in` |
| `base.schedule_agent.task.run_now` | `admin.system.schedule.execute` | `Schedule::run_now_in` |
| `base.schedule_agent.tenant_task.run_now` | `admin.schedule.tenant.execute` | `Schedule::run_now_for_tenant_in` |
| `base.schedule_agent.task.set_time` | `admin.system.schedule.manage` | `Schedule::set_time_in` |
| `base.schedule_agent.task.reset_time` | `admin.system.schedule.manage` | `Schedule::reset_time_in` |
| `base.schedule_agent.retention.set` | `admin.system.schedule.manage` | `board::set_keep_days_in` |

Enable requires the fingerprint returned by `task.list`; a changed definition refuses the reviewed write. Run-now previews include `active_overlap` and a warning when work is already active. The browser records a refused operator overlap as skipped history. An AI commit refused by an overlap, including one arising after preview, rolls back without recording a skipped run.

## Automation access for scheduled work

Enabling a scheduled task only approves its definition fingerprint; scheduled work runs only where the tenant has granted automation access (`base/authz_agent`):

- `base.authz_agent.automation_consent.list` / `.set` (`kind: "schedule"`, `granted: true`) grants the shared `scheduler` principal `admin.system.schedule.execute` in the operator tenant or `admin.schedule.tenant-work.execute` in another tenant.
- `base.authz_agent.system_principal.list` / `.set` grants `scheduler` `admin.tenancy.tenant.list` in the operator tenant (required for each-tenant fan-outs), and grants each task-specific `execution_principal` `admin.schedule.tenant-work.execute` in a tenant or `admin.system.schedule.execute` in the operator tenant, plus every capability listed in `execution_capabilities`.

Both automation-access writes enforce Base Step-up (`base.authz.system_principal.set`), returning a `/ai/confirm/{id}` link in Staging and Production so the person enters their 2FA code in Bilibi.

## Running proof

On a migrated disposable database seeded with `BILIBI_ENV=development cargo run -p bilibi-web --locked -- seed-production`:

```sh
BILIBI_DISPOSABLE_SCHEDULE_AGENT_DEMO=yes cargo run -p bilibi-schedule-agent --example schedule-agent-walkthrough --locked
```
