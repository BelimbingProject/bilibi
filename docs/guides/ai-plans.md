# AI plans for personal and shared apps

A personal plan, or a Team, Business, Enterprise or Workspace seat, serves only its holder, so it runs only that person's personal AI bot; only an organisation's API, cloud or vendor team-agent account may serve several staff.

This guide summarises what Anthropic, OpenAI and Google say in their published terms so you can choose a plan for a personal AI bot or for an AI bot that other staff address. It describes only what Bilibi does today and is information, not legal advice.

## What Bilibi can see, and who is responsible

Bilibi cannot see which provider account or plan backs an AI bot, and each tenant answers for complying with its provider's terms.

- **What Bilibi does today:** Every AI connection in Bilibi today is personal, set up in **My settings → AI Connect** (`/settings/ai-connections`) through OAuth; each connection acts with its owner's permissions, including after they sign out of the browser, until it is switched off or ended ([ADR 43](../architecture/decisions/43-ai-connections-stay-independent-of-browser-sessions.md)). Bilibi has no shared AI bot yet, so an AI bot that other staff address must not be connected through one person's AI Connect, because it would act with that person's Bilibi access and Audit would record their work as that person's.
- **What Bilibi cannot see:** Bilibi sees only the app's name, its transport client identity and an unchecked self-report, never the paying provider account or subscription tier.
- **Your responsibility:** The tenant answers for its provider's terms. This guide is information, not legal advice; provider terms change, so check the linked pages directly before relying on them.
- **Vendor team agents:** None of the linked pages states whether a vendor's team-agent feature may serve staff who do not hold a seat on that vendor's plan; an organisation API or cloud account is the clear option when serving staff broadly.

## Identify AI replies

AI replies must not be presented as a person's.

- Provider usage policies forbid misleading people into thinking an AI is a human; for example, Anthropic's [Usage Policy](https://www.anthropic.com/legal/aup) (effective 2026-11-12) bars systems that "convince people they are interacting with a human when they are not."

## Anthropic

Anthropic restricts personal plans and Team seats to one named individual; serving other staff requires an organisation API account or an organisation-billed team agent such as Claude Tag.

Last checked: 2026-12-07.

