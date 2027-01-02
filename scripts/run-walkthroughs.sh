#!/usr/bin/env bash
# Runs the Platform's example walkthroughs (apps/**/examples) so they cannot rot
# unnoticed: CI compiles them (clippy --all-targets) and used to run none, so a
# refusal a walkthrough proves was never executed.
#
# Run it from the Platform root. DATABASE_URL names a PostgreSQL 18 role that
# may create databases: every walkthrough gets its own empty database, dropped
# afterwards, and its own private scratch folder. Nothing here is a secret or a
# product seed. It first builds every example it runs, so Cargo links them side
# by side, and removes them when the run ends. Each is a whole linked app, so a
# full run needs room for all of them at once (CARGO_PROFILE_DEV_DEBUG=0 makes
# them much smaller).
#
#   scripts/run-walkthroughs.sh               every walkthrough in WALKTHROUGHS
#   scripts/run-walkthroughs.sh visitor p6    only the named ones
#   scripts/run-walkthroughs.sh --check       only check that every example is listed
#   scripts/run-walkthroughs.sh --build [name…]  only build what the named (default, all)
#                                             walkthroughs need, without a database: CI builds
#                                             once and hands the build to every walkthrough job
#   scripts/run-walkthroughs.sh --unmount     remove any fixture container left mounted
#
# WALKTHROUGH_GROUP=base|privacy|core|web|mounted runs one group. CI instead runs the
# walkthroughs scripts/select-walkthroughs.py picks, spread over jobs by time,
# with `reports` in its own job (docs/runtime-parity.md).
# WALKTHROUGH_PARALLEL runs that many walkthroughs at once (default 1; CI uses
# 6), each with its own database, port and log, and each one's output is printed
# in one block when it ends. The mounted group always runs one at a time, after
# the others, because it changes the checkout.
#
# A walkthrough whose prepare is migrate, seed, fixture-seed or operator does not
# prepare its own database: the run prepares one template per style it uses
# (the same commands, once) and each walkthrough clones it with
# `CREATE DATABASE … TEMPLATE`. Every walkthrough still gets its own database,
# port, process and scratch folder. NO_TEMPLATE names the walkthroughs that must
# prepare their own database because they prove migrations, upgrades or
# restores, which a clone of a prepared database would skip.
# WALKTHROUGH_NO_TEMPLATES=1 turns the templates off for the whole run, so every
# walkthrough prepares its own database and the migrations run from scratch:
# the nightly run sets it (docs/runtime-parity.md, "Walkthroughs in CI").
# WALKTHROUGH_ZONE=Asia/Kuala_Lumpur runs everything as a site set up there: the
# process, its databases and the fixture's tenants are in that zone, as a real
# server's are, while a plain run has them all in UTC. It finds a date read from
# the UTC day only while the two dates differ (16:00 to 24:00 UTC for Kuala
# Lumpur), which is when the nightly run sets it.
# WALKTHROUGH_EXTRA holds extra WALKTHROUGHS lines, one per line, for a branch
# whose new walkthrough is not listed yet. WALKTHROUGH_ALLOW_MISSING=1 skips a
# listed example an older checkout does not have. The workflow sets both when
# it is started by hand against another branch with this copy of the script.
#
# A walkthrough passes when every step exits 0. One whose kind is `serve` ends
# by serving the app for a browser: it passes when it has finished its proofs
# and accepts connections, and is then stopped by its own process ID. Failing
# ones are all reported, then the script exits 1. KNOWN_FAILURES lists the
# walkthroughs that fail on main today; see the rule above that list.
#
# To add one: add a line to WALKTHROUGHS. An example that cannot run here goes
# in NOT_RUN with the reason. `--check` (and every run) fails while an example
# is in neither list, so a new example is classified in the change that adds it.
#
# Programs some walkthroughs call, found on PATH unless the variable is set:
#   WALKTHROUGH_CHROMIUM   a sandbox-capable Chromium or Chrome (PDF and privacy exports)
#   WALKTHROUGH_QPDF       qpdf (protected PDFs)
#   WALKTHROUGH_LANGUAGE_MODEL  the pinned fastText file (scripts/provision-language-model.py)
#   pdftotext, pdfinfo     poppler-utils (privacy exports and PDF text)
#   bwrap, prlimit         bubblewrap and util-linux (isolated PDF text)
#   node                   runs the tenant settings review-card probe
set -euo pipefail

# WALKTHROUGH_ROOT names the Platform checkout when this file is run from outside it.
root=${WALKTHROUGH_ROOT:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)}
cd "$root"

