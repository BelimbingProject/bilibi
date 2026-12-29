# Agent command line (`bilibi-axi`)

**Use it for:** letting an agent in a terminal use Bilibi as the signed-in person: check the connection, search, read, and make reviewed writes.

**Not for:** operating a server (`bilibi-web migrate`, `seed`, …), or anything the API does not offer. It adds no operation of its own.

`bilibi-axi` is one more door to the operation contracts ([ADR 01](../../docs/architecture/decisions/01-agent-first-operations.md)). It signs in with the OAuth device grant and calls `/api/v1`. The same person, the same capabilities, the same reviews and the same audit apply as through MCP.

## Build and sign in

```sh
cargo build --release --locked -p bilibi-axi      # target/release/bilibi-axi
bilibi-axi login https://bilibi.example.com        # prints a code and a link
bilibi-axi login --wait                            # after the person approved
bilibi-axi hello
```

- **The person approves in their browser.** `login` prints the code and the `/oauth/device` link; the person opens it, checks the code and approves. Nothing is typed into the terminal.
- **`login --wait [seconds]`** polls until the person decided, the code ran out (ten minutes) or the seconds passed (120 by default). Run it again while it still says waiting.
- **Several Bilibis.** Each sign-in is saved under its server name (`Instance::server_name`); commands use the last one, or `--server <name>`.
- **`logout`** forgets the saved sign-in. The connection itself ends when the person revokes it under **AI Connect**.

## Commands

