use crate::MODULE;
use bilibi_authz::{
    CapabilityDefinition as C, RoleDefinition, StandingGrant, SystemPrincipalDefinition,
    VocabularyContribution, STANDING_GRANTS, VOCABULARY,
};
use bilibi_database::Error;
use bilibi_grid::{Field, FieldType, GridContribution, Source, TableDecl};
use bilibi_module_registry::contributions::{
    Access, CompanyScope, CredentialPath, Embed, EmbedContext, Method, PageWrites, Pending, Route,
    CREDENTIAL_PATHS, EMBEDS, PAGE_WRITES, ROUTES,
};
use bilibi_module_registry::Contribution;
use bilibi_records::{Holder, RecordKind, RecordOwner};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, ValueType, DEFINITIONS};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Read the activities the reader created, is assigned or is an account
/// guest of, and shared ones on records the reader may view.
pub const VIEW: &str = "core.activity.view";
/// Oversight: read every activity of the tenant, private ones included. No
/// contributed role holds it; an administrator grants it on purpose.
pub const VIEW_ALL: &str = "core.activity.all.view";
/// Create activities, and change, close and delete those the actor created
/// or is assigned.
pub const MANAGE: &str = "core.activity.manage";
/// With `MANAGE`: change, reassign, close and delete anyone's activities the
/// actor may see. Alone it grants nothing.
pub const MANAGE_ALL: &str = "core.activity.all.manage";
/// Record that a queued invitation or guest reminder email ended unsent. Only
/// [`MAIL_MONITOR`] holds it (a standing grant), and it belongs to no role.
pub(crate) const MAIL_SETTLE: &str = "core.activity.mail.settle";
pub(crate) const MAIL_MONITOR: &str = "activity-mail-monitor";
/// What the tenant owner gets: their own work, never everyone's.
const OWNER_CAPABILITIES: &[&str] = &[VIEW, MANAGE];

/// Minutes before a task is due or a call or meeting starts that its
/// assignee is reminded.
pub const REMINDER_MINUTES: &str = "core.activity.reminder_minutes";
/// Whether a reminder is also emailed to the assignee.
pub const REMINDER_EMAIL: &str = "core.activity.reminder_email";

macro_rules! provenance {
    () => {
        $crate::contributions::Provenance {
            module: $crate::MODULE,
            source: file!(),
            line: line!(),
        }
    };
}
pub(crate) use bilibi_module_registry::Provenance;
pub(crate) use provenance;

// `view` and `manage` are the Platform's verbs; `settle` is ours.
inventory::submit! { Contribution::new(VOCABULARY, MODULE, provenance!(), &VocabularyContribution {
    domains: &["core"], verbs: &["settle"],
    capabilities: &[C::tenant(VIEW), C::tenant(VIEW_ALL).with_reach(), C::tenant(MANAGE), C::tenant(MANAGE_ALL).with_reach(), C::tenant(crate::MANAGE_FEEDS), C::tenant(crate::SYSTEM_CREATE).describe("Create activities automatically"), C::tenant(MAIL_SETTLE).describe("Mark failed activity emails")],
    roles: &[RoleDefinition { code: "tenant_owner", name: "Tenant Owner", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: OWNER_CAPABILITIES }, RoleDefinition::staff(OWNER_CAPABILITIES)],
    system_principals: &[SystemPrincipalDefinition { name: MAIL_MONITOR, capabilities: &[MAIL_SETTLE] }],
}) }
inventory::submit! { Contribution::new(STANDING_GRANTS, MAIL_MONITOR, provenance!(), &StandingGrant { principal: MAIL_MONITOR, capabilities: &[MAIL_SETTLE] }) }

