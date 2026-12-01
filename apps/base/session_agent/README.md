# Session agent operations

**Use it for:** shared AI Connect operation contracts and page hosting for operator session management (`/system/sessions`), account session management (`/settings/sessions`), and the session stats dashboard widget (`session.dashboard-stats`).

**Not for:** cookie verification, step-up windows, or session storage (use `base/session`).

[`base/session`](../session/README.md) sits below `base/agent_api` (`base/agent_api` depends on `base/session`), so `base/session_agent` sits one layer above both and wires `SessionPages` and `SessionWriter` through `PageContracts`. Browser confirmations and MCP/API calls invoke the exact same session lookup, authorization, termination, audit, and `core/user.session_ended` notice rules inside one `MutationBoundary` transaction.

| Operation | Access | Owner call | Scope |
|---|---|---|---|
| `base.session_agent.session.list` (read) | `admin.system.session.list` (+ Core Operator) | `Sessions::list` | Platform-global metadata (foreign users stay `User <id>`) |
| `base.session_agent.session.terminate` | `admin.system.session.list` and `admin.system.session.manage` (+ Core Operator) | `Sessions::terminate_maybe_current` | Refuses caller's current browser session (or AI connection's holder session) |
| `base.session_agent.own.list` (read) | Signed-in staff (not impersonating/portal/setup) | `Sessions::own_sessions` | Signed-in user's own active staff sessions |
| `base.session_agent.own.sign_out` | Signed-in staff (not impersonating/portal/setup) | `Sessions::terminate_own` | One other session belonging to signed-in user |
| `base.session_agent.own.sign_out_others` | Signed-in staff (not impersonating/portal/setup) | `Sessions::terminate_others` | All other own sessions (keeps current browser or AI holder session) |

## Running proof

On a migrated disposable PostgreSQL database seeded with `BILIBI_ENV=development cargo run -p bilibi-web --locked -- seed-production`:

```sh
BILIBI_DISPOSABLE_SESSION_AGENT_DEMO=yes cargo run -p bilibi-session-agent --example session-agent-walkthrough --locked
```