# group|name|module folder|example|prepare|environment|steps|kind
#
# prepare: what the fresh database holds before the first step.
#   none          nothing (the walkthrough migrates, or needs no database)
#   migrate       `bilibi-web migrate`
#   seed          migrate, then `seed-production` (the reference lists, and the Dev instance
#                 role: without it a grant change asks for a second factor nobody enrolled)
#   fixture-seed  migrate, the walkthrough fixture, then seed-production (its tenants get their pick-lists)
#   operator      migrate, the walkthrough fixture, and tenant 1 appointed platform operator
#   geonames      migrate, then `geonames-import` of apps/core/geonames/sample from a local server
#   seed-app      seed, and the app itself running at APP_ORIGIN beside the walkthrough
# environment: space-separated KEY=VALUE. `@/x` is a private folder made for this
#   walkthrough; @chromium, @qpdf and @port (a free local port) are filled in.
#   `-KEY` unsets a variable every walkthrough otherwise gets (APP_ORIGIN).
# steps: the argument lists of the processes to run in order on the one
#   database, separated by `;`. `-` is a run without arguments. `@/x` and @model as above.
# kind: `serve` for a walkthrough that ends by serving the app (see above).
#
# The `mounted` group runs the compositions that need a reference container
# from fixtures/containers mounted under apps/domains and the workspace rebuilt.
# It changes this checkout, so it refuses to start unless the checkout is
# unmounted and its composition files are unmodified, and it puts everything
# back when it ends, however it ends. Besides the argument lists, its steps hold:
#   @mount:NAME      copy fixtures/containers/NAME to apps/domains, check the copy
#                    is identical to its source, run discover-modules.py, check
#                    the composition names it, and rebuild the example (no
#                    --locked: the mounted crates join Cargo.lock). When the
#                    previous walkthrough left NAME mounted and this one starts
#                    by mounting it, the copy and discovery are skipped and only
#                    the example is rebuilt.
#   @unmount:NAME    remove that copy, discover again, check the composition no
#                    longer names it, and rebuild the example
#   @expect:TEXT     the previous step printed TEXT (the example names what it
#                    linked, so this proves the build holds the mounted module)
#   @absent:TEXT     the previous step did not print TEXT
WALKTHROUGHS=(
  'base|restore-policy|apps/installer|restore-policy-walkthrough|none|RESTORE_POLICY_ROOT=@/restore-policy|-'
  'base|restore-failure|apps/installer|restore-failure-walkthrough|none|RESTORE_FAILURE_ROOT=@/restore-failure|-'
  'base|legacy-recovery|apps/installer|legacy-recovery|none||-'
  'base|release-proof|apps/base/software|release-proof-walkthrough|none||-'
  'web|software-slow-work|apps/web|software-slow-work-walkthrough|seed|BILIBI_INSTANCE_DIR=@/proof BILIBI_SETTINGS_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef|-'
  'web|print-customisations|apps/web|print-customisations-walkthrough|migrate|BILIBI_DISPOSABLE_ARTIFACTS_DEMO=yes BILIBI_ARTIFACTS_DEMO_ROOT=@/artifacts BILIBI_PDF_CHROMIUM=@chromium|-'
  'base|print-contract|apps/base/templates|print-contract-walkthrough|none||-'
  'base|report-periods|apps/base/datetime|report-periods|none||-'
  'web|field-vocabulary|apps/web|field-vocabulary|none||-'
  'base|agent|apps/base/agent_api|agent-walkthrough|seed|BILIBI_AGENT_DEMO=disposable|-'
  'base|agent-write|apps/base/agent_api|write-walkthrough|seed|BILIBI_AGENT_DEMO=disposable|-'
  'base|artifacts|apps/base/artifacts|artifacts-walkthrough|migrate|BILIBI_DISPOSABLE_ARTIFACTS_DEMO=yes BILIBI_ARTIFACTS_DEMO_ROOT=@/artifacts|-;recover'
  'base|business-print|apps/base/artifacts|business-print-walkthrough|migrate|BILIBI_DISPOSABLE_ARTIFACTS_DEMO=yes BILIBI_ARTIFACTS_DEMO_ROOT=@/artifacts BILIBI_PDF_DEMO_OUT=@/out BILIBI_PDF_CHROMIUM=@chromium|-'
  'base|artifacts-html-pdf|apps/base/artifacts|html-pdf-walkthrough|migrate|BILIBI_DISPOSABLE_ARTIFACTS_DEMO=yes BILIBI_ARTIFACTS_DEMO_ROOT=@/artifacts BILIBI_PDF_DEMO_OUT=@/out BILIBI_PDF_CHROMIUM=@chromium|-'
  'base|artifacts-pdf|apps/base/artifacts|pdf-walkthrough|migrate|BILIBI_DISPOSABLE_ARTIFACTS_DEMO=yes BILIBI_ARTIFACTS_DEMO_ROOT=@/artifacts BILIBI_PDF_DEMO_OUT=@/out|fixtures;-'
  'base|artifacts-queued-pdf|apps/base/artifacts|queued-pdf-walkthrough|migrate|BILIBI_DISPOSABLE_ARTIFACTS_DEMO=yes BILIBI_ARTIFACTS_DEMO_ROOT=@/artifacts BILIBI_PDF_DEMO_OUT=@/out BILIBI_PDF_CHROMIUM=@chromium BILIBI_PDF_QPDF=@qpdf BILIBI_PDF_DEMO_PORT=@port|-'
  'base|artifacts-retention|apps/base/artifacts|artifacts-retention-walkthrough|migrate|BILIBI_DISPOSABLE_ARTIFACTS_DEMO=yes BILIBI_ARTIFACTS_DEMO_ROOT=@/artifacts|-;report'
  'base|authz-administration-parity|apps/base/authz_agent|administration-parity|migrate|BILIBI_DISPOSABLE_AUTHZ_PARITY=yes|-'
  'base|authz-role-permissions|apps/base/authz_agent|role-permissions-walkthrough|migrate|BILIBI_DISPOSABLE_ROLE_PERMISSIONS=yes|-'
  'base|audit-actions|apps/base/audit_views|actions-fixture|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|audit-agent-parity|apps/base/audit_views|agent-parity|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|audit-partition-retention|apps/base/audit_views|partition-retention|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|audit-bounded-evidence|apps/base/audit_views|bounded-evidence|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|audit-mutations|apps/base/audit_views|mutations-fixture|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|audit-exact-filters|apps/base/audit_views|exact-filters|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|audit-sensitive-fields|apps/base/audit_views|sensitive-fields|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|audit-history-kinds|apps/base/audit_views|history-kinds|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-|serve'
  'base|audit-page-history|apps/base/audit_views|page-history|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|audit-history-reading|apps/base/audit_views|history-reading|migrate|BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes|-'
  'base|bulk-custom-import|apps/base/bulk_data|custom-import-walkthrough|none|BILIBI_BULK_DATA_DEMO=disposable|-'
  'base|bulk-import|apps/base/bulk_data|import-walkthrough|none|BILIBI_BULK_DATA_DEMO=disposable|-'
  'base|bulk-universal-import|apps/base/bulk_data|universal-import-walkthrough|none|BILIBI_BULK_DATA_DEMO=disposable|-'
  'base|bulk-export|apps/base/bulk_data|export-walkthrough|none|BILIBI_BULK_DATA_DEMO=disposable|-'
  'base|bulk-update|apps/base/bulk_data|update-walkthrough|none|BILIBI_BULK_DATA_DEMO=disposable|-'
  'base|bulk-mapping-upgrade|apps/base/bulk_data|mapping-upgrade-walkthrough|none|BILIBI_BULK_DATA_DEMO=disposable|-'
  'base|bulk-deskless-adr19|apps/base/bulk_data|deskless-adr19-walkthrough|none|BILIBI_BULK_DATA_DEMO=disposable|-'
  'base|custom-fields-structured|apps/base/custom_fields|structured-fields-walkthrough|migrate|BILIBI_CUSTOM_FIELDS_DEMO=disposable BILIBI_CUSTOM_FIELDS_ROOT=@/artifacts|-'
  'base|setup-packs|apps/base/setup_packs|setup-packs-walkthrough|none|BILIBI_SETUP_PACKS_DEMO=disposable|-'
  'base|database-pool|apps/base/database|pool-walkthrough|none||-'
  'base|ai|apps/base/ai|ai-walkthrough|migrate|BILIBI_DISPOSABLE_AI_DEMO=yes|-'
  'base|integration|apps/base/integration|integration-walkthrough|migrate|BILIBI_DISPOSABLE_INTEGRATION_DEMO=yes|-'
  'base|integration-connector-destinations|apps/base/integration|connector-destinations-walkthrough|migrate|BILIBI_DISPOSABLE_INTEGRATION_DEMO=yes|-'
  'base|language-detection|apps/base/language_detection|language-detection-walkthrough|none|BILIBI_DISPOSABLE_LANGUAGE_WALKTHROUGH=yes|@model'
  'base|mail-inbound|apps/base/mail|inbound-walkthrough|none||@/parsed'
  'base|mail|apps/base/mail|mail-walkthrough|none||@/wire.eml'
  'base|templated-wording|apps/web|wording-walkthrough|migrate|BILIBI_WORDING_DEMO=disposable BILIBI_WORDING_PREVIEW=@/preview BILIBI_MAIL_DIR=@/mailbox -MAIL_HOST|-'
  'base|monitor|apps/base/monitor|monitor-walkthrough|migrate|BILIBI_DISPOSABLE_MONITOR_DEMO=yes BILIBI_MAIL_DIR=@/mailbox BILIBI_INSTANCE_DIR=@/instance -MAIL_HOST|-'
  'base|mail-unset-relay|apps/base/mail|unset-relay-walkthrough|migrate|BILIBI_DISPOSABLE_MAIL_DEMO=yes|-'
  'base|media|apps/base/media|media-walkthrough|migrate|BILIBI_DISPOSABLE_MEDIA_DEMO=yes BILIBI_MEDIA_DEMO_ROOT=@/media|-'
  'base|media-attachments|apps/base/media|attachments-walkthrough|migrate|BILIBI_DISPOSABLE_MEDIA_DEMO=yes BILIBI_MEDIA_DEMO_ROOT=@/media|-'
  'base|media-playback|apps/base/media|playback-walkthrough|migrate|BILIBI_DISPOSABLE_MEDIA_DEMO=yes BILIBI_MEDIA_DEMO_ROOT=@/media|-'
  # No-scanner first: its exact quarantine counts assume no earlier assets on the database.
  'base|media-scan|apps/base/media|scan-walkthrough|migrate|BILIBI_DISPOSABLE_MEDIA_DEMO=yes BILIBI_MEDIA_DEMO_ROOT=@/media|no-scanner;-;pdf-text'
  'base|media-image-upload|apps/base/media|image-upload-walkthrough|seed|BILIBI_DISPOSABLE_MEDIA_DEMO=yes BILIBI_MEDIA_DEMO_ROOT=@/media|-'
  'base|media-contract-uploads|apps/base/media|contract-uploads-walkthrough|seed|BILIBI_DISPOSABLE_MEDIA_DEMO=yes BILIBI_MEDIA_DEMO_ROOT=@/media|-'
  'base|media-reconcile|apps/base/media|reconcile-walkthrough|migrate|BILIBI_DISPOSABLE_MEDIA_DEMO=yes BILIBI_MEDIA_DEMO_ROOT=@/media|-'
  'base|perf|apps/base/perf|perf-walkthrough|migrate|BILIBI_DISPOSABLE_PERF_DEMO=yes|-;inspect'
  'base|ports-tax-codes|apps/base/ports|tax-codes-walkthrough|migrate||-'
  'base|queue|apps/base/queue|queue-walkthrough|migrate|BILIBI_DISPOSABLE_QUEUE_DEMO=yes|-;inspect'
  'base|queue-execution|apps/base/queue|execution-walkthrough|none|BILIBI_DISPOSABLE_QUEUE_DEMO=yes|prepare;shutdown-log;heartbeat-proof;next-proof;inspect'
  'base|queue-retention|apps/base/queue|queue-retention-walkthrough|none|BILIBI_DISPOSABLE_QUEUE_DEMO=yes|-'
  'base|queue-throughput|apps/base/queue|throughput-walkthrough|none|BILIBI_DISPOSABLE_QUEUE_DEMO=yes|-'
  'base|search-checked-kinds|apps/base/search|checked-kinds-walkthrough|none|BILIBI_CHECKED_SEARCH=disposable|-'
  'base|residents|apps/base/residents|residents-walkthrough|none|BILIBI_DISPOSABLE_RESIDENTS_DEMO=yes|-'
  'base|telemetry|apps/base/telemetry|telemetry-walkthrough|none|BILIBI_DISPOSABLE_TELEMETRY_DEMO=yes BILIBI_SETTINGS_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef|-'
  'base|schedule|apps/base/schedule|schedule-walkthrough|seed|BILIBI_DISPOSABLE_SCHEDULE_DEMO=yes|dst;timing;disable;prepare;coalesce;race 2026-06-03T10:00:00Z;overlap;execute 2026-06-04T12:00:10Z;heartbeat-proof;reconcile;inspect'
  'base|schedule-agent|apps/base/schedule_agent|schedule-agent-walkthrough|seed|BILIBI_DISPOSABLE_SCHEDULE_AGENT_DEMO=yes|-'
  'base|settings|apps/base/settings|settings-walkthrough|operator|BILIBI_DISPOSABLE_SETTINGS_DEMO=yes|-;inspect'
  'base|operator-settings|apps/base/settings_editor|operator-settings-walkthrough|seed|BILIBI_DISPOSABLE_OPERATOR_SETTINGS_DEMO=yes|-'
  'base|session-agent|apps/base/session_agent|session-agent-walkthrough|seed|BILIBI_DISPOSABLE_SESSION_AGENT_DEMO=yes|-'
  'base|system-agent|apps/base/system_agent|system-agent-walkthrough|seed|BILIBI_DISPOSABLE_SYSTEM_AGENT_DEMO=yes|-'
  'base|workflow-parity|apps/web|workflow-parity|migrate|BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes|-'
  'base|workflow-definitions|apps/base/workflow|definitions|migrate|BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes|-'
  'base|workflow-owner|apps/base/workflow|owner|migrate|BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes -MAIL_HOST|init;available 4 1;approve 4 1;history 4 1;proof-delivery 4 2;proof-viewing-as 4/impersonator/1 21;proof-maintenance 4;proof-optional 4;approval-init 4;proof-bell 4;proof-email 4'

  'privacy|privacy-requests|apps/base/privacy|requests-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium PUBLIC_ORIGIN=https://privacy-public.localhost|seed;-'
  'privacy|privacy-job-read|apps/base/privacy|requests-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy|seed;job-read'
  'privacy|privacy-failures|apps/base/privacy|failures-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium|seed;-'
  'privacy|privacy-job-ends|apps/base/privacy|job-ends-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium|seed;-'
  'privacy|privacy-merged-contacts|apps/base/privacy|merged-contacts-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium|seed;-'
  'privacy|privacy-repairs|apps/base/privacy|repairs-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium|seed;-'
  'privacy|privacy-finish-reasons|apps/base/privacy|finish-reasons-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium|seed;-'
  'privacy|privacy-holds|apps/base/privacy|holds-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes|-;report'
  'privacy|privacy-masking|apps/base/privacy|masking-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes|-'
  'privacy|privacy-retention|apps/base/privacy|privacy-retention-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes|seed;-'
  'privacy|privacy-sweep-reads|apps/base/privacy|sweep-reads-proof|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes|seed;-'
  'privacy|privacy-swept-files|apps/base/privacy|swept-files-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy|seed;-'
  'privacy|privacy-portal|apps/base/privacy|portal-privacy-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes|seed;-'
  'privacy|consent|apps/core/consent|consent-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium|seed;-'
  'privacy|document-privacy|apps/core/document|privacy-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium|seed;-'
  'privacy|company-privacy|apps/core/company|company-privacy-walkthrough|none|BILIBI_DISPOSABLE_PRIVACY_DEMO=yes BILIBI_PRIVACY_DEMO_ROOT=@/privacy BILIBI_PRIVACY_DEMO_CHROMIUM=@chromium|seed;-'

  'core|activity-availability|apps/core/activity|availability-walkthrough|migrate|BILIBI_AVAILABILITY=disposable|-'
  'core|activity-home|apps/core/activity|home-work-walkthrough|fixture-seed|BILIBI_HOME_WORK=disposable|-'
  'core|activity-invitations|apps/core/activity|invitations-walkthrough|fixture-seed|BILIBI_INVITATIONS=disposable|-'
  'core|activity-related-search|apps/core/activity|related-search-walkthrough|migrate|BILIBI_RELATED_SEARCH=disposable|-'
  'core|activity-uniform-events|apps/core/activity|uniform-events-migration-walkthrough|none|BILIBI_UNIFORM_EVENTS=disposable|-'
  'core|address|apps/core/address|address-walkthrough|geonames|BILIBI_ADDRESS_DEMO=disposable|-'
  'core|address-hidden-phone|apps/core/address|address-hidden-phone|none|BILIBI_ADDRESS_PROOF=disposable|-'
  'core|affiliation|apps/core/affiliation|affiliation-walkthrough|migrate|BILIBI_AFFILIATION_DEMO=disposable|-'
  'core|company-day|apps/core/affiliation|company-day-walkthrough|migrate||-'
  'core|affiliation-contact-matching|apps/core/affiliation|contact-matching-walkthrough|none|BILIBI_CONTACT_MATCHING=disposable BILIBI_INSTANCE_DIR=@/instance|seed;-'
  'core|affiliation-operations|apps/core/affiliation|k19-operations-walkthrough|migrate|BILIBI_AFFILIATION_DEMO=disposable|-'
  'core|affiliation-exact-lookup|apps/core/affiliation|exact-contact-lookup-walkthrough|migrate|BILIBI_AFFILIATION_DEMO=disposable|-'
  'core|affiliation-contact-search-sublines|apps/core/affiliation|contact-search-sublines-walkthrough|migrate|BILIBI_CONTACT_SUBLINES=disposable|-'
  'core|agent-access|apps/core/agent|agent-access-walkthrough|migrate|BILIBI_DISPOSABLE_AGENT_ACCESS_DEMO=yes|-'
  'core|agent-renewal|apps/core/agent|agent-renewal-walkthrough|migrate|BILIBI_DISPOSABLE_AGENT_RENEWAL=yes|-'
  'core|agent-chat|apps/core/agent|agent-chat-walkthrough|migrate|BILIBI_DISPOSABLE_AGENT_CHAT_DEMO=yes|-'
  'core|standing-requests|apps/core/agent|standing-requests-walkthrough|migrate|BILIBI_DISPOSABLE_REQUESTS=yes|-'
  'core|agent-chat-show|apps/core/agent|agent-chat-show-walkthrough|migrate|BILIBI_DISPOSABLE_AGENT_SHOW_DEMO=yes|-'
  'core|company-search-punctuation|apps/core/company|search-punctuation|fixture-seed|BILIBI_SEARCH_PUNCTUATION=disposable|-'
  'core|company-list-bounds|apps/core/company|company-list-bounds|seed|BILIBI_COMPANY_LIST_BOUNDS=disposable|-'
  'core|company-duplicate-bounds|apps/core/company|company-duplicate-bounds|seed|BILIBI_COMPANY_DUPLICATE_BOUNDS=disposable|-'
  'core|company-caller-reads|apps/core/company|caller-reads-walkthrough|seed|BILIBI_CALLER_READS=disposable|-'
  'core|company-organisation|apps/core/company|k1-organisation-walkthrough|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-lifecycle|apps/core/company|k2-lifecycle-walkthrough|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|operating-company|apps/core/company|operating-company-walkthrough|migrate|BILIBI_OPERATING_COMPANY=disposable|-'
  'core|company-relationships|apps/core/company|k5-relationships-walkthrough|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-directory-bounds|apps/core/company|directory-bounds-proof|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-relationship-scale|apps/core/company|relationship-scale-proof|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-relationship-search|apps/core/company|relationship-search-proof|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-pickers|apps/core/company|company-picker-proof|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-owner-binders|apps/core/company|k15-owner-binders|seed|BILIBI_COMPANY_DEMO=disposable BILIBI_K15_DEMO_ROOT=@/files|-'
  'core|company-low-findings|apps/core/company|company-low-findings-proof|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-create-parity|apps/core/company|company-create-parity|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-details-parity|apps/core/company|company-details-parity|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|company-administration-parity|apps/core/company|company-administration-parity|migrate|BILIBI_COMPANY_DEMO=disposable WALKTHROUGH_CHROMIUM=@chromium|-'
  'core|company-own-vs-partners|apps/core/company|own-vs-partners-walkthrough|migrate|BILIBI_COMPANY_DEMO=disposable|-'
  'core|consent-dispatch-check|apps/core/consent|dispatch-check-proof|none|BILIBI_DISPOSABLE_CONSENT_DEMO=yes|seed;-'
  'core|consent-suppression-check|apps/core/consent|suppression-check-proof|none|BILIBI_DISPOSABLE_CONSENT_DEMO=yes|seed;-'
  'core|consent-search-retention|apps/core/consent|search-retention-proof|none|BILIBI_DISPOSABLE_CONSENT_DEMO=yes|seed;-'
  'core|consent-portal|apps/core/consent|portal-consent-walkthrough|migrate|BILIBI_CONSENT_PORTAL_DEMO=disposable|-'
  'core|consent-panel|apps/core/consent|consent-panel-walkthrough|none|BILIBI_DISPOSABLE_CONSENT_DEMO=yes|seed;-'
  'core|currency|apps/core/currency|currency-walkthrough|seed|BILIBI_CURRENCY_DEMO=disposable|-'
  'core|team-reads|apps/core/team|team-reads-walkthrough|fixture-seed|BILIBI_TEAM_READS=disposable|-'
  'core|team-page|apps/core/team|team-page-walkthrough|fixture-seed|BILIBI_TEAM_PAGE=disposable|-'
  'core|team-roles|apps/core/team|team-roles-walkthrough|fixture-seed|BILIBI_TEAM_ROLES=disposable|-'
  'core|document-audit|apps/core/document|audit-coverage|fixture-seed|BILIBI_DOCUMENT_AUDIT=disposable BILIBI_DOCUMENT_AUDIT_ROOT=@/documents|-'
  'core|document-linked-event|apps/core/document|linked-event-walkthrough|fixture-seed|BILIBI_DOCUMENT_EVENTS=disposable BILIBI_DOCUMENT_EVENTS_ROOT=@/documents|-'
  'core|document-expiry-sweep|apps/core/document|expiry-sweep-walkthrough|fixture-seed|BILIBI_DOCUMENT_EXPIRY=disposable|-'
  'core|document-export-rows|apps/core/document|export-rows-proof|fixture-seed|BILIBI_DOCUMENT_EXPORT_PROOF=disposable|-'
  # A latency measurement: run small here, only to prove it still runs.
  'core|document-latency|apps/core/document|list-latency|fixture-seed|BILIBI_DOCUMENT_LATENCY=disposable BILIBI_DOCUMENT_LATENCY_DOCUMENTS=300 BILIBI_DOCUMENT_LATENCY_RUNS=3|-'
  'core|document-pending-merge|apps/core/document|pending-merge-proof|fixture-seed|BILIBI_DOCUMENT_MERGE_PROOF=disposable BILIBI_DOCUMENT_MERGE_ROOT=@/documents|-'
  'core|document-customer-share|apps/core/document|customer-share-walkthrough|fixture-seed|BILIBI_DOCUMENT_CUSTOMER=disposable BILIBI_DOCUMENT_CUSTOMER_ROOT=@/documents|-'
  'core|document-scan-held|apps/core/document|scan-held-proof|fixture-seed|BILIBI_DOCUMENT_SCAN_PROOF=disposable BILIBI_DOCUMENT_SCAN_ROOT=@/documents|-'
  'core|document-ai-read|apps/core/document|ai-read-file-proof|fixture-seed|BILIBI_DOCUMENT_AI_READ_PROOF=disposable BILIBI_DOCUMENT_AI_READ_ROOT=@/documents|-'
  'core|document-scan-wait|apps/core/document|scan-wait-proof|fixture-seed|BILIBI_DOCUMENT_SCAN_WAIT_PROOF=disposable BILIBI_DOCUMENT_SCAN_WAIT_ROOT=@/documents|-'
  'core|document-discard-file|apps/core/document|discard-file-proof|fixture-seed|BILIBI_DOCUMENT_DISCARD_PROOF=disposable BILIBI_DOCUMENT_DISCARD_ROOT=@/documents|-'
  'core|document-delete-job|apps/core/document|delete-job-proof|fixture-seed|BILIBI_DOCUMENT_DELETE_PROOF=disposable BILIBI_DOCUMENT_DELETE_ROOT=@/documents|-'
  'core|document-keep-file|apps/core/document|keep-file-proof|fixture-seed|BILIBI_DOCUMENT_KEEP_PROOF=disposable BILIBI_DOCUMENT_KEEP_ROOT=@/documents|-'
  'core|document-retention-due|apps/core/document|retention-due-proof|fixture-seed|BILIBI_DOCUMENT_RETENTION_PROOF=disposable BILIBI_DOCUMENT_RETENTION_ROOT=@/documents|-'
  'core|document-expiry-retention|apps/core/document|expiry-retention-walkthrough|fixture-seed|BILIBI_DOCUMENT_EXPIRY_RETENTION=disposable BILIBI_DOCUMENT_EXPIRY_RETENTION_ROOT=@/documents|-'
  'core|document-system-filing|apps/core/document|system-filing-walkthrough|fixture-seed|BILIBI_DOCUMENT_SYSTEM_FILING=disposable|-'
  'core|geonames|apps/core/geonames|geonames-walkthrough|none|BILIBI_DISPOSABLE_GEONAMES_DEMO=yes|-'
  # The postcode walkthrough runs after the importer, as its own process on the same database.
  'core|geonames-import|apps/core/geonames|geonames-import-walkthrough|migrate|BILIBI_DISPOSABLE_GEONAMES_DEMO=yes|-;postcodes'
  'core|geonames-parity|apps/core/geonames|geonames-parity-walkthrough|migrate|BILIBI_DISPOSABLE_GEONAMES_DEMO=yes GEONAMES_CACHE_DIR=@/geonames-cache|-'
  'core|knowledge|apps/core/knowledge|knowledge-walkthrough|none|BILIBI_KNOWLEDGE_WALKTHROUGH=disposable BILIBI_KNOWLEDGE_WALKTHROUGH_ROOT=@/knowledge BILIBI_KNOWLEDGE_WALKTHROUGH_CHROMIUM=@chromium|seed;-'
  'core|knowledge-category-readers|apps/core/knowledge|category-readers-walkthrough|none|BILIBI_CATEGORY_READERS_WALKTHROUGH=disposable BILIBI_CATEGORY_READERS_WALKTHROUGH_ROOT=@/knowledge-readers|seed;-'
  'core|party-contact|apps/core/party|contact-contract|none||-'
  'core|person|apps/core/person|person-walkthrough|migrate|BILIBI_PERSON_DEMO=disposable|-'
  'core|person-party-identities|apps/core/person|party-identities|none|BILIBI_PARTY_PROOF=disposable|-'
  'core|person-duplicates|apps/core/person|person-duplicates|none|BILIBI_PERSON_PROOF=disposable|-'
  'core|person-code-allocation|apps/core/person|person-code-allocation|none|BILIBI_PERSON_PROOF=disposable|-'
  'core|person-contact-integrity|apps/core/person|person-contact-integrity|none|BILIBI_PERSON_PROOF=disposable|-'
  'core|person-search-scale|apps/core/person|person-search-scale|none|BILIBI_PERSON_PROOF=disposable|-'
  'core|person-custom-fields|apps/core/person|person-custom-fields|migrate|BILIBI_PERSON_DEMO=disposable|-|serve'
  'core|person-portal|apps/core/person|person-portal|migrate|BILIBI_PERSON_DEMO=disposable|-'
  'core|product|apps/core/product|product-walkthrough|seed|BILIBI_PRODUCT_WALKTHROUGH=disposable|-'
  'core|tenant-rename|apps/core/tenant|tenant-rename-walkthrough|none|BILIBI_TENANT_DEMO=disposable|-'
  'core|tenant-suspension|apps/core/tenant|tenant-suspension-walkthrough|none|BILIBI_TENANT_DEMO=disposable|-'
  'core|tenant-setup|apps/core/tenant|tenant-setup-walkthrough|none|BILIBI_TENANT_DEMO=disposable|-'
  'core|user-account-administration-parity|apps/core/user|account-administration-parity|migrate|BILIBI_USER_DEMO=disposable|-'
  'core|user-settings-parity|apps/core/user|user-settings-parity|migrate|BILIBI_USER_SETTINGS_PARITY=disposable|-'
  'core|user-company-accounts|apps/core/user|company-accounts-walkthrough|migrate|BILIBI_COMPANY_ACCOUNTS_DEMO=disposable|-'
  'core|user-company-pickers|apps/core/user|company-picker-bounds-proof|migrate|BILIBI_USER_DEMO=disposable|-'
  'core|user-credentials|apps/core/user|credentials-walkthrough|migrate|BILIBI_DISPOSABLE_CREDENTIALS_DEMO=yes|-'
  'core|user-database-queries|apps/core/user|database-queries-walkthrough|migrate|BILIBI_DISPOSABLE_QUERY_DEMO=yes|-'
  'core|user-saved-query-parity|apps/core/user|saved-query-parity-walkthrough|migrate|BILIBI_DISPOSABLE_QUERY_DEMO=yes|-'
  'core|user-identity|apps/core/user|identity-walkthrough|migrate|BILIBI_IDENTITY_DEMO=disposable|-'
  'core|user-identity-lifecycle|apps/core/user|identity-lifecycle-walkthrough|migrate|BILIBI_IDENTITY_LIFECYCLE_DEMO=disposable|-'
  'core|user-impersonation-capabilities|apps/core/user|impersonation-capabilities-walkthrough|migrate|BILIBI_IMPERSONATION_CAPABILITIES_DEMO=disposable|-'
  'core|user-memberships|apps/core/user|memberships-walkthrough|migrate|BILIBI_MEMBERSHIPS_DEMO=disposable|-'
  'core|user-shared-load|apps/core/user|shared-load-walkthrough|migrate|BILIBI_SHARED_LOAD_DEMO=disposable|-'
  'core|user-sign-in-race|apps/core/user|sign-in-race-walkthrough|migrate|BILIBI_SIGN_IN_RACE_DEMO=disposable -MAIL_HOST|-'
  'core|user-shared-presence|apps/core/user|shared-presence-walkthrough|migrate|BILIBI_SHARED_PRESENCE_DEMO=disposable|-'
  'core|user-pins-across-tenants|apps/core/user|pins-across-tenants-walkthrough|migrate|BILIBI_PINS_ACROSS_TENANTS_DEMO=disposable|-'
  'core|user-tenant-owner-bootstrap|apps/core/user|tenant-owner-bootstrap-walkthrough|migrate|BILIBI_TENANT_OWNER_DEMO=disposable DATABASE_POOL_SIZE=1 BILIBI_MAIL_DIR=@/mailbox -MAIL_HOST|-'
  'core|user-own-desk|apps/core/user|own-desk-walkthrough|migrate|BILIBI_OWN_DESK_DEMO=disposable|-'
  'core|user-ownership-transfer|apps/core/user|ownership-transfer-walkthrough|migrate|BILIBI_OWNERSHIP_DEMO=disposable DATABASE_POOL_SIZE=1|-'
  'core|user-notifications|apps/core/user|notifications-walkthrough|migrate|BILIBI_DISPOSABLE_NOTIFICATIONS_DEMO=yes|-'
  'core|user-notification-channels|apps/core/user|notification-channels-walkthrough|seed|BILIBI_NOTIFICATION_CHANNELS_DEMO=disposable -MAIL_HOST|-'
  'core|user-two-factor-reset-request|apps/core/user|two-factor-reset-request-walkthrough|migrate|BILIBI_TWO_FACTOR_RESET_REQUEST_DEMO=disposable -MAIL_HOST|-'
  # Installs the fixture and two disabled connections; the protocol itself needs
  # tokens made in a browser (scripts/scim-conformance.py).
  'core|user-scim|apps/core/user|scim-walkthrough|migrate|BILIBI_SCIM_WALKTHROUGH=disposable|-'
  'core|user-company-recovery|apps/core/user|company-recovery-walkthrough|migrate|BILIBI_COMPANY_RECOVERY_DEMO=disposable BILIBI_SETTINGS_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef BILIBI_MAIL_DIR=@/mailbox -MAIL_HOST|-'
  'core|user-sso-agent-review|apps/core/user|sso-agent-review-walkthrough|migrate|BILIBI_SSO_AGENT_REVIEW_WALKTHROUGH=disposable|-'
  'core|user-staff-desks-migration|apps/core/user|staff-desks-migration-walkthrough|none|BILIBI_STAFF_DESKS_MIGRATION=disposable|-'
  'core|user-keyed-desks-migration|apps/core/user|user-keyed-desks-migration-walkthrough|none|BILIBI_USER_KEYED_DESKS_MIGRATION=disposable|-'
  'core|user-staff-choices|apps/core/user|staff-choices-walkthrough|migrate|BILIBI_STAFF_CHOICES_DEMO=disposable|-'
  'core|work-calendar|apps/core/work_calendar|work-calendar-walkthrough|none|BILIBI_WORK_CALENDAR_DEMO=disposable|-'
  'core|work-calendar-arithmetic|apps/core/work_calendar|calendar-arithmetic-walkthrough|none|BILIBI_WORK_CALENDAR_DEMO=disposable|-'

  'web|credential-refusals|apps/web|credential-reference|none||--refusals'
  'web|portal-refusals|apps/web|portal-reference|none||--refusals'
  'web|portal-gates|apps/web|portal-gates-walkthrough|migrate||-'
  'web|portal-menu|apps/web|portal-menu-walkthrough|migrate||-'
  'web|portal-home-embeds|apps/web|portal-reference|migrate||--home-embeds'
  'web|portal-notifications|apps/web|portal-notifications-walkthrough|migrate|BILIBI_PORTAL_NOTIFICATIONS_DEMO=disposable|-'
  'web|portal-password|apps/web|portal-password-walkthrough|migrate|BILIBI_PORTAL_PASSWORD_DEMO=disposable|-'
  'web|portal-roles|apps/web|portal-roles-walkthrough|migrate|BILIBI_PORTAL_ROLES_DEMO=disposable|-'
  'web|activity-todo|apps/web|activity-todo-walkthrough|fixture-seed|BILIBI_DISPOSABLE_ACTIVITY_TODO=yes|-'
  'web|public-site-refusals|apps/web|public-site-reference|none||--refusals'
  'web|public-sender-admission|apps/web|public-site-reference|migrate|BILIBI_REFERENCE_WEBHOOK_SECRET=@/reference-webhook|--sender-admission'
  'web|public-actions|apps/web|public-actions-walkthrough|migrate||-'
  'web|public-challenge-refusals|apps/web|public-challenge-walkthrough|none||--refusals'
  'web|public-challenge|apps/web|public-challenge-walkthrough|migrate||-'
  'web|public-allowance-refusals|apps/web|public-allowance-walkthrough|none||--refusals'
  'web|public-allowance|apps/web|public-allowance-walkthrough|migrate||-'
  'web|scheduled-owner-catalog|apps/web|scheduled-owner-reference|none||catalog'
  'web|staff-role|apps/web|staff-role|none||-'
  'web|optional-capabilities|apps/web|optional-capabilities|seed|BILIBI_OPTIONAL_PROOF=disposable|--catalogs;-'
  'web|events-retention|apps/web|events-retention|seed|BILIBI_DISPOSABLE_EVENTS_DEMO=yes|-'
  'web|events-default-delivery-upgrade|apps/web|events-default-delivery-upgrade|none|BILIBI_DISPOSABLE_EVENTS_DEMO=yes|-'
  'web|list-columns|apps/web|list-columns|migrate||-'
  'web|list-columns-access|apps/web|list-columns-access-walkthrough|none|BILIBI_LIST_COLUMNS_DEMO=disposable|-'
  'web|grid-catalog|apps/web|g1-grid|seed|BILIBI_GRID_DEMO=disposable|-'
  'web|grid-company-bulk|apps/web|import-results-walkthrough|none|BILIBI_BULK_DATA_DEMO=disposable|--company-scope'
  'web|grid-projection|apps/web|g2-grid|seed|BILIBI_GRID_DEMO=disposable|-'
  'web|grid-summary|apps/web|g5-grid-summary|migrate|BILIBI_GRID_DEMO=disposable|-'
  'web|grid-shared-views|apps/web|g6-shared-views|none|BILIBI_GRID_DEMO=disposable DATABASE_POOL_SIZE=1|-'
  'web|menu-order|apps/web|menu-order-walkthrough|none|BILIBI_MENU_ORDER_DEMO=disposable|-'
  'web|page-search-descriptions|apps/web|page-search-descriptions|none|BILIBI_PAGE_SEARCH_DEMO=disposable|-'
  'web|no-desk|apps/web|no-desk-walkthrough|none|BILIBI_NO_DESK_DEMO=disposable|-'
  'web|live-upload|apps/web|live-upload-walkthrough|none|BILIBI_DISPOSABLE_LIVE_UPLOAD_DEMO=yes|-'
  'web|live-wake|apps/web|live-wake-walkthrough|none|BILIBI_DISPOSABLE_LIVE_WAKE_DEMO=yes|-'
  'web|live-panel-refusal|apps/web|live-panel-refusal-walkthrough|none|BILIBI_DISPOSABLE_LIVE_PANEL_REFUSAL_DEMO=yes|-'
  'web|live-save-answers|apps/web|live-save-answers-walkthrough|migrate|BILIBI_DISPOSABLE_LIVE_SAVE_ANSWERS_DEMO=yes|-'
  'web|live-resume|apps/web|live-resume-walkthrough|none|BILIBI_DISPOSABLE_LIVE_RESUME_DEMO=yes|-'
  'web|tenant-dialog|apps/web|tenant-dialog-walkthrough|none|BILIBI_DISPOSABLE_TENANT_DIALOG_DEMO=yes|-'
  'web|company-access|apps/web|company-access-walkthrough|none|BILIBI_DISPOSABLE_COMPANY_ACCESS_DEMO=yes|-'
  'web|drag-drop|apps/web|drag-drop-walkthrough|none|BILIBI_DISPOSABLE_DRAG_DROP=yes WALKTHROUGH_CHROMIUM=@chromium|-'
  'web|shell-browser|apps/web|shell-browser-walkthrough|none|BILIBI_DISPOSABLE_SHELL_BROWSER=yes WALKTHROUGH_CHROMIUM=@chromium|-'
  'web|inline-step-up|apps/web|inline-step-up-walkthrough|none|BILIBI_DISPOSABLE_INLINE_STEP_UP=yes|-'
  'web|approval-step-up|apps/web|approval-step-up-walkthrough|none|BILIBI_DISPOSABLE_APPROVAL_STEP_UP=yes|seed;-'
  'web|erasure-needs-person|apps/web|erasure-needs-person-walkthrough|none|BILIBI_DISPOSABLE_ERASURE_PERSON=yes|seed;-'
  'web|reports|apps/web|r1-reports|migrate|BILIBI_GRID_DEMO=disposable|-'
  'web|report-create|apps/web|report-create-walkthrough|migrate||-'
  'web|seams|apps/web|p1-seams|migrate||-'
  'web|locale-datetime|apps/web|p4-locale-datetime|migrate|BILIBI_DISPOSABLE_P4_DEMO=yes|-'
  'web|authz|apps/web|p6-authz|seed|BILIBI_AUTHZ_DEMO=disposable|-'
  'web|tenant-admin|apps/web|tenant-admin-role-walkthrough|none|BILIBI_TENANT_ADMIN_DEMO=disposable -MAIL_HOST|'
  'web|staff-company-reach|apps/web|staff-company-reach-walkthrough|none|BILIBI_STAFF_REACH_DEMO=disposable|-'
  'web|picklists|apps/web|picklists-reference|none||-'
  'web|customisations|apps/web|customisations-walkthrough|none|BILIBI_CUSTOMISATIONS_DEMO=disposable|-'
  'web|workspace|apps/web|workspace-walkthrough|none|BILIBI_WORKSPACE_DEMO=disposable|-'
  'web|records|apps/web|records-reference|none|-APP_ORIGIN|-'
  'web|records-batch-authz|apps/web|records-batch-authz|none|BILIBI_BATCH_AUTHZ=disposable DATABASE_POOL_SIZE=1|-'
  'web|records-equivalence|apps/web|records-equivalence|none||-'
  'web|role-assignment-bounds|apps/web|role-assignment-bounds|seed|BILIBI_ASSIGNMENT_PROOF=disposable|-'
  'web|page-load-answers|apps/web|page-load-answers|fixture-seed|BILIBI_PAGE_LOAD_ANSWERS=disposable|-'
  'web|record-reach|apps/web|record-reach|fixture-seed|BILIBI_RECORD_REACH=disposable|-'
  'web|report-subjects|apps/web|report-subjects|none|BILIBI_REPORT_SUBJECTS=disposable|-'
  'web|system-principal-grants|apps/web|system-principal-grants|seed-app|BILIBI_PRINCIPAL_PROOF=disposable|-'
  'web|visitor|apps/web|visitor-walkthrough|migrate|BILIBI_DISPOSABLE_VISITOR_DEMO=yes BILIBI_MEDIA_DEMO_ROOT=@/media|-'
  'web|agent-edge|apps/web|agent-edge-walkthrough|migrate|BILIBI_DISPOSABLE_EDGE_DEMO=yes|-'
  'web|tenant-ai-switch|apps/web|tenant-ai-switch-walkthrough|migrate|BILIBI_DISPOSABLE_TENANT_AI_SWITCH_DEMO=yes|-'
  'web|ai-connect-where-to-see|apps/web|ai-connect-where-to-see-walkthrough|migrate|BILIBI_DISPOSABLE_AI_CONNECT_WHERE_TO_SEE=yes|-'
  'web|hold-ai-jobs|apps/web|hold-ai-jobs-walkthrough|fixture-seed|BILIBI_DISPOSABLE_HOLD_AI_JOBS_DEMO=yes|-'
  'web|revoke-ai-jobs|apps/web|revoke-ai-jobs-walkthrough|fixture-seed|BILIBI_DISPOSABLE_REVOKE_AI_JOBS_DEMO=yes|-'
  'web|two-doors|apps/cli|two-doors-walkthrough|migrate|BILIBI_TWO_DOORS_DEMO=disposable|-'
  'web|tenant-settings|apps/web|tenant-settings-walkthrough|migrate|BILIBI_TENANT_SETTINGS_DEMO=disposable|-'
  'web|company-settings|apps/web|company-settings-walkthrough|migrate|BILIBI_COMPANY_SETTINGS_DEMO=disposable|-'
  'web|sign-in-throttle|apps/web|sign-in-throttle-walkthrough|migrate|BILIBI_DISPOSABLE_THROTTLE_DEMO=yes|-'
  'web|door-audit|apps/web|door-audit-walkthrough|migrate|BILIBI_DISPOSABLE_DOOR_AUDIT=yes BILIBI_SETTINGS_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef|-'
  'web|site-boundary|apps/web|site-boundary-walkthrough|migrate||-'
  'web|session-place|apps/web|session-place-walkthrough|none|BILIBI_SESSION_PLACE_WALKTHROUGH=disposable BILIBI_SESSION_PLACE_ROOT=@/place|-'
  'web|operator-delete-isolation|apps/web|operator-delete-isolation-walkthrough|migrate|BILIBI_OPERATOR_DELETE_ISOLATION_DEMO=disposable BILIBI_MAIL_DIR=@/mailbox -MAIL_HOST|-'
  'web|invitation-sign-in|apps/web|invitation-sign-in-walkthrough|none|BILIBI_INVITATION_SIGN_IN_DEMO=disposable BILIBI_MAIL_DIR=@/mailbox -MAIL_HOST|-'
  'web|adopter-journey|apps/web|adopter-journey-walkthrough|seed|BILIBI_DISPOSABLE_ADOPTER_JOURNEY=yes WALKTHROUGH_CHROMIUM=@chromium BILIBI_MAIL_DIR=@/mailbox -MAIL_HOST|-'

  # Each mounts a container from fixtures/containers, rebuilds, runs and unmounts.
  # A line may run the example with nothing mounted first, before its first @mount.
  # events-reference: nothing mounted, then the publisher alone, then both, then
  # the subscriber alone, in this order on one database.
  # The checks name the module in the printed list of mounted modules, `("ID"`: a
  # later run also prints the event rows an earlier run left, which name the other.
  'mounted|events-mounted|apps/web|events-reference|seed||-;@mount:event_publisher;-;@expect:("event_publisher/receiving";@absent:("event_subscriber/payables";@mount:event_subscriber;-;@expect:("event_publisher/receiving";@expect:("event_subscriber/payables";@unmount:event_publisher;-;@expect:("event_subscriber/payables";@absent:("event_publisher/receiving"'
  'mounted|ports-mounted|apps/web|ports-reference|none||-;@mount:port_reference;-;@expect:port_reference/orders'
  # The reference owner (watcher_cases) mounted; the heading is printed only then.
  # Not merged with the base run above: a second run on one database collides on the role and view it creates.
  'mounted|setup-packs-watchers|apps/base/setup_packs|setup-packs-walkthrough|none|BILIBI_SETUP_PACKS_DEMO=disposable|@mount:watcher_cases;-;@expect:ok  A repeat draft import is empty'
  # Observations first: the scripts phase leaves runs the observations count.
  'mounted|watcher-scripts|apps/web|watchers-walkthrough|seed||@mount:watcher_cases;--observations;@expect:the observation checks passed;--scripts;@expect:the script checks passed'
  'mounted|watchers-mounted|apps/web|watchers-walkthrough|seed||-;@mount:watcher_cases;-;@expect:== Same facts, two tenants, two destinations'
  # `end`, then `deliver` in a new process: the notices outlive the first one.
  'mounted|session-ended|apps/web|session-ended-walkthrough|none||@mount:session_listener;end;@expect:session_listener/presence.sessions;deliver;@expect:session_listener/presence.sessions'
)