inventory::submit! { Contribution::new(DEFINITIONS, REMINDER_MINUTES, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: || json!(15),
    nullable: false, encrypted: false, minimum: Some(0.0), maximum: Some(10080.0), validator: None,
    editor: Some(Editor {
        group: "Activities",
        label: "Remind before (minutes)",
        help: "How long before a task is due, or a call or meeting starts, the assignee gets a reminder in the bell, and by email too when email reminders are on. 0 reminds when it is due.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, REMINDER_EMAIL, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Boolean, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: || json!(false),
    nullable: false, encrypted: false, minimum: None, maximum: None, validator: None,
    editor: Some(Editor {
        group: "Activities",
        label: "Email reminders",
        help: "Also email each reminder to the assignee. The email names the activity and links to it; its notes stay in Bilibi.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }

// The activity event subscribers (CX's customer timeline) read; README,
// Events, documents the payload.
inventory::submit! { Contribution::new(bilibi_events::EVENTS, crate::HAPPENED, provenance!(), &bilibi_events::EventType { version: 2 }) }

const LIST_PATH: &str = "/activities";
pub(crate) const CALENDAR_ADDRESS: &str = "/activities?display=calendar";

// Grid reads with the reader's account as `$2` and no other per-row rule, so
// Reports see only the activities the reader takes part in (`store::MINE`).
// Shared ones on records they may view need the owner's record check, which
// SQL cannot ask; they stay on the record's panel and the filtered list.
static GRID: GridContribution = GridContribution {
    record_fields: &[],
    tables: &[TableDecl::new("activities", "Activities", VIEW,
        Source::tenant("SELECT a.id,CASE WHEN EXISTS (SELECT 1 FROM core_activity_tags t WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id AND t.code='task') THEN 'task' WHEN EXISTS (SELECT 1 FROM core_activity_tags t WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id AND t.code='call') THEN 'call' WHEN EXISTS (SELECT 1 FROM core_activity_tags t WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id AND t.code='meeting') THEN 'meeting' ELSE 'note' END AS kind,(SELECT string_agg(t.code, ', ' ORDER BY t.created_at,t.code) FROM core_activity_tags t WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id) AS tags,a.subject,a.status,a.priority,a.direction,a.starts_at,a.ends_at,a.due_at,a.start_at,a.call_outcome,a.related_kind,a.related_id,a.shared,a.assignee_user_id,a.created_by,a.company_id,a.created_at,a.updated_at,a.closed_at,COALESCE(a.starts_at,a.due_at,a.updated_at) AS at,a.search_vector FROM core_activities a WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND (a.created_by=$2 OR a.assignee_user_id=$2 OR EXISTS (SELECT 1 FROM core_activity_guests g WHERE g.tenant_id=a.tenant_id AND g.activity_id=a.id AND g.guest_user_id=$2))"), "id", &[
            Field::new("id", "ID", FieldType::Integer).protected(),
            Field::choice("kind", "Shape", &["call", "meeting", "task", "note"]).protected(),
            Field::new("tags", "Tags", FieldType::String).picklist(crate::TAGS).protected(),
            Field::new("subject", "Subject", FieldType::String).protected(),
            Field::choice("status", "Status", &["scheduled", "held", "not_held", "canceled", "not_started", "in_progress", "pending_input", "completed", "deferred"]).protected(),
            Field::choice("priority", "Priority", &["high", "medium", "low"]).protected(),
            Field::choice("direction", "Direction", &["inbound", "outbound"]).protected(),
            Field::new("starts_at", "Starts", FieldType::DateTime).protected(),
            Field::new("ends_at", "Ends", FieldType::DateTime).protected(),
            Field::new("due_at", "Due", FieldType::DateTime).protected(),
            Field::new("start_at", "Start", FieldType::DateTime).protected(),
            Field::new("call_outcome", "Call outcome", FieldType::String).protected(),
            Field::new("related_kind", "Related record kind", FieldType::String).protected(),
            Field::new("related_id", "Related record", FieldType::String).protected(),
            Field::new("shared", "Shared", FieldType::Boolean).protected(),
            Field::new("assignee_user_id", "Assignee user ID", FieldType::Integer).protected(),
            Field::new("created_by", "Created by user ID", FieldType::Integer).protected(),
            Field::new("company_id", "Filing company ID", FieldType::Integer).protected(),
            Field::new("created_at", "Created", FieldType::DateTime).protected(),
            Field::new("updated_at", "Updated", FieldType::DateTime).protected(),
            Field::new("closed_at", "Closed", FieldType::DateTime).protected(),
            Field::new("at", "When", FieldType::DateTime).protected(),
            Field::new("search_vector", "Search terms", FieldType::String).hidden(),
        ]).label_field("subject").time_field("starts_at").record_types(&[crate::RECORD]).list_address(LIST_PATH),
        // One row per tag of an activity, so a report can count events per
        // tag (the activities table's `tags` is one text value per event).
        TableDecl::new("activity_tags", "Activity tags", VIEW,
            Source::tenant("SELECT concat(a.id,':',t.code) AS id,a.id AS activity_id,t.code AS tag,a.subject,a.status,a.assignee_user_id,a.company_id,a.starts_at,a.due_at,a.closed_at,a.created_at FROM core_activities a JOIN core_activity_tags t ON t.tenant_id=a.tenant_id AND t.activity_id=a.id WHERE a.tenant_id=$1 AND a.deleted_at IS NULL AND (a.created_by=$2 OR a.assignee_user_id=$2 OR EXISTS (SELECT 1 FROM core_activity_guests g WHERE g.tenant_id=a.tenant_id AND g.activity_id=a.id AND g.guest_user_id=$2))"), "id", &[
                Field::new("id", "ID", FieldType::String).protected(),
                Field::new("activity_id", "Activity ID", FieldType::Integer).protected(),
                Field::new("tag", "Tag", FieldType::String).picklist(crate::TAGS).protected(),
                Field::new("subject", "Subject", FieldType::String).protected(),
                Field::choice("status", "Status", &["scheduled", "held", "not_held", "canceled", "not_started", "in_progress", "pending_input", "completed", "deferred"]).protected(),
                Field::new("assignee_user_id", "Assignee user ID", FieldType::Integer).protected(),
                Field::new("company_id", "Filing company ID", FieldType::Integer).protected(),
                Field::new("starts_at", "Starts", FieldType::DateTime).protected(),
                Field::new("due_at", "Due", FieldType::DateTime).protected(),
                Field::new("closed_at", "Closed", FieldType::DateTime).protected(),
                Field::new("created_at", "Created", FieldType::DateTime).protected(),
            ]).label_field("tag").time_field("starts_at")],
    links: &[],
};
bilibi_grid::contribute!("core/activity", "core/activity.grid", &GRID);

// Global search finds an activity by its subject and by the live name of its
// related record when the reader may view that record, through the same Grid
// source as reports, so only the activities the reader takes part in are
// searched. The subline resolves the related record per reader at render,
// followed by when the activity is (or was last changed).
static SEARCH: bilibi_search::Searchable =
    bilibi_search::Searchable::new("activities", "subject", "search_vector", "/activities/{id}")
        .subtitle(&["at"])
        .related("related_kind", "related_id")
        .normalized()
        .updated("updated_at");
bilibi_search::contribute!("core/activity", "activity.search", &SEARCH);

// Other modules may point at an activity (a timeline line's source): the
// record kind's access check is the facade's visibility rule.
pub struct ActivityRecords;
pub static RECORDS: ActivityRecords = ActivityRecords;
impl RecordOwner for ActivityRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, bilibi_records::Access> {
        Box::pin(async move {
            use bilibi_records::Access as A;
            let Some(id) = id.parse::<i64>().ok().filter(|id| *id > 0) else {
                return Ok(A::NotFound);
            };
            match crate::store::readable_proof(client, scope, id).await {
                Ok(()) => Ok(A::Readable),
                Err(Error::NotFound) => Ok(A::NotFound),
                Err(Error::Forbidden) => Ok(A::Forbidden),
                Err(error) => Err(error),
            }
        })
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
            for raw in ids {
                if let Some(id) = raw.parse::<i64>().ok().filter(|id| *id > 0) {
                    by_id.entry(id).or_default().push(raw.as_str());
                }
            }
            if by_id.is_empty() {
                return Ok(BTreeSet::new());
            }
            let wanted: Vec<i64> = by_id.keys().copied().collect();
            let allowed = crate::store::readable_proof_many(client, scope, &wanted).await?;
            let mut readable = BTreeSet::new();
            for id in allowed {
                if let Some(raws) = by_id.get(&id) {
                    readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
                }
            }
            Ok(readable)
        })
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.authorize_many(client, scope, ids)
    }
}
bilibi_records::declare!(
    "core/activity",
    RecordKind::new("core.activity.activity", "activities", &RECORDS).page("/activities/{id}")
);
// The related record each activity holds, so `referrers` counts activities
// per record.
bilibi_records::holder!(
    "core/activity",
    Holder {
        table: "activities",
        kind_field: "related_kind",
        id_field: "related_id"
    }
);

inventory::submit! { Contribution::new(bilibi_records::DELETION_GUARDS, "core/activity.related", provenance!(), &bilibi_records::DeletionGuard {
    is_used: |client, scope, kind, ids| Box::pin(async move {
        Ok(client.query_opt(
            "SELECT 1 FROM core_activities WHERE tenant_id=$1 AND related_kind=$2 AND related_id=ANY($3) AND deleted_at IS NULL LIMIT 1",
            &[&scope.tenant(), &kind, &ids],
        ).await?.is_some())
    }),
}) }

// Invitations: queued by Send invites, run as the person who sent them
// (`invitations.rs`).

// Pages: the list and the activity's record page.
inventory::submit! { Contribution::new(ROUTES, "core/activity.list", provenance!(), &Route {
    method: Method::Get, path: LIST_PATH, service: crate::web::SERVICE, operation: "list",
    access: Access::Capability(VIEW), framed: true,
    company_scope: CompanyScope::Tenant,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/activity.detail", provenance!(), &Route {
    method: Method::Get, path: "/activities/{id}", service: crate::web::SERVICE, operation: "detail",
    access: Access::Capability(VIEW), framed: true,
    company_scope: CompanyScope::Tenant,
}) }

// The calendar feed: a read-only iCalendar link a person's calendar app
// subscribes to, on the public site. The key in the path is the only
// credential, so the host redacts it from logs and budgets each sender; the
// owner proves the person and their rights on every read (`feed.rs`).
// Calendar services fetch every subscriber's feed from a few addresses, so
// the budget is sized for them.
inventory::submit! { Contribution::new(CREDENTIAL_PATHS, "core/activity.feed", provenance!(), &CredentialPath { path: crate::FEED_PATH }) }
inventory::submit! { Contribution::new(bilibi_public::PUBLIC_LINKS, "core/activity.feed", provenance!(), &bilibi_public::PublicLink {
    method: Method::Get, path: crate::FEED_PATH, service: crate::FEED_SERVICE, operation: "feed",
    budget: bilibi_public::SenderBudget { per_minute: 600, per_hour: 10_000 },
}) }
// The person's own page for it, among their settings.
inventory::submit! { Contribution::new(ROUTES, "core/activity.feed_settings", provenance!(), &Route {
    method: Method::Get, path: "/settings/calendar-feed", service: crate::web::SERVICE, operation: "feed",
    access: Access::Capability(VIEW), framed: true,
    company_scope: CompanyScope::Tenant,
}) }

bilibi_menu::contribute!(
    "core/activity",
    bilibi_menu::MenuItem::page("core.activity", "Calendar", CALENDAR_ADDRESS)
        .under("core")
        .icon("calendar")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(40)
);

// Activities panels on the Core company and person pages, and the generic
// panel any record page renders for its own kind. The hosts discover them by
// kind and pass the record's ID; they never import this module.
inventory::submit! { Contribution::new(EMBEDS, "core/activity.company", provenance!(), &Embed {
    slot: "company.activities", context: EmbedContext::Record { kind: "core/company" },
    service: crate::web::SERVICE, operation: "company",
    access: Access::Capability(VIEW),
}) }
inventory::submit! { Contribution::new(EMBEDS, "core/activity.person", provenance!(), &Embed {
    slot: "core/activity.person", context: EmbedContext::Record { kind: "core/person" },
    service: crate::web::SERVICE, operation: "person",
    access: Access::Capability(VIEW),
}) }
inventory::submit! { Contribution::new(EMBEDS, "core/activity.record", provenance!(), &Embed {
    slot: "record.activities", context: EmbedContext::Record { kind: "*" },
    service: crate::web::SERVICE, operation: "record",
    access: Access::Capability(VIEW),
}) }

// Home: the person's own open tasks and planned calls and meetings. The
// capability offers the panel; the read still checks `core.activity.view`.
inventory::submit! { Contribution::new(EMBEDS, "core/activity.dashboard-my-work", provenance!(), &Embed {
    slot: "dashboard.my-work", context: EmbedContext::Dashboard,
    service: crate::web::SERVICE, operation: "my_work", access: Access::SignedIn,
}) }
bilibi_dashboard::contribute!(
    "core/activity",
    bilibi_dashboard::Widget::new("my-work", "My work", "core/activity.dashboard-my-work")
        .order(5)
        .requires(VIEW)
        .refresh(60_000)
);

// Every write on the pages and panels calls the contract agents use (ADR 01).
inventory::submit! { Contribution::new(PAGE_WRITES, "core/activity.pages", provenance!(), &PageWrites {
    service: crate::web::SERVICE,
    contracts: &[
        // One event form saves as whichever shape its tags make.
        ("save_event", "core.activity.create"),
        // The calendar's compact draft saves the same event.
        ("slot_save", "core.activity.create"),
        ("make_link", "core.activity.create_feed_key"),
        ("replace_link", "core.activity.create_feed_key"),
        ("revoke_link", "core.activity.revoke_feed_key"),
        ("respond", "core.activity.respond"),
        ("pick_guest", "core.activity.add_guest"),
        ("add_guest_email", "core.activity.add_guest"),
        ("remove_guest", "core.activity.remove_guest"),
        ("send_invites", "core.activity.send_invites"),
        ("create_person", "core.activity.create_person_guest"),
        ("save_reminder_defaults", "core.activity.set_reminder_defaults"),
        ("save_field", "core.activity.update"),
        ("reopen", "core.activity.update"),
        // Adding a tag to the form's own list goes through Picklists' create.
        ("tag_create", "base.picklists.value.create"),
        ("pick_related", "core.activity.update"),
        ("clear_related", "core.activity.update"),
        ("close", "core.activity.close"),
        ("close_and_new", "core.activity.close"),
        ("delete", "core.activity.delete"),
        ("update_series", "core.activity.update_series"),
        ("delete_series", "core.activity.delete_series"),
        // Delete on an occurrence asks which: "only this one" is the plain delete.
        ("delete_series", "core.activity.delete"),
        // The calendar's drag, resize and Move dialog reschedule through
        // the same change contract.
        (bilibi_ui::calendar::MOVE, "core.activity.update"),
        (bilibi_ui::calendar::MOVE_SUBMIT, "core.activity.update"),
        // The status tiles' drop and Move dialog set a task's status through it too.
        (bilibi_ui::board::MOVE, "core.activity.update"),
        (bilibi_ui::board::MOVE_SUBMIT, "core.activity.update"),
    ],
    pending: Pending::None,
}) }

// Bounds only; each tenant explicitly grants the watchers principal this key.
inventory::submit! { Contribution::new(bilibi_authz::OFFERED_CAPABILITIES, "watchers:core/activity", provenance!(), &bilibi_authz::OfferedCapabilities {
    principal: "watchers", capabilities: &[crate::SYSTEM_CREATE],
}) }
