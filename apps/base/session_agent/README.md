# Session agent operations

**Use it for:** shared AI Connect operation contracts and page hosting for operator session management (`/system/sessions`), account session management (`/settings/sessions`), and the session stats dashboard widget (`session.dashboard-stats`).

**Not for:** cookie verification, step-up windows, or session storage (use `base/session`).

Because `base/agent_api` depends on [`base/session`](../session/README.md), `base/session_agent.pages` mounts `SessionPages` and connects `SessionWriter` to `PageContracts`. Each confirmed browser or AI Connect write uses the same operation contract and runs in one `MutationBoundary` transaction. See [Ending a session](../session/README.md#ending-a-session) for the audit and notice rules.

The operations follow the [operator listing and termination rules](../session/README.md#listing) and the [staff self-service rules](../session/README.md#your-sessions). An AI connection protects the browser session that holds it.

| Operation | Use |
|---|---|
| `base.session_agent.session.list` | List active sessions across the installation |
| `base.session_agent.session.terminate` | End one session using the key from the operator list |
| `base.session_agent.own.list` | List your active staff sessions |
| `base.session_agent.own.sign_out` | Sign out one of your other sessions using the key from your list |
| `base.session_agent.own.sign_out_others` | Sign out all your other active sessions |

The AI Connect preview counts other sessions at preview time. The write signs out every other session active when it runs, and the receipt reports how many it ended.

## Running proof

Use the walkthrough runner with a disposable PostgreSQL database.

```sh
bash scripts/run-walkthroughs.sh session-agent
```
