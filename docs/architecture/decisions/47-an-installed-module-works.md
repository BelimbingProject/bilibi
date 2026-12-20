# ADR 47: An installed module works; a person can switch parts off, and nothing blocked stays silent

**Document Type:** Architecture Decision Record
**Status:** Accepted; implemented
**Agents:** claude/sonnet-5-5-high (author)
**Scope:** The default state of scheduled jobs, tenant consent for automatic work and system principal permissions, and what a screen says when automatic work is blocked
**Last Updated:** 2026-12-20

## Context

An installed module's automatic work needed three separate switches before it ran, and none of them announced itself. Each cron job started unreviewed until an operator enabled it, and needed a new review after an update changed it. Each organisation had to grant consent for cron jobs. Each system principal permission was granted one row at a time; one integration job needed 27. On a staging installation, 31 of 32 jobs had never run.

The owner rejected this: "Installing a module shouldn't let it act on an organisation's records until an administrator says yes" is the wrong rule. It is the kind of gotcha an adopter must not meet. An adopter who installs a module expects it to work. A module that does not work, and does not say so, brings frustration, not joy.

## Decision

**Installing a module is the approval.**

1. **Jobs run as installed**, also after an update changes them. A person's disable or pause stops one, and that choice survives updates.
2. **Organisation consent is on by default** for cron jobs and event subscriptions. A person can withdraw it, and give it back.
3. **A system principal holds what it declares**, including keys offered to it and optional keys of a mounted module, in every live tenant, without a stored grant. A saved deny wins, and removing one takes what granting the key takes. A platform key still works only in the operator tenant.
4. **Nothing blocked stays silent.** Where a job or action is blocked (disabled, paused, denied, withdrawn, or missing setup it needs), the Cron jobs, Schedule and Automation access screens say so in plain words with the way to fix it, and a run that failed shows its reason.
5. **The bound stays at boot.** A principal can hold only what a module declares for it: no portal key, no key a module offers that it does not own, and no optional key of a module that is a dependency or is unnamed.

**For a new module:** do not add an off-by-default switch, an enable step or a first-run approval for the module's own automatic work. If an action is a real security, money or data-loss risk, gate that action where a person takes it, and say on screen what is waiting.

## What stays a decision

A step stays only for a real decision: spending money, sending or writing outside Bilibi, deleting for good, or another party's data. Setting up the recipient, account, schedule or keep period is that decision, so no second switch follows it.

- A job that deletes records for good on a keep period contributes a `bilibi_schedule::Decision` (`base/schedule.decisions`). It waits, says so on the Schedule board, and starts once a person presses Enable or saves every keep period it names. A default is not a decision. A job that visits tenants itself asks `Schedule::decided` for each one.
- Today these wait: AI interaction records, AI chat messages, events, integration message history, job history, finished background jobs, performance history and access decision logs.
- Removing what nobody can use any more runs as installed: expired sessions and sign-in history past its fixed 90 days, expired sign-in codes, abandoned uploads and previews, expired export files, public abuse counts and delivered workflow events.
- Sending or writing outside Bilibi needs no switch of its own, because it cannot start before a person set up the recipient, account or subscription it uses.

## What still needs a person

This record is about automatic work only. People's roles and permissions, AI connections, 2FA, portal access, approving a watcher, naming the companies a principal may file documents under, and the settings and credentials a job needs are unchanged.

## Upgrades

Saved choices stay. A job an operator had enabled stays enabled, so a waiting job that ran before keeps running. A saved deny stays a deny. A grant that an administrator had withdrawn (the row was removed) is saved again as a deny, from the audit trail, so it does not turn back on. Disabled and paused jobs stay disabled and paused. Everything with no saved choice is on, apart from the jobs that wait for a decision.

## Rejected alternatives

- **Keep the switches and announce them.** A clearer screen still leaves the module not working until someone finds it.
- **One "enable this module" button.** It is the same switch with one click fewer, and tenants created later miss it.
- **Grant rows at install or tenant provisioning.** Rows written outside an audited write, and tenants created afterwards would be missed. The default is decided at read time and needs no rows.
- **Default on for some principals only (the earlier `StandingGrant`).** Each module had to remember to declare it, and those that did not were silent.
- **Run the deleting jobs on their default periods.** An upgrade would delete, on the first night, records that a site kept only because nobody had enabled the job.

## Consequences

- Installing or updating a module can start work that acts on records without a further click. The boot bounds, the audit trail and the deny rules are the controls.
- `StandingGrant`, `standing` on optional capabilities and the schedule definition review are removed.
- An operator who updates a module no longer gets a prompt to review a changed job.

## Revisit when

- A module's automatic work can move money, send outside the organisation or delete records with no person's setup in the flow.
- Modules from publishers the owner does not trust can be installed.