| Command | Does | API |
| --- | --- | --- |
| *(none)* | Where this machine is signed in, the instance, and what to run next | `GET /api/v1/hello` |
| `hello [message]` | Checks the connection and the sign-in | `GET /api/v1/hello` |
| `search <words> [--kind read\|write] [--limit N] [--unavailable] [--full]` | The ten best operations, guides and pages for a task in your own words, or up to 50 with `--limit` | `GET /api/v1/search` |
| `describe <key> ... [--full]` | Inputs and permissions of up to 20 operations | `GET /api/v1/operations/{key}`, or `GET /api/v1/operations?keys=…` for several |
| `guide <key> ...` | The text of up to 20 guides | `GET /api/v1/guides/{key}`, or `GET /api/v1/guides?keys=…` for several |
| `read <key> [field=value ...] [--input <json\|@file\|->]` | Calls a read operation | `POST /api/v1/operations/{key}/call` |
| `read --file <path\|->` | Calls up to 20 reads at once; each entry of `results` has its own answer or `error` | `POST /api/v1/reads` |
| `plan <key> [field=value ...]` or `plan --file <path\|->` | Checks writes without writing; prints the review and a `ref` | `POST /api/v1/plans` |
| `commit <ref> [--code-stdin] [--without-review]` (plus `plan`'s arguments when values were not saved) | Sends the operations `plan` saved under the ref: asks for their review again, and writes when it is still the one reviewed (`--without-review` sends `without_review: true` when Permissions is **Save without asking** or **Full access**, or when `plan` answers `without_approval`) | `POST /api/v1/plans`, then `POST /api/v1/plans/commit` |
| `review <key> [field=value ...] [--replaces <id>]` or `review --file <path\|-> [--replaces <id>]` | Opens a Bilibi review link the person can edit and approve | `POST /api/v1/reviews` |
| `review-status <id> [--wait seconds]` | Reads the receipt immediately or waits up to 25 seconds for a change | `POST /api/v1/reviews/status` |

- **Values.** `field=value` reads the value as JSON when it parses (`3`, `true`, `[1,2]`) and as text otherwise; write `field='"3"'` for the text 3. A `--file` can be a JSON list of `{"key":…,"input":{…}}` steps for `plan`, `read` or `review`. For one review operation applied to multiple entries, `review --file` also accepts a JSON object containing only `key` and `entries`. Pass replacement metadata through `--replaces`.
- **Output** is [TOON](https://toonformat.dev): `key: value` lines, `name[N]{columns}:` tables and a `help[N]:` list of the next commands. `--json` prints the server's JSON instead.
- **Exit codes:** 0 done, 1 refused or failed (`error:` and `code:` say why), 2 wrong usage. A list of several exits 0 even when some entries were refused.
- **Self-report.** Set `BILIBI_AGENT_SELF_REPORT` to `harness/model-version-effort`; it is sent with every request as evidence, never authority (`apps/web/README.md`).

Share the `review_url` from `review` so the person can edit and save in Bilibi. Run `bilibi-axi review-status <review_id> --wait 25` with the same sign-in. Repeat the status check while the review is open. Report the confirmed rows and links as soon as the person saves. Never repeat the write to check the result. See [editable write reviews](../base/agent_api/README.md#editable-write-reviews) for the status and access rules.

### Reviewed writes and the ref

**Upgrade note.** Upgrade the Bilibi server to version 0.3.0 or later before using this CLI to plan and commit reviewed writes. The CLI needs the server's review digest to check that the plan still matches.

`plan` prints the server's review and a `ref`: the whole SHA-256 (64 hex characters) of what was reviewed and where.

| The ref binds | So that |
| --- | --- |
| The address and the sign-in the plan was made with | A ref cannot be used on another Bilibi, or under another sign-in to the same one |
| The ordered operations and their inputs, with the values the review filled in | What is written is what was reviewed, such as a call's default times |
| The [server’s review digest and request key](../base/agent_api/README.md#reviewed-safe-writes) | A change to the reviewed preview requires a fresh ref |

`commit <ref>` rechecks the saved operations with the server. If the write is pending, it goes ahead only when the new review gives the same ref. If the ref has changed, it answers `STALE_REF` and writes nothing. `plan` keeps the reviewed operations in an owner-only file beside the sign-in. It never saves write-only values, which include secrets and file contents, only their field names: give `commit <ref>` the same operation arguments as `plan` again, and a missing one is refused as `MISSING_INPUT` before anything is sent. The file includes the server's request key. Repeating a committed ref returns [the server's saved-write receipt](../base/agent_api/README.md#reviewed-safe-writes). In JSON output, the CLI places the receipt fields at the top level alongside any waiting-chat count. Pending refs from before the switch to the server review digest require a new `plan`. `STALE_REF`, `PLAN_REJECTED`, sign-out or the next run after a day removes the file. The server still rechecks every operation when it commits: the ref is this door's guard, not an approval Bilibi relies on.

**Permissions.** `hello` prints the effective `permission` and `permission_label`. A valid plan prints the commit command with `--without-review` when the server returns `may_skip_review: true`. Pass `--without-review` only for **Save without asking** or **Full access**, or when `plan` answers `without_approval`; otherwise **Ask before saving** refuses with `REVIEW_REQUIRED` and `settings_url` ([ADR 37](../../docs/architecture/decisions/37-save-without-asking-on-ai-connections.md)). Actions that always need 2FA still ask for it.

**2FA.** When a commit answers `STEP_UP_REQUIRED`, show the person the returned `confirm_url` in Bilibi. Wait with `read core.agent.confirm.status confirm_id=… wait_seconds=25`, then repeat the commit after confirmation. If the operation [accepts a code on commit](../base/step_up/README.md#agent-flow), you can use `bilibi-axi commit <ref> --code-stdin` and supply the code on standard input. This keeps the code out of arguments, shell history and inherited environment variables.

### What a failure means

| Code | Meaning |
| --- | --- |
| `NO_CONNECTION` | No answer came back: the network or the address |
| `BLOCKED_BEFORE_BILIBI` | Something in front of Bilibi answered with a page that is not JSON: a firewall or CDN ([server installation](../../docs/server-install.md#a-firewall-identity-proxy-or-cdn-in-front-of-bilibi)) |
| `NOT_SIGNED_IN`, `SIGN_IN_NEEDED`, `AUTHORIZATION_PENDING` | The sign-in: run `login` |
| `AI_SWITCHED_OFF` | The connection's switch is off; the answer carries the settings address |
| `FORBIDDEN`, `INVALID_INPUT`, `PLAN_REJECTED`, `UNKNOWN_OPERATION`, … | The server's own answer about this request, with its fields. `INVALID_INPUT` also lists the operation's input fields |

## The saved sign-in

**A token never appears in an argument, an environment variable, a log line or an error.** It arrives in a token response and leaves in an `Authorization` header to the address it was issued by. An answer from the sign-in endpoints prints its error code and nothing else, however it is shaped, and no error prints a field whose name says token, secret, password or code.

- **Where:** `BILIBI_AXI_HOME`, else `bilibi-axi` under `XDG_CONFIG_HOME` (or `~/.config`). The folder is `0700` and each file `0600`. A file other accounts can read is refused, with the `chmod` to run.
- **Linux and macOS only.** On a system where the program cannot make a file owner-only this way (Windows outside WSL), it saves no sign-in and says so, rather than write one other accounts might read.
- **Writes** replace the file whole: a new `0600` file, then a rename.
- **One refresh at a time.** Bilibi rotates the refresh token on every use, and reusing a spent one can end the connection ([Core Agent](../core/agent/README.md) has the rule). Every read-refresh-write runs under a lock file, so two commands at once never spend the same one.
- **One address.** Tokens go only to the address given to `login`, which must be the address that Bilibi states for itself (`/.well-known/bilibi`). The client follows no redirect and refuses plain HTTP except to this computer.
- No other credential is kept: no password, no database address. There is no in-process mode that would need one.

## Only a door

**The command line holds no decision.** Whether an input is valid, whether the account may do it, what a write would change and whether it still may are the server's answers, printed as they came. Two checks keep it that way:

| Check | What it holds | Where |
| --- | --- | --- |
| Structure | The program links no workspace crate and no database driver, so it has nothing to decide with and no path to data but the API | `scripts/cli-door.py`, run by CI |
| Behaviour | The same request through the command line and through MCP gives the same JSON: `hello`, search, describe, read, a list of each, a refused input, an unknown key, a write's review, and a write the account may not make. Every request it made reached `/api/v1`. An unknown ref and another sign-in are refused, an expired plan is swept and refused, a refused commit removes its plan, file content is never saved and is given again at commit, and `commit` takes no operations for a plan saved whole. The [hourly rate walkthrough](examples/two_doors/bindings.rs) exercises review bindings through the CLI, MCP and the editable review endpoints. A call planned without times saves the reviewed ones after a delay, and a file sent as `content` commits by ref. The AI Connect flows log a call from a title alone, find it by search (with the record kind a reference uses), upload a file and attach it as a document, send an 8 MiB file inside the tool call (one byte more, bad base64 and a nameless upload are refused), and show the 406 naming the Accept header. No token, no 2FA code and no credential from a malformed sign-in answer is printed, and the saved sign-in is private | `examples/two-doors-walkthrough.rs`, run by `scripts/run-walkthroughs.sh two-doors` |

To add a command: add the operation or the endpoint on the server first, make the command print its answer, and add the same call through MCP to the walkthrough. A command that needs a rule of its own is a sign the rule belongs in the contract.

```sh
DATABASE_URL=postgres://… scripts/run-walkthroughs.sh two-doors
```