| Plan or account | Who it may serve | Clause | Source | Page date |
| --- | --- | --- | --- | --- |
| Personal plans (Free, Pro, Max, Ultra) | Holder's personal AI bot only | "You may not share your Account login information, Anthropic API key, or Account credentials with anyone else. You also may not make your Account available to anyone else." | [Consumer Terms §2](https://www.anthropic.com/legal/consumer-terms) | Effective 2025-10-08 |
| Personal plans through third-party apps | Holder's personal AI bot only | Anthropic does not permit third-party developers "to route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users." | [Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance) | Undated |
| Team seats | Holder's personal AI bot only | "Each seat on a Team plan is assigned to one named individual, and only that person may use it." | [Team plan seats](https://support.claude.com/en/articles/12004354-purchase-and-manage-seats-on-team-plans) | 2026-10-16 |
| Organisation API account | Several staff in the organisation | Permission to use the Services "to power products and services Customer makes available to its own customers and end users". | [Commercial Terms A.1](https://www.anthropic.com/legal/commercial-terms) | Effective 2025-06-17 |
| Organisation team agent (Claude Tag, Team and Enterprise) | Staff in admin-configured channels | "Claude acts under your organization's identity, using the tools and access an admin set up for that channel, and the work is billed to your organization rather than to you." | [Claude Tag](https://support.claude.com/en/articles/15594475-what-is-claude-tag) | 2026-09-24 |

The Team plan seats page also notes that "Users can't route their work through another user's account to use that user's remaining usage." Commercial Terms D.5 states that "Customer is responsible for all activity under its account."

## OpenAI

OpenAI restricts personal plans and Business or Enterprise seats to a single user; serving other staff requires an organisation API account or a workspace agent on Business or Enterprise.

Last checked: 2026-12-07.

| Plan or account | Who it may serve | Clause | Source | Page date |
| --- | --- | --- | --- | --- |
| Personal plans (Free, Go, Plus, Pro) | Holder's personal AI bot only | "You may not share your account credentials or make your account available to anyone else" | [Terms of Use](https://openai.com/policies/terms-of-use/) | Effective 2026-01-01 |
| Sign in with ChatGPT (personal subscription) | Holder's personal AI bot only | "Another user’s activity must not trigger requests to the authenticated user’s account." | [Sign in with ChatGPT Terms §3.1](https://openai.com/policies/sign-in-with-chatgpt-terms/) | Effective 2026-11-04 |
| Business and Enterprise seats | Holder's personal AI bot only | "Customer will not share Account access credentials or individual login credentials between multiple users." | [Services Agreement §3.1](https://openai.com/policies/services-agreement/) | Effective 2026-01-01 |
| Organisation API account | Several staff in the organisation | "This includes the right to use OpenAI’s API to integrate the Services into Customer Applications and to make Customer Applications available to End Users." | [Services Agreement §2.2](https://openai.com/policies/services-agreement/) | Effective 2026-01-01 |
| Organisation team agent (Workspace agents, Business and Enterprise) | Teammates or workspace with permission | "You can create an agent, test it before publishing, choose its model and reasoning effort, connect it to apps and tools, share it with teammates or your workspace, use it in Slack, run it on a schedule, or trigger it through an API." | [Workspace agents](https://help.openai.com/en/articles/20001143-chatgpt-workspace-agents-for-enterprise-and-business) | Updated ~2026-12-02 (shown as "5 days ago") |

In the OpenAI Services Agreement, §3.2 adds that "End User Accounts may only be provisioned to, registered for, and used by, a single End User", and the definitions note that "End Users may include Customer’s and its Affiliate’s employees".

## Google

Google restricts personal plans and Google Workspace seats to one person, defines personal plans as non-commercial, and requires a Gemini API (for business applications), Google Cloud (Vertex AI) or Gemini Enterprise organisation account to serve other users.

Last checked: 2026-12-07.

| Plan or account | Who it may serve | Clause | Source | Page date |
| --- | --- | --- | --- | --- |
| Personal plans (Google AI Pro, Google AI Ultra) | Holder's personal non-commercial use only | "An individual who uses Google services for personal, non-commercial purposes outside of their trade, business, craft, or profession." | [Google Terms of Service](https://policies.google.com/terms) | Effective 2026-07-30 |
| Personal Google AI plans eligibility | Personal Google Accounts only | "Only personal Google Accounts can sign up for Google AI plans." | [Google AI plans](https://one.google.com/about/google-ai-plans/) | Undated |
| Antigravity personal entitlements | Holder's personal AI bot only | Forbids "(c) sharing, pooling, or reselling individual entitlements across multiple users." | [Antigravity Terms](https://antigravity.google/terms/) | Undated |
| Google Workspace seats | Holder's personal AI bot only | "Multiple users can't share a single Google Workspace license" | [Google Workspace licensing](https://knowledge.workspace.google.com/admin/billing/how-licensing-works) | Updated 2026-12-03 |
| Organisation API account (Gemini API) | Users of a business application (API Clients) | "Use of Google AI Studio and Gemini API is for developers building with Google AI models for professional or business purposes, not for consumer use." (Developers may "make API Clients available to users" in an available region.) | [Gemini API Additional Terms](https://ai.google.dev/gemini-api/terms) | Effective 2026-03-23 |
| Organisation cloud account (Vertex AI / Google Cloud) | Several staff in the organisation | Customer "may use the Services, and integrate the GCP Services and Looker (original) Services into any Customer Application that has material value independent of the Services" | [Google Cloud Terms of Service](https://cloud.google.com/terms) | Last modified 2026-12-04 |
| Organisation team agent (Gemini Enterprise) | Other users in the organisation | "Share the chat agents that you've created and launched using Workflow Builder with other users within your organization." | [Gemini Enterprise: Share a chat agent](https://docs.cloud.google.com/gemini/enterprise/docs/workflow-builder/share-chat-agent) | Updated 2026-12-03 |

Notes on Google plans:

- **Non-commercial definition:** Google defines consumer/personal plans as "for personal, non-commercial purposes outside of their trade, business, craft, or profession", making personal Google AI plans a poor fit for company work even for one person's own AI bot.
- **Gemini CLI deprecation:** Starting June 18, 2026, Gemini Code Assist IDE extensions and Gemini CLI stopped serving requests for the Gemini Code Assist for individuals, Google AI Pro and Google AI Ultra tiers ([deprecation notice](https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals), updated 2026-12-05).
- **Unpaid Gemini API tier:** Do not send sensitive, confidential or personal information to the unpaid Gemini API tier ([Gemini API Additional Terms](https://ai.google.dev/gemini-api/terms)).
- **Google Cloud End Users:** The [Google Cloud Terms of Service](https://cloud.google.com/terms) define End Users to clarify that "End Users may include employees of Customer Affiliates and other authorized third parties."