# Walkthroughs a pull request runs only when it changes their module: they run
# on every push to main, in every scheduled run, in a hand run, and in a pull
# request that changes files under the walkthrough's module folder. Each must
# name a WALKTHROUGHS line. scripts/select-walkthroughs.py reads this list.
NIGHTLY=(
  'bulk-update'
  'bulk-import'
  'privacy-failures'
  'two-doors'
  'legacy-recovery'
  'document-expiry-retention'
  'document-latency'
)

# Examples no line above runs, each with the reason. `module folder|example|reason`.
NOT_RUN=(
  'apps/base/integration|scorer-walkthrough|needs public HTTPS ingress to its local fixture and BILIBI_SETTINGS_KEY; run manually on a fresh database'
  'apps/web|watchers-domains-walkthrough|needs official Domain mounts; run each Domain source walkthrough first'
  # They only serve the app, with a reference page, for a person to use in a browser.
  'apps/core/document|upload-resume-proof|serves the New document dialog for a browser upload'
  'apps/core/person|person-contact-panel|serves a reference page only'
  'apps/web|dashboard-reference|serves a reference page only'
  'apps/web|download-reference|serves a reference page only'
  'apps/web|flex-reference|serves a reference page only'
  'apps/web|g3-lenses|serves a reference page only'
  'apps/web|g4-page-columns|serves a reference page only'
  'apps/web|list-reference|serves a reference page only'
  'apps/web|live-reference|serves a reference page only'
  'apps/web|schedule-reference|serves a reference page only'
  'apps/web|settings-editor-reference|serves a reference page only'
  'apps/web|softphone-walkthrough|serves a reference page only'
  'apps/web|u5-inline|serves a reference page only'
  'apps/web|w7-workflow-reference|serves a reference page only'
  # They need something a person or another run supplies.
  'apps/core/user|sso-walkthrough|needs a local Keycloak and the browser steps of apps/core/user/sso.md'
  'apps/web|delivery-walkthrough|needs an open customer invitation made in a running instance'
  'apps/web|owner-agent-standing|needs OAuth tokens a person obtains from the running /api/v1 edge'
  'apps/web|portal-gates-browser|needs PORTAL_CHROMIUM_DRIVER, a Node script that drives Chromium'
  'apps/web|step-up-reference|needs the cookie of a signed-in browser session'
)

