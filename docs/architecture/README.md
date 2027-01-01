# Architecture

**Document Type:** Architecture overview
**Status:** Active
**Scope:** Layers, modules, composition, data, audit and security of Bilibi. The UI rules are in [`DESIGN.md`](../../DESIGN.md).
**Last Updated:** 2026-11-23

Bilibi is a business application platform written in Rust: a set of small modules that plug into one web host, each owning its own data, pages and rules.

## What is Bilibi?

Bilibi takes its business meaning from one ancestor:

- **Belimbing** (Laravel) gives the business meaning: what a company, a person or an address *is*.

Here is the whole idea in one example. Say you open the Create Address page:

1. The web host receives the request. It has no list of pages of its own.
2. The Address module registered that page when the program started, so the host knows who owns it.
3. The host checks you are allowed in, then hands the request to the Address module.
4. The Address module renders the page and, when you press Create, saves the address through its own code. The audit trail records the change in the same database transaction.

Notice what is **not** there:

- The host doesn't know what an address is.
- No other module touches the address tables.
- Nobody edited a central list to add the page.

That is the architecture in miniature: **modules own everything about their subject, and they plug themselves in.** The rest of this page explains each part.

You may already have questions: how do modules find each other, what stops one from reaching into another's data, how are tenants kept apart? Don't worry, we cover each of these below.

### How to read this page

- **Status marks:** *built* means the code exists and was checked. *planned* means it is not built yet.
- **Authority:** where this page and the code differ, **the code wins.** Fix this page.
- **Approval:** [ADR 15](decisions/15-shared-approval-cases-in-workflow.md) records shared approval cases within Workflow; business owners retain execution.
- **Decisions:** each architectural decision has its own record in [`decisions/`](decisions/README.md). Start with [01 Agent-first operations](decisions/01-agent-first-operations.md).
- **Agents** also read [`AGENTS.md`](../../AGENTS.md).

## Layers

Bilibi's code sits in four layers inside one Cargo workspace, plus the web host that runs them and the installer beside it. **Dependencies point downward only,** toward the foundation: a layer may use the layers listed before it in this table, never the ones after it.

| Layer | Path | Role | Mounted from |
| --- | --- | --- | --- |
| Base | `apps/base/<module>` | Infrastructure and cross-cutting mechanisms | this repository |
| Core | `apps/core/<module>` | Shared enterprise records; an application links the ones it uses | this repository |
| Domains | `apps/domains/<name>/<module>` | Optional business capabilities | one repository per Domain |
| Extensions | `apps/extensions/<name>/<module>` | Operator-chosen adaptations | one repository per Extension |
| Web | `apps/web` | Executable host: routes, sockets, seed command | this repository |
| Installer | `apps/installer` | Separate service that puts releases into service and takes them back (`apps/installer/README.md`) | this repository |

Think of it as a building. Base is the plumbing and wiring. Core is the shared rooms, such as companies, people and addresses; each application gets the rooms its wings use. Domains are optional wings, such as Finance or Factory. Extensions are fittings one customer chose, such as a connector to their old system.

A few rules follow from that order:

- The order is fixed: Base, Core, Domains, Extensions.
- Base never depends on Core.
- An application links only the Core modules that the host and its mounted Domains and Extensions declare as Cargo dependencies, closed over what those need; the Platform alone links all of them ([ADR 25](decisions/25-core-modules-on-demand.md)). *built*: `python3 scripts/discover-modules.py --explain`.
- Domains and Extensions are empty in this repository. Each one is mounted from its own repository. *built*: mounting, pinning and CI (`apps/domains/AGENTS.md`).
- The composition crates `apps/base`, `apps/core`, `apps/domains` and `apps/extensions` hold no business code. They are generated linkage only.

## Deep modules

A **module** is one Cargo crate with one **facade** (the single public front door other code calls). Callers use the facade and never see the module's tables, queries or files.

We call these "deep" modules: a small public surface hiding a lot of work behind it.

- **Facade:** the crate root exports one service and its public types. Everything else is private.
- **Ownership:** a module owns its migrations, SQL, templates, routes, README and registered contributions.
- **Identity:** each module has a stable ID: `base/<m>`, `core/<m>` or `<name>/<m>`, where `<name>` is the Domain or Extension. Other modules and stored data refer to it by that ID.
- **Contract:** each module's README is its contract. Don't copy it anywhere else; point to it.

> [!NOTE]
> The one-facade rule is in force, but several older crates still export extra `pub mod`s. They are narrowed as they are touched.

## How modules plug in

**Modules register themselves.** The host keeps no list of modules, routes, menus or migrations. *built*

When the program starts, every module hands in a description of itself and the things it adds to the system. Boot checks the whole set before anything runs:

| Piece | Where | What it does |
| --- | --- | --- |
| `Module` descriptor | `apps/base/module_registry` | The module's ID, layer, dependencies, migrations and service factories, submitted with `inventory` |
| `Contribution` | same | Typed, validated entries for a consumer: routes, embeds, downloads, seeds, menu, settings, vocabulary, grid tables, ports, agent operations |
| Boot validation | `Services::install` | Rejects missing, duplicate, upward and cyclic dependencies, duplicate migrations, unknown consumers and wrong payload types |
| Discovery script | `scripts/discover-modules.py` | Generates the four composition manifests before Cargo resolves. `--check` runs in CI |
| Mount check | `bilibi.container.toml` | Declares the mounted container; the [composition contract](../../apps/base/module_registry/README.md) defines required declarations and validation |

Two more things keep this safe:

- A service factory can resolve only its own module and the modules it declared as direct dependencies.
- Every contribution carries its module, file and line, so an error points straight at its owner.

See also: `apps/base/module_registry/README.md`.

## Which module may use which?

Here are the dependency rules in one table:

| Edge | Rule |
| --- | --- |
| Base to Core | never |
| Domain to Base or Core | allowed, declared |
| Domain to Domain | never. Cross-domain flows use Base events |
| Domain to Extension | never |
| Within one Domain | minimal, declared, acyclic |
| Optional call into an unmounted module | `base/ports` |
| Extension | adapts through public contracts. It must not make a module fail when absent |

You might be wondering: if Finance may never depend on Supply Chain, how does Finance learn that goods arrived? Bilibi gives two ways for one Domain or Extension to use another without depending on it:

- **Events, for "tell me later".** Supply Chain records "goods were received". Finance reacts after Supply Chain commits, in its own transaction, and keeps its own copy. *built*: `apps/base/events/README.md`.
- **Ports, for "answer me now".** Finance asks a named question, such as "what is on this order line?", inside its own transaction. If Supply Chain isn't mounted, Finance gets `Unavailable` and carries on. *built*: `apps/base/ports/README.md`. Boot refuses a port named outside its module.

## Domain and Extension repositories

Each Domain and each Extension lives in its own repository, with one or more modules inside.

- A Domain is its own repository, `BelimbingProject/bilibi-dom-<id>`, cloned to `apps/domains/<name>`. Extensions use `bilibi-ext-<id>` under `apps/extensions`.
- It is a nested checkout: not a submodule and not a symlink.
- The repository root has `bilibi.container.toml` and one folder per module. Each module is a crate named `bilibi-<name>-<module>`.
- An application saves its recipe and composition when you check or build it in the outer repository. Create it from a trial with `./bilibi new <name>`; see [application workspaces](../application-workspaces.md). Platform discovery still supplies `--pin` and `--restore` to application tooling and component CI.
- Domain CI is `docs/domain-ci/ci.yml` and `scripts/domain-ci.sh`.

> [!TIP]
> Domain code uses general terms (material, resource, operation, role). Industry names, such as "tape" or "roll", are configuration data, never code.

## Installed modules

*built.* Each has a README.

| Layer | Modules |
| --- | --- |
| Base | See the generated [Base capability map](../../apps/base/CAPABILITIES.md) for modules and their contracts |
| Core | `activity`, `address`, `affiliation`, `agent`, `company`, `consent`, `currency`, `document`, `geonames`, `knowledge`, `party`, `person`, `portal`, `product`, `team`, `tenant`, `user`, `work_calendar` |

- `base/security` is a compatibility facade over Session, Tenancy and Authz.
- Not ported: a plugin system, a Laravel compatibility layer, adoption of a Belimbing database.

## The web host

**The host is generic; modules plug into it.** It knows how to serve pages, not what any page is about. [ADR 34](decisions/34-two-sites-listener-boundary.md) divides them between staff and public routers on separate listeners; the socket is the boundary and each router checks its own configured host.

- **Stack:** Axum on Tokio, Askama templates and a native WebSocket adapter. There is no single-page-app framework and no client-side model.
- **Pages are contributions.** A module registers a `Route` that names a `PageService`. The host checks access, then the owner renders. *built*
- **Access kinds:** SignedIn, Capability, AnyOf (one of several capabilities), Operator, OperatorCapability, Owner and StepUp pages are installed only on the staff listener. Portal pages join the public listener under their customer scope. Nothing on the staff site is anonymous.
- **Downloads** are `DOWNLOADS` contributions: GET only, never public.
- **The public site** belongs to `base/public` (`apps/base/public/README.md`): anonymous `PUBLIC_PAGES` and token `PUBLIC_LINKS` (tracking pixel, click redirect, one-click unsubscribe, calendar feed), each with a required sender budget under the listener's own, and the sealed `PublicScope` their owners receive.
- **Live pages:** the server renders HTML and the browser patches it by element id. Every intent is queued and acknowledged by request ID. Contract: `docs/live-pages.md`.
- **Agent edge:** `/api/v1`, `/mcp` and device-code OAuth. Both resolve to the `base/agent_api` registry.

See also: `apps/web/README.md`.

## How data is kept

These are the rules every module follows for its data:

- **Fresh schema.** Bilibi creates its own PostgreSQL 18 schema. It does not adopt a Belimbing database.
- **Migrations** are embedded SQL in the owning module, with the ID `<layer>-<module>-NNN-<slug>`. They run only on an explicit command, never by themselves at start-up.
- **Tenant first.** Every statement binds its data and carries its tenant predicate.
- **Soft delete** is an explicit query policy, decided by each owner.
- **UTC storage.** Times are stored in UTC; `base/datetime` owns how they are shown: timezone, clock mode and periods.
- **No unbounded reads.** Page through the rows, or ask PostgreSQL for the total.
- **Shared services:** private files go through `base/media`, jobs through `base/queue`, live connections that stay open through `base/residents`, and outbound HTTP through `base/integration`.
- **Settings over constants.** A value an operator may change is a setting with an editor. Secrets are encrypted and masked by default. An explicitly authorized, password-confirmed and audited reveal can show one (`apps/base/settings_editor/src/reveal.rs`).

## Tenants, companies and who you are

A **tenant** is the outer wall: one customer's data, kept apart from every other. A **company** is a room inside it: one organisation within that customer.

- Exactly one tenant is the platform operator, and that is recorded in a table. IDs carry no meaning, and `grant_all` is not proof of being the operator.
- **`Scope` is the sealed proof of one unit of work:** tenant, actor and optional impersonator. It has no public constructor and no `Deserialize`, so it can't be faked.
- Modules take a `Scope`, never a raw tenant or actor ID.
- **The party model:** a staff account may name a Person within its tenant. The account carries workplace access ([ADR 19](decisions/19-company-work-access-and-page-scope.md)). Every session check re-proves that identity and desk. Customer portal affiliations remain separate business identity.
- Archiving a company makes it read-only: the people with desks there can still read its records, reports and books, and every write into it is refused as archived. It takes no new desk. Customer portal company identity retains its archival checks. There is no restore.

## How a write is saved and audited

*built.* **Every business write takes the same path:**

1. A module opens a transaction on `MutationBoundary`.
2. It writes, and returns each affected record as a `Change`.
3. Audit captures the change inside the same PostgreSQL transaction.
4. After commit, registered callbacks run (notifications, caches).

Notice step 3: the audit row and the business row are saved together, or not at all.

> [!WARNING]
> A refused audit row fails the business commit. There is no best-effort mode.

- Evidence tables (`base_audit_mutations`, `base_audit_actions`) are append-only. PostgreSQL refuses UPDATE, DELETE and TRUNCATE on them.
- Secrets are redacted by field name. Audit rows outlive actors and records, so they have no foreign keys.
- Impersonation records both the actor and the operator.

See also: `apps/base/database/README.md` and `apps/base/audit/README.md`.

## Security model

| Concern | Rule |
| --- | --- |
| Authentication | Server-held random sessions, Argon2id passwords, 24 h absolute expiry, idle expiry from settings |
| Session cookie | `HttpOnly`, `SameSite=Lax`, `Secure` on HTTPS |
| CSRF | Non-GET requests need the configured Origin. An authenticated scope also needs `X-CSRF-Token`. The token rotates on impersonation |
| Authorization | Declared capability vocabulary. Unknown key denies. Direct deny beats every grant. Platform capabilities need operator proof |
| Decisions | The tenant-scoped decision log gets one row per identical decision in a page load or a live page's redraw, and one per check everywhere else ([Authz](../../apps/base/authz/README.md#one-page-load-asks-once)) |
| Field masking | Operator-set restrictions mask fields before rendering, in audit values and JSON projections |
| Re-check | Access is read afresh, except that one page load, or one redraw of a live page, asks each access question once ([Authz](../../apps/base/authz/README.md#one-page-load-asks-once)). The owner re-authorizes inside its transaction |
| Headers | Strict CSP: same-origin scripts and styles only, no inline script; staff pages may also show a just-chosen file from a `blob:` address |
| Files | Private disks, content-type checks, signed streams, `nosniff` |
| Agents | Machine access goes through `agent_api` with the same `Scope` rules. System scopes cannot enter |

### Known gaps

*planned.* These are not covered yet:

- **Sign-in throttling:** sign-in has no attempt throttle yet.
- **Database encryption:** PostgreSQL connections use `NoTls`.
- **Broadcasts:** they are process-local, so they don't reach other server processes.

## How we check quality

**Behaviour is checked by running the app.** The gates are the compiler, Clippy, module discovery, the walkthroughs, and small tests of pure money and permission rules. There are no other unit tests.

The commands are in `AGENTS.md`. Evidence from the running app goes in `docs/runtime-parity.md`.

## Where to go next

- **The UI rules:** [`DESIGN.md`](../../DESIGN.md).
- **Why things are the way they are:** the decision records in [`decisions/`](decisions/README.md).
- **Linking Domains and Extensions:** `apps/base/events/README.md` and `apps/base/ports/README.md`.
- **Writing a module:** `apps/base/module_registry/README.md`, then any module README as an example.
- **Running it on a server:** [`server-install.md`](../server-install.md), the instance layout, services and release switch.
