# Bilibi

I'm Kiat, a solo builder. I started Belimbing in 2025. It is named after Bukit Belimbing, a small industrial area in Malaysia where about a hundred small and medium companies operated. The people there are the experts in their own work. They know what they want. The software built for them often does not work the way they want. It is expensive, inflexible, and the licenses are a burden. That is the digitization bottleneck. With AI, this must change. Belimbing is an application platform. It started in Bukit Belimbing, but it is for businesses everywhere.

Bilibi is a rewrite of Belimbing, built in Rust. Belimbing was the first, in Laravel. Rust was chosen for low memory use and for a better AI bot contract. Talking to small business owners, I realized it is impractical to ask them to provision servers and maintain them. So Bilibi is multi-tenant from the ground up, and an IT service provider can run it as SaaS for their clients.

Bilibi is MIT-licensed, like the earlier iterations. The architecture is the same four roots: Base, Core, Domains, and Extensions. Base and Core contain shared modules for the app that you want to build. The difference between Base and Core is that Base has no business logic, whereas the modules in Core deal with business records, such as companies, people and products. Your app includes the Core modules used by its web host, Domains and Extensions. This is where the [Bilibi app maker](https://github.com/BelimbingProject/bilibi-app-maker) comes in. It packages your Bilibi app into the smallest footprint possible, with no bloat, and serves exactly what you need. Domains are business areas, this is where the domain experts work with AI to build what they want. Extensions are company-specific changes, such as a custom report or a new feature. You own what you build, you can share it, sell it, or keep it to yourself. Bilibi is also the framework for building them: Domains and Extensions plug into its foundation and follow its rules.

**Status:** in active development, before 1.0. The latest release is [0.2.0](https://github.com/BelimbingProject/bilibi/releases/tag/v0.2.0). The `main` branch is on 0.3.0, not yet released, and this page describes `main`.

- Security built in from the start: per-tenant isolation in every query, fine-grained permissions, append-only audit, two-factor step-up. Not certified for any compliance standard yet.
- Agent-operable: people and AI bots act through the same checks.
- Business areas (Finance, Factory, and so on) are separate repositories you mount in. Company-specific changes live in your own extension, never in the core.
- Multi-tenant: one installation serves many companies, each isolated from the others.

## Who it is for

- Small and medium businesses, and larger organisations connecting their existing identity provider.
- Developers and builders serving businesses.
- IT service providers.
- SaaS founders and builders.

## Why Bilibi

- Your people know the work. They describe it, an AI bot builds it, and they check that it does the job.
- You own it. When the job changes, you change the system.
- You need a small team, not a large one. Sign-in, permissions, and audit are already there.
- The goal: a user asks an AI bot for what they want done, and the agent does the work through Bilibi's MCP.

## Do not choose Bilibi if

- You want a finished package, and someone else to blame when it does not fit.
- Your people cannot describe how the work goes, or check whether what was built is correct.
- You need a stable 1.0 product. Before 1.0, an upgrade can need changes to your Domains and Extensions.
- You need backups copied to a second place for you. A server keeps them on the same disk, and copying them off is your job.

## What works today

- **Sign-in:** server-held sessions, Argon2id passwords, password reset, limits on wrong passwords (per account and per sender, operator settings), and optional [company OIDC single sign-on](apps/core/user/sso.md) with provider 2FA and role mapping, plus optional [SCIM provisioning](apps/core/user/scim.md) with immediate deactivation.
- **Permissions:** roles, capabilities and direct grants; a deny always wins; sensitive fields can be masked.
- **Backups:** a server set up with `install-server.sh` backs up its database, uploaded files and keys every night, checks each backup with a test restore, and [restores one with a single command](docs/backup-and-restore.md).
- **[Server problems](apps/base/monitor/README.md):** the installation owner is told when the disk is almost full, background jobs are stuck, email cannot be sent or backups fail. A server set up with `install-server.sh` also emails the owner when Bilibi stops answering. To hear that the machine itself is off, [check it from outside](docs/server-install.md#watching-that-it-is-up).
- **Companies, people and addresses:** lists, details and inline edits, scoped to the tenant.
- **[Knowledge](apps/core/knowledge/README.md#pages-record-panels-and-portal-help):** open Knowledge to write guides and policies, ask your AI for answers with citations, or publish customer help.
- **Audit:** every change records old and new values and who made it, in the same save; append-only.
- **Notifications and mail:** a live notification bell and a To do list. Email goes out through your SMTP relay; on your computer, without one, it is written to `.local/mailbox/`.
- **Shared by every business area:** [approvals](apps/base/workflow/README.md), [search](apps/base/search/README.md), [saved reports](apps/base/reports/README.md), [fields you add yourself](apps/base/custom_fields/README.md), and [CSV import and export](apps/base/bulk_data/README.md).
- **Agent access:** agents sign in for a person through OAuth and work through `/api/v1` and `/mcp`. Connection details are on My settings, under AI Connect. The tab holds one prompt the person pastes into their AI bot, so the agent connects itself. In AI Chat, a person can send the bot a message.
- **Database tables:** an owner-only, read-only view of every table, with data, schema and relationships.

### Business areas

Each one is a separate repository that you add with `./bilibi add <name>`. All are still in development. CI builds each one with `main` and starts it.

| Name | What it covers |
| --- | --- |
| [`finance`](https://github.com/BelimbingProject/bilibi-dom-finance) | Ledger, bills and payments, invoices and receipts, bank reconciliation, fixed assets, SST, Malaysian e-invoices and reports |
| [`commerce`](https://github.com/BelimbingProject/bilibi-dom-commerce) | Quotations, sales orders, counter sales, delivery orders and returns |
| [`people`](https://github.com/BelimbingProject/bilibi-dom-people) | Employment records, attendance, leave, claims, skills, training, performance and payroll |
| [`people_connector`](https://github.com/BelimbingProject/bilibi-dom-people-connector) | Reads the People directory in the same installation; no outside HR system yet |
| [`factory`](https://github.com/BelimbingProject/bilibi-dom-factory) | Stock and lots, formulas and routings, and production orders |
| [`supply_chain`](https://github.com/BelimbingProject/bilibi-dom-supply-chain) | Suppliers, purchase requests and orders, goods received, warehouse transfers, picking and packing |

## Where to start

Start in one of two places, depending on what you want to do:

| You want to… | Start in | What you get |
| --- | --- | --- |
| Build your own product on Bilibi | [`bilibi-app-maker`](https://github.com/BelimbingProject/bilibi-app-maker) | Your own application: Bilibi at a tested version, ready for you to add Domains, release, and install on your servers |
| Change Bilibi itself, or build a Domain or Extension for everyone | `bilibi` (this one) | Bilibi's latest source code, to change and send back as pull requests |

Both start the same way: clone the repository, then run `./bilibi start`. Bilibi opens in your browser at the sign-in page.

New to Bilibi? The [get started guides](docs/guides/get-started/README.md) cover the install, your first day and connecting your AI bot.

For example, a company that wants Bilibi for its own business clones the app maker, runs `./bilibi start`, and adds the Finance Domain. When it works for them, they push it to their own private repository and release it to their server. Someone fixing a Bilibi bug clones this repository instead, and sends the fix as a pull request.

If you started here and want to keep what you built as your own product, `./bilibi new my-bilibi` turns it into an application, in a new folder next to this one.

### The three kinds of repository

| Repository | What it holds |
| --- | --- |
| `bilibi` (this one) | Bilibi's source code: the Platform |
| [`bilibi-app-maker`](https://github.com/BelimbingProject/bilibi-app-maker) | The app maker: where every application starts, with its starting files and the `./bilibi` commands |
| Your application, such as `your-company/my-bilibi` | One product: the Bilibi, Domain and Extension versions it uses, and its releases |

You clone the app maker, and your clone becomes your application. It keeps the maker's working parts as they are, such as the `./bilibi` commands and the release scripts, and you replace its sample parts with your own.

## Run it locally

1. Clone Bilibi and enter its folder:

```sh
git clone https://github.com/BelimbingProject/bilibi
cd bilibi
```

2. Start it:

```sh
./bilibi start
```

`start` checks the tools, runs the existing setup when needed, activates newly installed Rust tools in the same shell, and launches local sources. Setup installs the Rust version pinned in `rust-toolchain.toml`, PostgreSQL 18, Caddy, mkcert and Node.js 22 or newer (Node.js 24 when it installs it). You do not need a GitHub account. An AI agent follows these same steps.

Bilibi opens the staff sign-in page when it is ready. Sign in as `ai@agent.my` / `bilibi-dev` (development seed only). Every checkout gets two HTTPS names: staff at <https://bilibi.localhost> and public pages at <https://shop.bilibi.localhost>, plus its own private database. `BILIBI_DEV_HOST=<name>.localhost` changes the pair to `<name>.localhost` and `shop.<name>.localhost`. Caddy and local certificate trust are required because the two sites use hostname-bound secure cookies. If this checkout is already running, `./bilibi start` says so at its address and, in a terminal, offers to restart only that instance. If either name belongs to another checkout that is running, startup stops, names that folder and gives the exact `BILIBI_DEV_HOST` line to change; an entry left by a checkout that is no longer running is taken over.

### Supported environment

Use apt-based Ubuntu or Debian, or Arch Linux and its derivatives (including Omarchy), with Git, Bash and network access. These distributions also work in WSL2. On Arch, setup performs a full system upgrade when it installs missing packages, as required by pacman. Installing missing packages needs root or sudo privileges. Setup may ask for your sudo password in the terminal; one command does not mean unattended installation.

On Arch/Omarchy, setup uses `pacman` and the Node.js 24 LTS package (`nodejs-lts-krypton`). Setup keeps an installed Node.js 22 or newer. Setup refuses a different PostgreSQL major. Rustup selects the pinned Rust version for this checkout without changing your global default.

Python 3.11 or newer is required. Ubuntu 20.04 and 22.04, and Debian 11, ship older Python versions. Upgrade to Ubuntu 24.04 or newer, or Debian 12 or newer, before starting; setup does not replace the distribution's Python. Local Caddy and certificate trust are required, including Windows trust in WSL2: the launcher refuses an HTTP fallback because the staff and public sites use hostname-bound secure cookies.

### Commands in a Platform clone

Run commands from the clone's root. `./bilibi help` shows the same list. Your branches, staged files and uncommitted edits are always kept.

| Command | What it does | When to use it |
| --- | --- | --- |
| `./bilibi start` | Installs anything missing, runs Bilibi, and opens it in your browser the first time you start this checkout | Every time you want to run Bilibi. Leave it running; it rebuilds when the code changes. |
| `./bilibi stop` | Stops the Bilibi started from this clone, from any terminal: the launcher, cargo-watch, a build in progress and the app, then frees their ports. Says so when nothing is running. | When you want it off without finding its terminal. Closing the terminal, Ctrl-C and sending SIGTERM to the launcher also stop its children before it exits. |
| `./bilibi add <name>` | Adds a Domain or Extension, such as `finance` | When you want to try or develop a Domain or Extension. Run `start` again afterwards. |
| `./bilibi update` | Gets the latest Bilibi changes, and moves the Domains and Extensions you added to their newest recommended versions, plus those from repositories you trust | Any time, including while `./bilibi start` runs in another terminal; it rebuilds and restarts by itself |
| `./bilibi status` | Lists Bilibi and what you added, with each one's branch and uncommitted changes | When you want to see what you have changed |
| `./bilibi setup` | Installs the tools only, without starting Bilibi | When you want the tools ready in advance |
| `./bilibi check` | Checks your change the way CI does: the Domains and Extensions you added, and the Platform when you added none or changed it too. Only problems your change adds fail. | Before you open a pull request. `./bilibi check rules` is the quick part, without compiling. |
| `./bilibi cargo <args>` | Runs a Cargo command in the Platform | To build or check Rust code without starting Bilibi |
| `./bilibi new <name>` | Turns what you have here into your own application, in a new folder next to this one | When you want to keep what you built as your own product |
| `./bilibi help` | Shows the command list | Any time |

`build` and `release` work only in an application; here they say how to make one.

`start` prints `Started in N s` above the listening address, or `Start failed after N s` if the app never listened. `setup`, `add`, `update`, `check` and `new` end with how long they took, whether they passed or failed.

`new` copies the [app maker](https://github.com/BelimbingProject/bilibi-app-maker). The [application workspace guide](docs/application-workspaces.md) covers the next step, Git ownership and migration; [ADR 03](docs/architecture/decisions/03-application-workspaces-one-front-door.md) records the decision. `./bilibi start` installs the tools and safeguards the app needs.

Run `./bilibi update` any time to bring an existing clone up to date, including while `./bilibi start` runs in another terminal; it rebuilds and restarts by itself. It fast-forwards your branch from its upstream. A published branch whose changes already reached the default branch, including an exact squash merge, can safely return to that default branch. Other local commits and source edits stop the update with a concrete next step. Recognised generated composition and its reproduced dependency lock are regenerated; real edits are never discarded or silently stashed. Update never downgrades a component. Before fetching, it changes official Platform, Domain and Extension origins under the former `BelimbingApp` organization to `BelimbingProject`; it warns and leaves any other former-organization origin alone. Clean official component branches fast-forward from their upstreams under the same safeguards. A component from a repository outside the official list (your own or your company's) is asked about once: `<owner>/<repo> isn't in Bilibi's official list. Trust it for updates? (y/n)`. Yes records it in `.local/update-trust.txt` (delete its line to stop trusting it) and its branch then moves under the same safeguards. Without a terminal, update never asks: it skips the component and prints how to trust it. A dirty, unpublished, diverged, symlinked or untrusted component stays where it is, with its path and reason printed; this does not stop the other components.

### Commit safeguard

**Commit component changes in their own repositories.** `start`, `setup` and `add` install a pre-commit hook in this repository. The hook runs `python3 scripts/discover-modules.py --check --staged`. It rejects staged mounted Domain or Extension linkage and foreign path packages in `Cargo.lock`, and ignores HEAD, so a commit that removes a mounted composition already at HEAD is allowed. CI runs the full `--check`, which also judges the committed tip, and remains authoritative because Git hooks can be bypassed.

Installation is local to this repository and safe to repeat. An existing executable `pre-commit` is retained as `pre-commit.bilibi-original` and runs after the discovery check; other hooks and `core.hooksPath` stay unchanged. Relative and absolute hook paths inside the repository are supported. Installation refuses external shared directories, symlinks, tracked hooks and a conflicting backup rather than overwrite them. `start` and `setup` print that refusal and carry on; `add` stops until you resolve it.

For an unsafe hook location, create an untracked directory inside this checkout (for example `.local/hooks`), copy your existing hooks into it, then deliberately set `git config --local core.hooksPath .local/hooks` and run `python3 scripts/install-platform-hook.py`. Keep any existing backup for inspection; do not overwrite it. If your project tracks hooks, keep its originals and use this local copy for chaining. Do not point the local setting at a shared directory.

A rejected commit names its repository and offending file. Unstage the mounted composition files (or stage their unmounted form), commit Domain or Extension edits in their own repositories, and follow the [unmount instructions](apps/domains/AGENTS.md) before preparing Platform composition changes. Do not hide generated changes with index flags.

### Keep your own application

Run `./bilibi new my-bilibi` from the Platform root, then `cd ../my-bilibi && ./bilibi start`. It creates your own application repository from the current Platform, Domains and Extensions. Commit and push source changes first; the command refuses unpublished commits and occupied destinations. Generated composition changes may stay local.

The application saves source URLs, exact commits and the resolved dependency lock. Its sources are independent clones under `sources/platform/`; the trial's database, media, configuration and keys stay untouched. You can also keep a Platform-only application. See [application workspaces](docs/application-workspaces.md) for Git ownership, releases, existing-checkout migration and rollback.

### Local launcher

The launcher reads its settings from your shell first, then from an optional `.env` in the folder of the `./bilibi` you ran (the application root for an app-maker application), then uses defaults. `.env` is never committed; copy `.env.example` to `.env` and uncomment a line to change it. A line the launcher does not know is ignored with a message. Restart the launcher after editing it. The lines it accepts:

| Line in `.env` | What it changes | Default |
|----------------|-----------------|---------|
| `BILIBI_DEV_HOST` | The staff address under `.localhost`; the launcher also creates `shop.<name>` for public pages | `bilibi.localhost` and `shop.bilibi.localhost` |
| `BILIBI_DEV_PORT` | The first of the two backend ports behind Caddy | The first free pair from 4300 |
| `BILIBI_OPEN_BROWSER` | Open the sign-in page in your browser when the app is ready, on the first start of a checkout only, `1` or `0` | `1` |

Servers never read `.env`: `install-server.sh` writes each server instance its own `env` file ([server installation](docs/server-install.md)).

The launcher sets `BILIBI_ENV=development` unless you already set it, so the install seed identifies a fresh local copy as Dev. A saved role in Server Instance takes precedence. It starts a private database, builds, migrates, updates built-in roles and rebuilds on change. After `./bilibi add <name>`, starting Bilibi updates Tenant Owner and Staff with the installed module's declared permissions before sign-in. The terminal reports how many built-in roles changed. While the HTTPS app is down, its waiting page shows the current build step and elapsed time. A failed build shows the latest diagnostics; fix the error and save a file to rebuild. Cargo output stays in the terminal, and a previous successful build keeps serving until its replacement is ready. If a migration says it "requires a fresh database", the local database predates a clean-break change: stop Bilibi, delete `.local/postgres18` (or empty the database named by `DATABASE_URL`) and run `./bilibi start` again; back it up with `pg_dump` first if you need its data. Restart it after changing an environment variable.

The launcher's Rust build ends with its elapsed time, the number of crates Cargo reported compiling, its exit code and the timing report at `target/cargo-timings/cargo-timing.html`. A start after stopping still asks Cargo to check the build; a successful build reporting `0 crates compiled` reused the compiled crates, even if that check took time.

`./bilibi start` stores three keys for this checkout when they are not already set. `BILIBI_SETTINGS_KEY` is `.local/dev/settings.key`. `BILIBI_USER_SIGNING_KEY` is `.local/dev/user-signing.key`. `BILIBI_MEDIA_SIGNING_KEY` is `.local/dev/media-signing.key`. The first run creates a missing file as 64 hex characters (32 random bytes) with mode 0600. Later runs read that same file. The launcher leaves an existing key file as it is. Replacing `settings.key` would make every secret setting and authenticator key unreadable. `.local/` is not committed. Restart the launcher after you change one of these files.

## Configuration

| Variable | Use |
|----------|-----|
| `DATABASE_URL` | PostgreSQL 18. Unset: this checkout's private instance under `.local/postgres18`, on a port chosen once (5438 when free) and remembered in `.local/postgres18/port` |
| `APP_ORIGIN` | The exact staff origin, no trailing slash. Staging and Production refuse to start unless it is HTTPS; see [HTTPS for OAuth](docs/server-install.md#https-for-oauth) |
| `BIND_ADDR` | Staff listen address, default `127.0.0.1:3000` |
| `PUBLIC_ORIGIN` | The public listener's origin: its scheme and port. Each request's hostname names a tenant's public site (`base/public`; the launcher binds `shop.<name>.localhost` to tenant 1). Omit it together with `PUBLIC_BIND_ADDR` to serve no public routes |
| `PUBLIC_BIND_ADDR` | Public listen address. Required with `PUBLIC_ORIGIN` and different from `BIND_ADDR` |
| `DATABASE_POOL_SIZE` | Database connections one app process may hold, 1 to 1000, default 16. System Info shows it as Pool Size. Keep the total of every process under PostgreSQL's `max_connections` |
| `DATABASE_POOL_WAIT_SECONDS` | How long a request or job waits for a free connection before it is refused (a page answers 503, a job retries), 1 to 300, default 5 |
| `MAIL_HOST` | SMTP relay. Unset: write mail to `.local/mailbox/` |
| `BILIBI_USER_SIGNING_KEY` | 64 hex characters, for email verification links. Unset: `./bilibi start` supplies one |
| `BILIBI_SETTINGS_KEY` | 64 hex characters. Encrypts secret settings and authenticator keys. 2FA setup refuses without it. Unset: `./bilibi start` supplies one |
| `BILIBI_MEDIA_SIGNING_KEY` | 64 hex characters, for signed file links. Unset: `./bilibi start` supplies one |
| `BILIBI_SSO_ALLOW_PRIVATE_ENDPOINTS` | `1` lets company sign-in reach identity providers on private networks and literal-loopback HTTP. Unset: public HTTPS only. See [company sign-in](apps/core/user/sso.md) |
| `BILIBI_ENV` | `development`, `staging` or `production`. Initial role for the install seed. Unset means `production`; `./bilibi start` defaults to `development`. Later role changes use Server Instance. Other values refuse installation |

Use [Server Instance](apps/base/system/README.md) to set the stored role. To customise the staff interface for your installation, see [Change the installation brand](apps/base/branding/README.md#change-it).

The stored server role also decides whether ordinary Base Step-up checks apply. A Core Administrator can change it on Server Instance with a fresh 2FA check; every change is audited.

| Server role | Step-up operations (declared by each module, set per tenant) |
|--------------|--------------------------------------------------------------|
| Dev | Skip ordinary checks; role and software changes still need a fresh check (a code, or one unused check from the last five minutes) |
| Staging, Production | Ask as each tenant's policy says: a check within a sliding 30-minute window, capped at 6 hours (tenant settings), or every time |

- Choose Dev only for a development copy. A missing install value defaults to Production.
- Each account sets up its authenticator at `/settings/two-factor`. Tenants choose what asks for it at `/authz/step-up`. See [Base Step-up](apps/base/step_up/README.md).

Terminate TLS at a reverse proxy, and keep the database on a private network: Bilibi connects to PostgreSQL without TLS.

## Run it on a server

`scripts/install-server.sh` sets up Dev, Staging and Production instances under `/opt/bilibi`, each with its own database, service and address, and puts releases into service. The install seed saves the initial `BILIBI_ENV` role in settings. Later changes use the protected Server Instance page. Build software on your own machine, then install the tested release on any of them. Follow the [server installation guide](docs/server-install.md) to set up an instance, its server owner and first owners of customer tenants. For a running server, see [reviewed updates and Undo](docs/server-install.md#putting-a-release-into-service). To let your own AI assistant install it, give it [the Install Bilibi skill](docs/install-with-ai/SKILL.md) ([guide](docs/install-with-ai/README.md)).

## Add a business area

A Domain such as Finance is its own repository, mounted as a real folder (not a submodule or symlink):

```sh
./bilibi add finance
./bilibi add commerce
./bilibi start
```

Commerce adds Products, Quotations and Sales orders under the Commerce menu.

The other names are under [Business areas](#business-areas). `add` uses the official repository's default branch. Repeating it keeps an existing checkout, branch and edits, and refreshes discovery and the working dependency lock. A conflicting destination or different origin is refused for you to inspect. Generated composition and lock changes stay local to Platform. To build from a recommended release commit, use the [installation commands in Software](apps/base/software/README.md#add-a-domain).

Rules for manual mounting, private repositories and unmounting: [`apps/domains/AGENTS.md`](apps/domains/AGENTS.md) and [`apps/extensions/AGENTS.md`](apps/extensions/AGENTS.md). Extensions use the same `add` command and mount under `apps/extensions/`.

## Checks

Use `./bilibi cargo build -p bilibi-web` to build the Platform without starting it. This command prepares the same stylesheet as `./bilibi start`. Use `./bilibi cargo clippy` for checks and the walkthrough runner for runtime tests.

On a local Linux filesystem that supports copy-on-write, a fresh target can start from third-party files compiled in another checkout on the same machine. Bilibi crates and executables are built in each checkout's own target. Cargo checks the files and builds any dependencies it still needs.

You can find the shared files under `~/.cache/bilibi`, or under `$XDG_CACHE_HOME/bilibi` if you set that variable. On first use of a build mode in a target, Cargo can start with missing dependency files from the last complete layer. If that layer is missing or 24 hours old, Bilibi can start a background refresh using downloaded dependencies. Warm targets that already used the layer run Cargo directly. One refresh runs at a time per cache with low CPU and idle disk priority and up to two Cargo jobs. Narrow `-p` commands can select different dependency features, so Cargo may compile those variants. After a failed refresh, Bilibi waits six hours before retrying that layer. Missing offline downloads can be retried on the next eligible command. Cleanup keeps the three most recently used lockfile and toolchain generations, including their build, check and Clippy layers. Generations expire after three days without use. Set `BILIBI_DEPENDENCY_LAYER=off` to compile without the shared files.

The Platform's default Cargo development profile keeps file and line numbers in backtraces. When you need full debug symbols, run `CARGO_PROFILE_DEV_DEBUG=2 ./bilibi cargo build -p bilibi-web`. The hosted Walkthroughs workflow keeps the approved `CARGO_PROFILE_DEV_DEBUG=0` exception until there are comparable measurements across its shards.

Run the Platform checks from the clone's root. They include the small tests of money and permission rules, the only unit tests Bilibi has.

```sh
./bilibi check
```

Use the running app to check changes to pages, templates, and live behavior. Follow the [runtime evidence checklist](docs/runtime-parity.md) and see [when CI runs the locked release build](docs/versions.md#tested-sets).

### File length

CI warns about a Rust file over 800 lines that is new or got longer in your pull request. It fails only when the pull request body gives no reason for a listed file.

- Under `## File length` in the pull request body, add one line per listed file: `<path>: keep: <reason>` or `<path>: split: <what was split along which responsibility>`.
- Split by responsibility (one screen, one job), never by line count and never into `part1`/`part2`.
- Run `python3 scripts/file-length-ratchet.py` to see the list locally; it compares your branch with `origin/main`.
- Files under `fixtures/`, `examples/`, `migrations/` and `generated/` are skipped.
- CI runs it as `.github/workflows/file-length.yml`; editing the body re-runs it. The same script is copied unchanged into every Bilibi repository.

### Guard rails

The [contribution guard rails](CONTRIBUTING.md#guard-rails) describe the Clippy policy, the source rules and required PR explanations.

### Shared helpers

Base keeps one copy of the small helpers every module needs; [`apps/base/HELPERS.md`](apps/base/HELPERS.md) lists them.

- Use a listed helper instead of writing your own reader, error, blank-text, money or badge function.
- To add one, give a public Base function a one-line purpose and a `Shared helper:` example line in its doc comment, then run `python3 scripts/shared-helpers.py` to rebuild the list. CI fails when the list is out of date.
- CI warns when a pull request adds a function with a listed helper's name. It never fails; to keep the copy, add `<path>: keep: <reason>` under `## Shared helpers` in the pull request body.

## Limits

- Bilibi creates its own schema; it does not adopt an existing database.
- A server on release 0.2.0 with sign-in accounts cannot be updated to the current `main`. It has to [stay on 0.2.0](docs/upgrade-notes/v0.3.0.cutover.md#before-the-first-start).
- The catalogue lists release 0.1.0 of Finance, Factory and Supply Chain. Those releases go with Bilibi 0.1, not with `main`.
- Finance: an accountant has not reviewed the Malaysian starter chart and tax treatments. Full conversion of existing books and full statutory statements are not built.
- People payroll does not calculate PCB, the Malaysian monthly income tax deduction.

## Read next for AI agents

- [`AGENTS.md`](AGENTS.md): how agents build and change this repository.
- [`DESIGN.md`](DESIGN.md): the UI design rules.
- [AI plans for personal and shared apps](docs/guides/ai-plans.md): which Anthropic, OpenAI and Google plans may run a personal AI bot and which may serve several staff.
- [Get started guides](docs/guides/get-started/README.md): install, the first day and AI Connect, for a person adopting Bilibi.
- [Onboarding guides](docs/guides/onboard/README.md): connect an AI bot, then set up a company for selling and invoicing.
- [`docs/architecture/`](docs/architecture/README.md): layers, modules, data, audit, security, and the decision records.
- [`docs/versions.md`](docs/versions.md): versions and release tags, the software catalogue, and how the running program shows what it is made of.

## License

MIT. See [LICENSE](LICENSE).
