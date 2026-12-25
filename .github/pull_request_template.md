Agents:

<!-- Identify agents using the self-reporting format in docs/architecture/decisions/README.md#header-rule. -->

## Browser proof

<!-- For changed pages, list the pages and the desktop and phone review, screenshots and console/page errors. If there is no visible change, write "no visible change: <reason>". -->

## Breaking

<!--
Write `Breaking: no` unless this change can break an official Domain or Extension. `Breaking: yes`
bumps the version, needs Upgrade notes and a `Bilibi-Companion:` line for every official entry
(docs/versions.md#platform-changes-and-companion-prs). The Upgrade notes check reads this line.
-->

Breaking: <!-- yes or no -->

## Upgrade notes for agents

<!--
Say what changed that a Domain or Extension owner must update, and the exact steps for their agent.
Write None when this change does not affect Domains or Extensions.
Delete this comment and leave the note below.
-->

## File length

<!--
Only when CI lists a Rust file over 800 lines that is new or grew: one line per file,
`<path>: keep: <reason>` or `<path>: split: <what was split along which responsibility>`.
Otherwise delete this section.
-->

## Interface copy

<!--
Only when the Interface copy check warns about likely AI-speak in text you added: one line per warning,
`<path>:<line>: keep: <reason it is the shortest true sentence>` or `<path>:<line>: fix: <what changed>`.
It warns, never fails. Otherwise delete this section.
-->

## Platform reuse

<!--
Only when CI flags code that looks like what a Base module already does (apps/base/CAPABILITIES.md):
one line per flagged rule, `<id>: uses <base module> (how)` or `<id>: no fit: <why the module does not fit>`.
Otherwise delete this section.
-->

## Shared helpers

<!--
Only when CI warns that a new function has a shared helper's name (apps/base/HELPERS.md):
one line per function, `<path>: keep: <reason>`. Otherwise delete this section.
-->

## Exceptions

<!--
Only when the Guard rails check lists a new escape hatch (`#[allow]`, `#[expect]`, `Pending::Temporary`, `Pending::HumanOnly`,
`begin_view_state(`, an `Independent` or `Background` unit, a `Notifications` service lookup, `Html::raw(`, `|safe`, a `company-day:` comment): one line per file and hatch,
`<path>: <hatch>: <why no other way works>`, with `<hatch>` as `allow`, `expect`, `Pending::Temporary`, `Pending::HumanOnly`,
`begin_view_state`, `Independent`, `Background`, `Notifications`, `Html::raw`, `safe` or `company-day`. Otherwise delete this section.
-->