# Walkthroughs that fail on main today, each with the issue that tracks it:
# `name|issue number`. A listed walkthrough still runs. When it fails it is
# reported (a warning, and its output) and does not fail the run. When it
# passes, the run fails and says to remove its line, so the change that fixes
# a walkthrough deletes its line here. A failure that is not listed fails the
# run. Never add a line to get a pull request through: fix the walkthrough, or
# the code it found broken.
KNOWN_FAILURES=(
)

# Walkthroughs that must prepare their own database: they prove migrations,
# upgrades or restores from a known older state, which cloning a prepared
# database would skip. Each is still prepared exactly as its WALKTHROUGHS line
# says; the other prepare-driven walkthroughs clone a template (see the header).
NO_TEMPLATE=(
  'bulk-mapping-upgrade'
  'events-default-delivery-upgrade'
  'legacy-recovery'
  'restore-policy'
  'restore-failure'
  'audit-partition-retention'
)

if [[ -n ${WALKTHROUGH_EXTRA:-} ]]; then
  while IFS= read -r line; do
    [[ -n ${line// /} ]] && WALKTHROUGHS+=("$line")
  done <<<"$WALKTHROUGH_EXTRA"
fi

# Every example under apps/ is in exactly one of the two lists, and every
# listed example exists.
check_lists() {
  local found listed status=0
  found=$(
    find apps -path '*/examples/*.rs' | while IFS= read -r file; do
      folder=${file%/examples/*}
      rest=${file#*/examples/}
      case "$rest" in
        */main.rs) echo "$folder|${rest%/main.rs}" ;;
        */*) ;; # a module of an example, not an example
        *) echo "$folder|${rest%.rs}" ;;
      esac
    done | sort -u
  )
  listed=$(
    {
      for entry in "${WALKTHROUGHS[@]}"; do
        IFS='|' read -r _ _ folder example _ <<<"$entry"
        echo "$folder|$example"
      done
      for entry in "${NOT_RUN[@]}"; do
        IFS='|' read -r folder example _ <<<"$entry"
        echo "$folder|$example"
      done
    } | sort -u
  )
  while IFS= read -r missing; do
    [[ -z $missing ]] && continue
    echo "::error::${missing%%|*}/examples/${missing#*|} is in neither WALKTHROUGHS nor NOT_RUN of scripts/run-walkthroughs.sh" >&2
    status=1
  done < <(comm -23 <(echo "$found") <(echo "$listed"))
  while IFS= read -r stale; do
    [[ -z $stale ]] && continue
    [[ -n ${WALKTHROUGH_ALLOW_MISSING:-} ]] && continue
    echo "::error::scripts/run-walkthroughs.sh lists ${stale%%|*}/examples/${stale#*|}, which does not exist" >&2
    status=1
  done < <(comm -13 <(echo "$found") <(echo "$listed"))
  # A mount names a fixture container, and only the mounted group mounts.
  for entry in "${WALKTHROUGHS[@]}"; do
    IFS='|' read -r group name _ _ _ _ steps _ <<<"$entry"
    [[ $steps == *@mount:* || $steps == *@unmount:* ]] || continue
    if [[ $group != mounted ]]; then
      echo "::error::$name mounts a container but is in the $group group, not mounted" >&2
      status=1
    fi
    IFS=';' read -ra runs <<<"$steps"
    for run in "${runs[@]}"; do
      [[ $run == @mount:* || $run == @unmount:* ]] || continue
      container=${run#*:}
      if [[ ! $container =~ ^[a-z][a-z0-9_]*$ || ! -f fixtures/containers/$container/bilibi.container.toml ]]; then
        echo "::error::$name mounts $container, which is not a container of fixtures/containers" >&2
        status=1
      fi
    done
  done
  for entry in "${KNOWN_FAILURES[@]}"; do
    name=${entry%%|*}
    for run in "${WALKTHROUGHS[@]}"; do
      IFS='|' read -r _ run_name _ <<<"$run"
      [[ $run_name == "$name" ]] && continue 2
    done
    echo "::error::KNOWN_FAILURES of scripts/run-walkthroughs.sh names $name, which is not a walkthrough" >&2
    status=1
  done
  for name in "${NIGHTLY[@]}"; do
    for run in "${WALKTHROUGHS[@]}"; do
      IFS='|' read -r _ run_name _ <<<"$run"
      [[ $run_name == "$name" ]] && continue 2
    done
    echo "::error::NIGHTLY of scripts/run-walkthroughs.sh names $name, which is not a walkthrough" >&2
    status=1
  done
  return $status
}

# The issue of a known failure, or nothing.
known_issue() {
  local entry
  for entry in "${KNOWN_FAILURES[@]}"; do
    [[ ${entry%%|*} == "$1" ]] && echo "${entry#*|}" && return 0
  done
  return 0
}

# Fixture containers are mounted under apps/domains, which Git ignores, so the
# only tracked changes a mount makes are the generated composition and Cargo.lock.
mount_root=apps/domains
# Tracked files changed by mounting; refused modified before the first mount.
composition_files() {
  git status --porcelain --untracked-files=no
}

# Mounted containers left in apps/domains that are not the Platform's own.
foreign_mounts() {
  git status --porcelain --ignored -- apps/domains apps/extensions | sed -n 's/^!! //p'
}

# Removes the named fixture containers, regenerates the composition and
# restores Cargo.lock. Nothing else is removed: a name has to be a folder of
# fixtures/containers.
unmount_fixtures() {
  local name removed=0
  for name in "$@"; do
    [[ $name =~ ^[a-z][a-z0-9_]*$ && -d fixtures/containers/$name && -e $mount_root/$name ]] || continue
    rm -rf -- "${mount_root:?}/$name"
    removed=1
  done
  if [[ $removed == 1 ]]; then
    python3 scripts/discover-modules.py || return 1
    git checkout -- Cargo.lock || return 1
  fi
}

if [[ ${1:-} == --unmount ]]; then
  fixture_names=()
  for fixture_folder in fixtures/containers/*/; do
    fixture_names+=("$(basename "$fixture_folder")")
  done
  unmount_fixtures "${fixture_names[@]}"
  echo 'No fixture container is left mounted'
  exit 0
fi
if [[ ${1:-} == --check ]]; then
  check_lists
  echo "Every example is listed: ${#WALKTHROUGHS[@]} runs, ${#NOT_RUN[@]} examples not run"
  exit 0
fi
build_only=0
if [[ ${1:-} == --build ]]; then
  build_only=1
  shift
fi
check_lists

if [[ $build_only == 0 ]]; then
  : "${DATABASE_URL:?DATABASE_URL must name a PostgreSQL 18 role that may create databases}"
fi
target=${CARGO_TARGET_DIR:-$root/target}
timeout_seconds=${WALKTHROUGH_TIMEOUT:-900}
parallel=${WALKTHROUGH_PARALLEL:-1}
[[ $parallel =~ ^[1-9][0-9]*$ ]] || {
  echo "WALKTHROUGH_PARALLEL is $parallel, not a number of walkthroughs to run at once" >&2
  exit 1
}
base_url=${DATABASE_URL:-}
base_url=${base_url%/*}
admin_url="$base_url/postgres"
work=$(mktemp -d)
logs=${WALKTHROUGH_LOGS:-$work/logs}
mkdir -p "$logs"
# The template databases this run makes, dropped when it ends. The key set they
# are built with is shared by every clone (a clone reads the rows the template
# wrote), and is as disposable as the databases: it guards nothing. The styles
# and names are planned before the preparation starts in the background, so the
# end-of-run cleanup knows every template it may have made.
prepared_templates=()
template_styles=()
template_job=
template_settings_key=
template_user_signing_key=
template_media_signing_key=
app="$target/debug/bilibi-web"
fixture="$target/debug/bilibi-walkthrough-fixture"
chromium=${WALKTHROUGH_CHROMIUM:-$(command -v chromium || command -v chromium-browser || command -v google-chrome || true)}
qpdf=${WALKTHROUGH_QPDF:-$(command -v qpdf || true)}
model=${WALKTHROUGH_LANGUAGE_MODEL:-}

step() { printf '\n== %s\n' "$*"; }

# A free local port, claimed so no two walkthroughs of this run get the same one.
free_port() {
  local port
  while :; do
    port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
    (set -C && : >"$work/port-$port") 2>/dev/null && break
  done
  echo "$port"
}

package_of() {
  sed -n 's/^name *= *"\(.*\)"/\1/p' "$1/Cargo.toml" | head -n 1
}

# The entries this run covers. When names are passed on the command line, keep
# the caller's order (deduplicated) so parallel shards start their longest
# walkthroughs first instead of stalling on a late tail; otherwise keep
# WALKTHROUGHS declaration order. A name that is not listed is refused: a
# selection that names nothing real must not pass by running nothing.
selected=("$@")
declare -A entries_by_name=()
for entry in "${WALKTHROUGHS[@]}"; do
  IFS='|' read -r _ entry_name _ <<<"$entry"
  entries_by_name[$entry_name]=$entry
done
ordered_entries=()
if [[ ${#selected[@]} -gt 0 ]]; then
  declare -A seen_selected=()
  for name in "${selected[@]}"; do
    [[ -n ${entries_by_name[$name]+x} ]] || {
      echo "No walkthrough is named $name" >&2
      exit 1
    }
    [[ -n ${seen_selected[$name]+x} ]] && continue
    seen_selected[$name]=1
    ordered_entries+=("${entries_by_name[$name]}")
  done
else
  ordered_entries=("${WALKTHROUGHS[@]}")
fi
entries=()
for entry in "${ordered_entries[@]}"; do
  IFS='|' read -r group name folder example _ <<<"$entry"
  if [[ -n ${WALKTHROUGH_GROUP:-} && $group != "$WALKTHROUGH_GROUP" ]]; then
    continue
  fi
  if [[ ! -d $folder/examples ]] || { [[ ! -f $folder/examples/$example.rs ]] && [[ ! -f $folder/examples/$example/main.rs ]]; }; then
    # Only reachable with WALKTHROUGH_ALLOW_MISSING: check_lists refused it otherwise.
    echo "SKIP $name: $folder/examples/$example is not in this checkout"
    continue
  fi
  entries+=("$entry")
done
if [[ ${#entries[@]} -eq 0 ]]; then
  if [[ -n ${WALKTHROUGH_GROUP:-} ]]; then
    echo "No selected walkthrough is in the $WALKTHROUGH_GROUP group"
    exit 0
  fi
  echo 'No walkthrough matches' >&2
  exit 1
fi

cargo_build=(cargo build)
if [[ -x ./bilibi && $(./bilibi help) == *$'\n  cargo '* ]]; then
  cargo_build=(./bilibi cargo build)
fi

# Every walkthrough build names the same packages, whatever it selects: Cargo
# unifies features over the named packages, so another set would compile shared
# crates again instead of reusing the shared build.
example_folders=()
for entry in "${WALKTHROUGHS[@]}"; do
  IFS='|' read -r group _ folder _ <<<"$entry"
  [[ $group == mounted || ! -d $folder/examples || " ${example_folders[*]} " == *" $folder "* ]] && continue
  example_folders+=("$folder")
done
packages=()
for folder in "${example_folders[@]}"; do
  packages+=(-p "$(package_of "$folder")")
done

# Two examples with the same Cargo target name would be
# built into one file, so each is built alone and kept under its package's name.
ambiguous() {
  local folder count=0
  for folder in "${example_folders[@]}"; do
    if [[ -f $folder/examples/$1.rs || -f $folder/examples/$1/main.rs ]]; then
      count=$((count + 1))
    fi
  done
  ((count > 1))
}
# program_of FOLDER EXAMPLE: where build_examples leaves the program.
program_of() {
  if ambiguous "$2"; then
    echo "$target/debug/examples/$(package_of "$1").$2"
  else
    echo "$target/debug/examples/$2"
  fi
}
# build_examples 'FOLDER|EXAMPLE'...
build_examples() {
  local pair folder example flags=() alone=()
  for pair; do
    example=${pair#*|}
    if ambiguous "$example"; then
      alone+=("$pair")
    elif [[ " ${flags[*]} " != *" --example $example "* ]]; then
      flags+=(--example "$example")
    fi
  done
  if [[ ${#flags[@]} -gt 0 ]]; then
    "${cargo_build[@]}" --locked "${packages[@]}" "${flags[@]}"
  fi
  for pair in "${alone[@]}"; do
    folder=${pair%|*}
    example=${pair#*|}
    "${cargo_build[@]}" --locked -p "$(package_of "$folder")" --example "$example"
    mv "$target/debug/examples/$example" "$(program_of "$folder" "$example")"
  done
}
# remove_program PROGRAM EXAMPLE
remove_program() {
  rm -f "$1" "$target/debug/examples/${2//-/_}"-*
}

prepare_stylesheet() {
  [[ ${cargo_build[0]} == ./bilibi ]] || return 0
  export BILIBI_DEV_CSS="$root/.local/dev/app.css"
  ./scripts/build-assets.sh --output "$BILIBI_DEV_CSS"
}

# The mounted group changes the checkout. Refuse to start on one that is not
# plainly the Platform's own, so cleanup never discards anything that is not ours.
mounted_run=0
for entry in "${entries[@]}"; do
  IFS='|' read -r group _ <<<"$entry"
  [[ $group == mounted ]] && mounted_run=1
done
if [[ $mounted_run == 1 && $build_only == 0 ]]; then
  if [[ -n $(foreign_mounts) ]]; then
    echo "The mounted group needs nothing mounted under apps/domains or apps/extensions; found:" >&2
    foreign_mounts >&2
    exit 1
  fi
  if [[ -n $(composition_files) ]]; then
    echo 'The mounted group restores Cargo.lock and the composition, so it needs a checkout with no tracked change:' >&2
    composition_files >&2
    exit 1
  fi
fi

# The containers this run has mounted, one per line: the cleanup removes these
# and nothing else. Written before a copy is made, so a run killed half way
# through a mount is still cleaned up.
mounts="$work/mounts"
: >"$mounts"
# A mounted walkthrough may start by mounting what the previous one left
# mounted: reusing_mount names it, so it is not copied and discovered again.
# next_mount is what the following walkthrough starts by mounting, so the one
# that just ended can keep it mounted instead of being restored.
reusing_mount=''
next_mount=''

# Puts the checkout back as it was: unmounts what this run mounted and proves
# nothing mounted and no tracked file changed remain. It runs after every
# mounted walkthrough whose mount the next one does not reuse, and when the
# script ends, however it ends.
restore_checkout() {
  [[ $mounted_run == 1 && $build_only == 0 ]] || return 0
  local names=() failed=0
  [[ -s $mounts ]] && mapfile -t names <"$mounts"
  if [[ ${#names[@]} -gt 0 ]]; then
    unmount_fixtures "${names[@]}" || failed=1
    : >"$mounts"
  fi
  if [[ -n $(foreign_mounts) || -n $(composition_files) ]] || ! python3 scripts/discover-modules.py --check; then
    echo "::error::The checkout was not restored: a mount or a tracked change is left" >&2
    foreign_mounts >&2
    composition_files >&2
    failed=1
  fi
  return $failed
}
# The walkthroughs running now: worker process ID -> its WALKTHROUGHS line.
declare -A running=()
finish() {
  local status=$? template
  trap - EXIT INT TERM
  if [[ ${#running[@]} -gt 0 ]]; then
    kill "${!running[@]}" 2>/dev/null || true
    wait
  fi
  if [[ -n $template_job ]]; then
    wait "$template_job" 2>/dev/null || true
    template_job=
  fi
  for template in "${prepared_templates[@]}"; do
    psql "$admin_url" -qc "DROP DATABASE IF EXISTS $template WITH (FORCE)" >/dev/null 2>&1 || true
  done
  restore_checkout || status=1
  exit "$status"
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Mounts a fixture container and rebuilds the example with it, in the Platform
# root. Cargo adds the mounted crates to Cargo.lock, so the build is not --locked.
rebuild_example() {
  local example=$1
  # A binary left by an earlier composition must not be mistaken for this one.
  remove_program "$target/debug/examples/$example" "$example"
  "${cargo_build[@]}" -p "$package" --example "$example"
  [[ -x $target/debug/examples/$example ]] || {
    echo "The build left no $example" >&2
    return 1
  }
}
mount_container() {
  local name=$1 example=$2
  (
    cd "$root"
    if [[ ! $name =~ ^[a-z][a-z0-9_]*$ || ! -d fixtures/containers/$name ]]; then
      echo "$name is not a container of fixtures/containers" >&2
      exit 1
    fi
    if [[ -e $mount_root/$name ]]; then
      # Kept mounted from the previous walkthrough (see next_mount): only the
      # example changes, so the shared crates are not compiled again.
      if [[ $reusing_mount != "$name" ]] || ! grep -qxF "$name" "$mounts"; then
        echo "$mount_root/$name already exists: not mounting over it" >&2
        exit 1
      fi
      echo "-- mount: $name (kept)"
      grep -qF "(\"$name/" apps/domains/src/lib.rs || {
        echo "The composition does not name $name" >&2
        exit 1
      }
      prepare_stylesheet
      rebuild_example "$example"
      exit
    fi
    echo "-- mount: $name"
    echo "$name" >>"$mounts"
    cp -r "fixtures/containers/$name" "$mount_root/"
    # The mounted source is the committed fixture, byte for byte.
    diff -r "fixtures/containers/$name" "$mount_root/$name"
    python3 scripts/discover-modules.py
    grep -qF "(\"$name/" apps/domains/src/lib.rs || {
      echo "The composition does not name $name after mounting it" >&2
      exit 1
    }
    prepare_stylesheet
    rebuild_example "$example"
  )
}
unmount_container() {
  local name=$1 example=$2
  (
    cd "$root"
    echo "-- unmount: $name"
    unmount_fixtures "$name"
    sed -i "/^$name\$/d" "$mounts"
    if [[ -e $mount_root/$name ]] || grep -qF "(\"$name/" apps/domains/src/lib.rs; then
      echo "$name is still mounted after unmounting it" >&2
      exit 1
    fi
    prepare_stylesheet
    rebuild_example "$example"
  )
}

# records-equivalence proves a pinned composition, which the build compiles in.
# Pinning refuses a checkout with uncommitted changes; the other walkthroughs
# do not need the pin, so that is not a reason to run none of them.
step 'Pin the composition and build the app and the fixture'
if [[ $build_only == 1 ]]; then
  cargo metadata --format-version 1 >"$work/metadata"
else
  cargo metadata --format-version 1 >/dev/null
fi
python3 scripts/discover-modules.py --pin ||
  echo '::warning::The composition is not pinned, so records-equivalence will fail'
prepare_stylesheet
binary_packages=(bilibi-web bilibi-walkthrough-fixture)
"${cargo_build[@]}" --locked "${binary_packages[@]/#/--package=}" --bins

# Use package IDs to estimate which disposable links add dependencies
# to the shared build. Include direct dev dependencies for example
# candidates, since the binary build does not enable them.
if [[ $build_only == 1 ]]; then
  candidates=()
  for entry in "${entries[@]}"; do
    IFS='|' read -r group _ folder example _ <<<"$entry"
    [[ $group == mounted ]] || candidates+=("$folder|$example")
  done
  python3 - "$work/metadata" "${binary_packages[@]}" -- "${candidates[@]}" >"$work/warm" <<'PY'
import json, sys
from pathlib import Path

graph = json.loads(Path(sys.argv[1]).read_text())
packages = {Path(p["manifest_path"]).parent: p["id"] for p in graph["packages"]}
workspace_members = set(graph["workspace_members"])
workspace_packages = {p["name"]: p["id"] for p in graph["packages"] if p["id"] in workspace_members}
nodes = {node["id"]: node["deps"] for node in graph["resolve"]["nodes"]}
covered = set()

def cover(package):
    if package in covered:
        return
    covered.add(package)
    for dep in nodes[package]:
        if any(kind["kind"] != "dev" for kind in dep["dep_kinds"]):
            cover(dep["pkg"])

separator = sys.argv.index("--", 2)
for name in sys.argv[2:separator]:
    cover(workspace_packages[name])
for pair in sys.argv[separator + 1:]:
    package = packages[Path(pair.split("|")[0]).resolve()]
    deps = {dep["pkg"] for dep in nodes[package]}
    if package not in covered or deps - covered:
        print(pair)
        cover(package)
        for dep in deps:
            cover(dep)
PY
  mapfile -t pairs <"$work/warm"
  step 'Build the dependencies of the selected walkthroughs'
  build_examples "${pairs[@]}"
  for pair in "${pairs[@]}"; do
    remove_program "$(program_of "${pair%|*}" "${pair#*|}")" "${pair#*|}"
  done
  echo 'Built the app, the fixture and the dependencies of the selected walkthroughs'
  rm -rf "$work"
  exit 0
fi

step 'Browser write contracts are available to AI Connect'
"$app" page-writes

# Serves apps/core/geonames/sample in the layout `geonames-import` downloads.
geonames_server() {
  local folder=$1 port=$2
  mkdir -p "$folder/dump" "$folder/zip"
  cp apps/core/geonames/sample/countryInfo.txt apps/core/geonames/sample/admin1CodesASCII.txt "$folder/dump/"
  (cd apps/core/geonames/sample && zip -q "$folder/dump/cities15000.zip" cities15000.txt && zip -q "$folder/zip/MY.zip" MY.txt)
  python3 -m http.server "$port" --bind 127.0.0.1 --directory "$folder" >/dev/null 2>&1 &
  helper=$!
  for _ in $(seq 1 50); do
    (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && return 0
    sleep 0.2
  done
  echo 'The local GeoNames server never answered' >&2
  return 1
}

# Stops what the walkthrough in run_one started, by process ID, and drops its
# database and scratch folder.
stop_walkthrough() {
  local children
  if [[ -n ${pid:-} ]] && kill -0 "$pid" 2>/dev/null; then
    children=$(ps -o pid= --ppid "$pid" || true)
    # shellcheck disable=SC2086 # one process ID per word
    kill "$pid" $children 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  if [[ -s $dir/helper.pid ]]; then
    kill "$(cat "$dir/helper.pid")" 2>/dev/null || true
  fi
  psql "$admin_url" -qc "DROP DATABASE IF EXISTS $database WITH (FORCE)" || true
  rm -rf "$dir"
}

# Puts a database in WALKTHROUGH_ZONE, as `initdb` leaves a server in its
# host's zone. A clone does not inherit its template's, so each one is set.
set_database_zone() {
  [[ -z ${WALKTHROUGH_ZONE:-} ]] ||
    psql "$admin_url" -v ON_ERROR_STOP=1 -qc "ALTER DATABASE $1 SET timezone TO '$WALKTHROUGH_ZONE'"
}

# Runs one walkthrough. Sets $verdict to pass, fail, timeout or setup.
run_one() {
  local name=$1 example=$2 prepare=$3 environment=$4 steps=$5 kind=$6 program=$7
  local database="walkthrough_${name//[^a-z0-9]/_}_$$"
  local dir="$work/$name" log="$logs/$name.log"
  local port pair key value argv pid deadline template instance
  helper=''
  verdict=''
  # The prepared template this walkthrough clones, or nothing when it prepares
  # its own database (see template_style).
  template=$(template_style "$name" "$prepare")
  [[ -n $template ]] && template=$(template_name "$template")
  mkdir -m 700 "$dir"
  port=$(free_port)
  if [[ -n $template ]]; then
    psql "$admin_url" -v ON_ERROR_STOP=1 -qc "CREATE DATABASE $database TEMPLATE $template"
  else
    psql "$admin_url" -v ON_ERROR_STOP=1 -qc "CREATE DATABASE $database"
  fi
  set_database_zone "$database"
  (
    # Everything a step sees. A cloned database was built with the template's
    # keys, so it reads it with the same ones; otherwise the keys are random per
    # walkthrough. Either way they guard nothing: the database and folders are
    # dropped when it ends.
    export DATABASE_URL="$base_url/$database"
    export APP_ORIGIN="http://127.0.0.1:$port"
    export BILIBI_ENV=development
    [[ -z ${WALKTHROUGH_ZONE:-} ]] || export TZ="$WALKTHROUGH_ZONE" PGTZ="$WALKTHROUGH_ZONE"
    export BILIBI_MAIL_DIR="$dir/mail"
    if [[ -n $template ]]; then
      BILIBI_SETTINGS_KEY=$template_settings_key
      BILIBI_USER_SIGNING_KEY=$template_user_signing_key
      BILIBI_MEDIA_SIGNING_KEY=$template_media_signing_key
    else
      BILIBI_SETTINGS_KEY=$(python3 -c 'import secrets; print(secrets.token_hex(32))')
      BILIBI_USER_SIGNING_KEY=$(python3 -c 'import secrets; print(secrets.token_hex(32))')
      BILIBI_MEDIA_SIGNING_KEY=$(python3 -c 'import secrets; print(secrets.token_hex(32))')
    fi
    export BILIBI_SETTINGS_KEY BILIBI_USER_SIGNING_KEY BILIBI_MEDIA_SIGNING_KEY
    mkdir -m 700 "$dir/mail" "$dir/cwd"
    [[ $kind == serve ]] && export BIND_ADDR="127.0.0.1:$port"
    for pair in $environment; do
      if [[ $pair == -* ]]; then
        unset "${pair#-}"
        continue
      fi
      key=${pair%%=*}
      value=${pair#*=}
      case "$value" in
        @chromium) value=$chromium ;;
        @qpdf) value=$qpdf ;;
        @port) value=$(free_port) ;;
        @/*) value="$dir/${value#@/}" && mkdir -m 700 "$value" ;;
      esac
      export "$key=$value"
    done
    # A walkthrough that keeps files beside itself gets a folder of its own.
    cd "$dir/cwd"

    echo "-- prepare: $prepare on $database${template:+ (cloned from $template)}"
    if [[ -n $template ]]; then
      # Seeding saved the template's own folders as the media and artifacts
      # roots; this walkthrough keeps its files under its own instance folder.
      instance=${BILIBI_INSTANCE_DIR:-$PWD}
      psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -qc \
        "UPDATE base_settings SET value = jsonb_build_object('local', '$instance/data/media') WHERE key = 'media.disks' AND tenant_id = 0 AND scope_type = 'global';
         UPDATE base_settings SET value = to_jsonb('$instance/data/artifacts'::text) WHERE key = 'artifacts.storage_root' AND tenant_id = 0 AND scope_type = 'global'" ||
        exit 97
    fi
    if [[ -z $template ]]; then
      case "$prepare" in
        none) ;;
        migrate) "$app" migrate ;;
        seed | seed-app) "$app" migrate && "$app" seed-production ;;
        fixture-seed) "$app" migrate && "$fixture" && "$app" seed-production ;;
        operator)
          "$app" migrate && "$fixture" &&
            psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -qc \
              'INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING'
          ;;
        geonames)
          geonames_port=$(free_port)
          "$app" migrate &&
            (cd "$root" && geonames_server "$dir/geonames" "$geonames_port" && echo "$helper" >"$dir/helper.pid") &&
            "$app" geonames-import --base-url "http://127.0.0.1:$geonames_port/dump" \
              --postcodes-url "http://127.0.0.1:$geonames_port/zip" --postcodes MY --cache-dir "$dir/geonames-cache"
          ;;
        *) echo "Unknown prepare '$prepare'" >&2 && exit 2 ;;
      esac || exit 97
    fi
    if [[ $prepare == seed-app ]]; then
      BIND_ADDR="127.0.0.1:$port" "$app" run &
      echo $! >"$dir/helper.pid"
      for _ in $(seq 1 60); do
        (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && break
        sleep 1
      done
    fi

    IFS=';' read -ra runs <<<"$steps"
    last=$((${#runs[@]} - 1))
    for index in "${!runs[@]}"; do
      # Mount, unmount and the checks of what the last step printed.
      case "${runs[$index]}" in
        # Not in a `||` list: set -e would then be off inside the function.
        @mount:*) mount_container "${runs[$index]#@mount:}" "$example" ;;
        @unmount:*) unmount_container "${runs[$index]#@unmount:}" "$example" ;;
        @expect:*)
          if ! grep -qF -- "${runs[$index]#@expect:}" "$dir/step.out"; then
            echo "The last step did not print: ${runs[$index]#@expect:}" >&2
            exit 1
          fi
          echo "-- printed: ${runs[$index]#@expect:}"
          ;;
        @absent:*)
          if grep -qF -- "${runs[$index]#@absent:}" "$dir/step.out"; then
            echo "The last step printed: ${runs[$index]#@absent:}" >&2
            exit 1
          fi
          echo "-- not printed: ${runs[$index]#@absent:}"
          ;;
        *) ;;
      esac
      case "${runs[$index]}" in @mount:* | @unmount:* | @expect:* | @absent:*) continue ;; esac
      argv=()
      for word in ${runs[$index]}; do
        case "$word" in
          -) ;;
          @model) argv+=("$model") ;;
          @/*) argv+=("$dir/${word#@/}") ;;
          *) argv+=("$word") ;;
        esac
      done
      echo "-- step: $example ${argv[*]}"
      mark=$(wc -c <"$log")
      if [[ $kind == serve && $index == "$last" ]]; then
        exec "$program" "${argv[@]}"
      fi
      status=0
      "$program" "${argv[@]}" || status=$?
      # What this step printed, for the checks after it.
      tail -c "+$((mark + 1))" "$log" >"$dir/step.out"
      [[ $status == 0 ]] || exit "$status"
    done
  ) >"$log" 2>&1 &
  pid=$!
  deadline=$((SECONDS + timeout_seconds))
  while ((SECONDS < deadline)); do
    if ! kill -0 "$pid" 2>/dev/null; then
      if wait "$pid"; then
        verdict=pass
      elif [[ $? == 97 ]]; then
        verdict=setup
      else
        verdict=fail
      fi
      break
    fi
    # A serving walkthrough binds only after its proofs passed.
    if [[ $kind == serve ]] && (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
      verdict=pass
      break
    fi
    sleep 1
  done
  [[ -z $verdict ]] && verdict=timeout
  stop_walkthrough
}

# The prepare style whose prepared database a walkthrough clones, or nothing
# when it prepares its own (a style only it uses, or an opt-out).
template_style() {
  local name=$1 prepare=$2
  [[ -n ${WALKTHROUGH_NO_TEMPLATES:-} ]] && return 0
  [[ " ${NO_TEMPLATE[*]} " == *" $name " ]] && return 0
  case $prepare in
    migrate | seed | fixture-seed | operator) echo "$prepare" ;;
    seed-app) echo seed ;;
  esac
}

# The database name of a template: unique to this run, so two runs never share one.
template_name() {
  echo "walkthrough_template_${1//[^a-z0-9]/_}_$$"
}

# Prepares one template database per prepare style this run uses, with exactly
# the commands a walkthrough ran before. run_one then clones it into each
# walkthrough's own database, which keeps every walkthrough isolated.
prepare_templates() {
  local index style template dir port
  for index in "${!template_styles[@]}"; do
    style=${template_styles[$index]}
    template=${prepared_templates[$index]}
    dir="$work/template-$style"
    port=$(free_port)
    mkdir -m 700 "$dir" "$dir/mail" "$dir/cwd"
    step "Prepare the $style template ($template)"
    psql "$admin_url" -v ON_ERROR_STOP=1 -qc "CREATE DATABASE $template"
    set_database_zone "$template"
    (
      export DATABASE_URL="$base_url/$template"
      export APP_ORIGIN="http://127.0.0.1:$port"
      export BILIBI_ENV=development
      [[ -z ${WALKTHROUGH_ZONE:-} ]] || export TZ="$WALKTHROUGH_ZONE" PGTZ="$WALKTHROUGH_ZONE"
      export BILIBI_MAIL_DIR="$dir/mail"
      export BILIBI_SETTINGS_KEY="$template_settings_key"
      export BILIBI_USER_SIGNING_KEY="$template_user_signing_key"
      export BILIBI_MEDIA_SIGNING_KEY="$template_media_signing_key"
      cd "$dir/cwd"
      case "$style" in
        migrate) "$app" migrate ;;
        seed) "$app" migrate && "$app" seed-production ;;
        fixture-seed) "$app" migrate && "$fixture" && "$app" seed-production ;;
        operator)
          "$app" migrate && "$fixture" &&
            psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -qc \
              'INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING'
          ;;
      esac
    ) >"$logs/template-$style.log" 2>&1 || {
      echo "Preparing the $style template failed:" >&2
      tail -n 40 "$logs/template-$style.log" >&2
      return 1
    }
  done
}

failed=()
known=()
fixed=()
passed=0
summary=${GITHUB_STEP_SUMMARY:-/dev/null}
printf '| Walkthrough | Result | Seconds |\n| --- | --- | --- |\n' >>"$summary"

unmounted=()
mounted=()
pairs=()
for entry in "${entries[@]}"; do
  IFS='|' read -r group _ folder example _ <<<"$entry"
  # A mounted composition is built when it is mounted, not before.
  if [[ $group == mounted ]]; then
    mounted+=("$entry")
    continue
  fi
  unmounted+=("$entry")
  [[ " ${pairs[*]} " == *" $folder|$example "* ]] || pairs+=("$folder|$example")
done
# Plan the templates this run needs, then prepare them while the examples
# build: the templates use the already built app and fixture binaries and
# their own databases, so this work overlaps the link work instead of waiting
# for it.
for entry in "${entries[@]}"; do
  IFS='|' read -r _ name _ _ prepare _ <<<"$entry"
  style=$(template_style "$name" "$prepare")
  [[ -n $style ]] || continue
  [[ " ${template_styles[*]} " == *" $style "* ]] && continue
  template_styles+=("$style")
  prepared_templates+=("$(template_name "$style")")
done
if [[ ${#template_styles[@]} -gt 0 ]]; then
  read -r template_settings_key template_user_signing_key template_media_signing_key < <(
    python3 -c 'import secrets; print(*(secrets.token_hex(32) for _ in range(3)))'
  )
  prepare_templates &
  template_job=$!
fi
build_share=0
if [[ ${#unmounted[@]} -gt 0 ]]; then
  step 'Build the walkthroughs'
  started=$SECONDS
  build_examples "${pairs[@]}"
  build_share=$(((SECONDS - started + ${#unmounted[@]} - 1) / ${#unmounted[@]}))
fi
if [[ -n $template_job ]]; then
  if ! wait "$template_job"; then
    echo 'Preparing the template databases failed' >&2
    exit 1
  fi
  template_job=
fi

# Starts a walkthrough beside this script. Its output and its result wait in
# $work until report prints them.
launch() {
  local entry=$1 group name folder example prepare environment steps kind program package
  IFS='|' read -r group name folder example prepare environment steps kind <<<"$entry"
  if [[ $steps == *@model* && ! -f $model ]]; then
    # The model is a 131 MB download from its publisher; its absence says
    # nothing about this repository.
    step "Walkthrough: $name ($folder/examples/$example)"
    echo "::warning title=Walkthrough $name skipped::the pinned language model is not provisioned (WALKTHROUGH_LANGUAGE_MODEL)"
    printf '| %s | skipped: no language model | 0 |\n' "$name" >>"$summary"
    return 0
  fi
  if [[ $group == mounted ]]; then
    # Mounting rebuilds the example in place, from its own package.
    package=$(package_of "$folder")
    program="$target/debug/examples/$example"
    # A step before the first @mount runs the composition with nothing mounted.
    # Nothing built it yet, because a mounted composition is rebuilt when it is mounted.
    if [[ ${steps%%;*} != @mount:* ]]; then
      "${cargo_build[@]}" --locked -p "$package" --example "$example"
    fi
  else
    program=$(program_of "$folder" "$example")
  fi
  # Empty until its first step: its database may not even be created.
  : >"$logs/$name.log"
  (
    trap 'stop_walkthrough; exit 143' TERM
    started=$SECONDS
    run_one "$name" "$example" "$prepare" "$environment" "${steps:--}" "${kind:-}" "$program"
    echo "$verdict $((SECONDS - started))" >"$work/$name.result"
  ) >"$work/$name.out" 2>&1 &
  running[$!]=$entry
}

# Waits for one running walkthrough to end, then prints and counts its result.
report() {
  local worker entry='' group name folder example verdict=setup elapsed=0 recorded issue reason
  while [[ -z $entry ]]; do
    for worker in "${!running[@]}"; do
      kill -0 "$worker" 2>/dev/null && continue
      wait "$worker" || true
      entry=${running[$worker]}
      unset "running[$worker]"
      break
    done
    [[ -n $entry ]] || sleep 1
  done
  IFS='|' read -r group name folder example _ <<<"$entry"
  step "Walkthrough: $name ($folder/examples/$example)"
  cat "$work/$name.out"
  # A worker that ended without a result never got as far as its steps.
  if [[ -f $work/$name.result ]]; then
    read -r verdict elapsed <"$work/$name.result"
  fi
  # CI spreads the next run's walkthroughs over its jobs by these times:
  # the run and its share of the build (a mounted one builds as it runs).
  recorded=$elapsed
  [[ $group == mounted ]] || recorded=$((elapsed + build_share))
  printf '%s\t%s\n' "$name" "$recorded" >>"$logs/seconds.tsv"
  if [[ $group == mounted ]]; then
    # A mount the next walkthrough starts with is kept, so the shared crates
    # are not compiled again; otherwise the next one starts unmounted.
    local keep=0
    if [[ $verdict == pass && -n $next_mount && $(wc -l <"$mounts") == 1 ]] &&
      grep -qxF "$next_mount" "$mounts"; then
      keep=1
    fi
    # Whatever the verdict, the next walkthrough that does not reuse the mount
    # starts unmounted. A checkout that cannot be restored ends the run:
    # nothing after it can be trusted.
    [[ $keep == 1 ]] || restore_checkout || exit 1
    [[ -n ${WALKTHROUGH_KEEP:-} ]] || remove_program "$target/debug/examples/$example" "$example"
  fi
  issue=$(known_issue "$name")
  if [[ $verdict == pass && -n $issue ]]; then
    echo "::error title=Walkthrough $name passes::remove its line from KNOWN_FAILURES in scripts/run-walkthroughs.sh (issue #$issue)"
    echo "PASS $name (${elapsed}s), but it is listed as a known failure: remove it from the known list"
    fixed+=("$name")
    printf '| %s | **passes: remove it from the known list (#%s)** | %s |\n' "$name" "$issue" "$elapsed" >>"$summary"
  elif [[ $verdict == pass ]]; then
    echo "PASS $name (${elapsed}s)"
    passed=$((passed + 1))
    printf '| %s | pass | %s |\n' "$name" "$elapsed" >>"$summary"
  elif [[ -n $issue ]]; then
    echo "::warning title=Walkthrough $name still fails::known failure, issue #$issue ($folder/examples/$example)"
    echo "KNOWN FAILURE $name ($verdict, ${elapsed}s), issue #$issue; last output:"
    tail -n 20 "$logs/$name.log"
    known+=("$name")
    printf '| %s | known failure (#%s) | %s |\n' "$name" "$issue" "$elapsed" >>"$summary"
  else
    case "$verdict" in
      setup) reason='its database could not be prepared' ;;
      timeout) reason="it did not finish in ${timeout_seconds}s" ;;
      *) reason='a step exited unsuccessfully' ;;
    esac
    echo "::error title=Walkthrough $name failed::$folder/examples/$example: $reason"
    echo "FAIL $name ($verdict, ${elapsed}s); last output:"
    tail -n 60 "$logs/$name.log"
    failed+=("$name")
    printf '| %s | **%s** | %s |\n' "$name" "$verdict" "$elapsed" >>"$summary"
  fi
}

for entry in "${unmounted[@]}"; do
  while ((${#running[@]} >= parallel)); do report; done
  launch "$entry"
done
while ((${#running[@]} > 0)); do report; done
index=0
while ((index < ${#mounted[@]})); do
  entry=${mounted[$index]}
  IFS='|' read -r _ _ _ _ _ _ steps _ <<<"$entry"
  next_mount=''
  if ((index + 1 < ${#mounted[@]})); then
    IFS='|' read -r _ _ _ _ _ _ next_steps _ <<<"${mounted[$((index + 1))]}"
    if [[ ${next_steps%%;*} == @mount:* ]]; then
      next_mount=${next_steps%%;*}
      next_mount=${next_mount#@mount:}
    fi
  fi
  reusing_mount=''
  first=${steps%%;*}
  if [[ $first == @mount:* ]] && grep -qxF "${first#@mount:}" "$mounts" 2>/dev/null; then
    reusing_mount=${first#@mount:}
  fi
  launch "$entry"
  while ((${#running[@]} > 0)); do report; done
  index=$((index + 1))
done
if [[ -z ${WALKTHROUGH_KEEP:-} ]]; then
  for pair in "${pairs[@]}"; do
    remove_program "$(program_of "${pair%|*}" "${pair#*|}")" "${pair#*|}"
  done
fi

printf '\n%s passed' "$passed"
[[ ${#known[@]} -gt 0 ]] && printf '; known failures, still failing: %s' "${known[*]}"
printf '\n'
status=0
if [[ ${#fixed[@]} -gt 0 ]]; then
  printf 'Listed as known failures but passing; remove from KNOWN_FAILURES: %s\n' "${fixed[*]}" >&2
  status=1
fi
if [[ ${#failed[@]} -gt 0 ]]; then
  printf 'Failed walkthroughs: %s\nLogs: %s\n' "${failed[*]}" "$logs" >&2
  status=1
fi
restore_checkout || status=1
[[ $status == 0 ]] && rm -rf "$work"
exit $status
