//! Tasks, calls, meetings and notes on any record (`core/activity`), and their reminders (ADR 24).
//! Related records use `base/records` references; see `README.md`.
mod agent_availability;
mod agent_feed;
mod agent_operations;
mod agent_reminders;
mod contributions;
mod diary;
mod feed;
mod follow_up;
mod guest_person;
mod guest_reminders;
mod history;
mod ics;
mod imminent;
mod invitations;
mod invite_operations;
mod invite_plan;
mod lists;
mod model;
mod related_tasks;
mod reminder_defaults;
mod reminders;
mod series;
mod store;
mod web;
mod wording;

use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_events::Events;
use bilibi_module_registry::{
    contributions::{Seed, SeedAction, SeedMode, SEEDS},
    Contribution, Layer, Module, Service,
};
use bilibi_principal_directory::PrincipalDirectory;
use bilibi_records::Records;
use bilibi_tenancy::{Authentication, ReadClient, Scope};
use std::sync::{Arc, OnceLock};

pub use bilibi_records::Reference;
pub use contributions::{MANAGE, MANAGE_ALL, VIEW, VIEW_ALL};

bilibi_user::declare_staff_assignment!("core/activity", bilibi_user::StaffAssignment::new(MANAGE));
pub use feed::{
    FeedKey, FeedKeyPage, FeedKeyQuery, FeedKeySort, FEED_PATH, FEED_RECORD, STEP_UP_FEED_KEY,
};
pub use follow_up::{FollowUp, FollowUpCheck};
pub use imminent::IMMINENT_HOURS;
pub use invitations::{GateFuture, InvitationGate, Invitee, INVITATION_GATES, REFERENCE_KIND};
pub use invite_plan::{
    AttemptStatus, InvitationSend, InviteAttempt, InviteChannel, InviteMessage, Invites,
    PreparedGuest, PreparedInvites, ReviewedRecipient, SendInvitesInput,
};
pub use lists::{DayCount, MyWork};
pub(crate) use model::FieldError;
pub use model::{
    Common, Direction, Draft, EventInput, Guest, Patch, Priority, Response, Shape, Status,
    MAX_GUESTS, MAX_REMINDERS, MAX_REMINDER_MINUTES, MAX_TAGS,
};
pub use related_tasks::{RelatedTaskDetails, RelatedTaskState};
pub use reminder_defaults::{ReminderDefaults, DEFAULT_EMAIL, DEFAULT_MINUTES};
pub use series::{
    weekday, weekday_code, Apply, Frequency, Repeat, Series, MAX_OCCURRENCES, WEEKDAYS,
};

pub use store::{Availability, Diary, DiaryEntry};

pub const MODULE: &str = "core/activity";
pub const SERVICE: &str = "core/activity.activities";
/// The audit kind of an activity and its `base/records` kind.
pub const RECORD: &str = "core.activity.activity";
/// The audit kind of a guest row.
pub const GUEST_RECORD: &str = "core.activity.guest";
/// The audit kind of one tag membership on an activity.
pub const TAG_RECORD: &str = "core.activity.tag";
/// The audit kind of a repeating series' rule.
pub const SERIES_RECORD: &str = "core.activity.series";
/// Activities one calendar read returns at most (500 drawn).
pub const CALENDAR_LIMIT: i64 = 501;
/// Minutes a task spans from its due time on the calendar and in the feed.
pub(crate) const TASK_MINUTES: i64 = 30;
/// The event a shared activity that has happened records (README, Events).
pub const HAPPENED: &str = "core/activity.happened";
/// Revoke anyone's calendar feed key and see who has one (an administrator;
/// no contributed role holds it).
pub const MANAGE_FEEDS: &str = "core.activity.feed.manage";
/// The feed's public link service (`core/activity.feed`).
pub const FEED_SERVICE: &str = "core/activity.feed";
/// Named background principal permission to create a task for an originating account.
pub const SYSTEM_CREATE: &str = "core.activity.system.create";

pub struct SystemTaskInput {
    pub company: bilibi_party_ids::OrganisationId,
    pub originating_user: i64,
    pub task: EventInput,
}

/// One event a named system principal creates for an originating account.
/// The event's tags decide its shape, exactly as for a person.
pub struct SystemEventInput {
    pub company: bilibi_party_ids::OrganisationId,
    pub originating_user: i64,
    pub event: EventInput,
}

/// A verified call event a named system principal creates for an originating
/// account: the locked `call` tag, its direction and outcome, and times that
/// a held call has already ended by.
pub struct SystemCallInput {
    pub company: bilibi_party_ids::OrganisationId,
    pub originating_user: i64,
    pub common: Common,
    pub starts_at: jiff::Timestamp,
    pub ends_at: jiff::Timestamp,
    /// Whether the call happened (held) or is planned (scheduled).
    pub held: bool,
    pub outcome: Option<String>,
    pub direction: Direction,
}

/// Base Records, for the shared-activity rule inside `base/records`' own
/// access check of an activity, which has no facade to reach.
static RECORDS: OnceLock<Arc<Records>> = OnceLock::new();
pub(crate) fn records() -> Result<&'static Records> {
    RECORDS.get().map(Arc::as_ref).ok_or(Error::Internal)
}

/// One activity as stored.
#[derive(Clone, Debug)]
pub struct Activity {
    pub id: i64,
    /// The filing company: the creator's company. It grants no access.
    pub company_id: i64,
    pub title: String,
    pub status: Option<Status>,
    previous_open_status: Option<Status>,
    pub priority: Option<Priority>,
    pub direction: Option<Direction>,
    pub starts_at: Option<jiff::Timestamp>,
    pub ends_at: Option<jiff::Timestamp>,
    pub due_at: Option<jiff::Timestamp>,
    pub start_at: Option<jiff::Timestamp>,
    pub location: Option<String>,
    pub join_url: Option<String>,
    pub meeting_type: Option<String>,
    pub outcome: Option<String>,
    pub description: Option<String>,
    pub internal_notes: Option<String>,
    pub related: Option<Reference>,
    /// Readers of the related record may see it too.
    pub shared: bool,
    pub assignee_user_id: i64,
    pub created_by: i64,
    pub created_at: jiff::Timestamp,
    pub updated_at: jiff::Timestamp,
    pub closed_at: Option<jiff::Timestamp>,
    /// When the assignee was reminded; cleared when the time it is due moves.
    pub reminded_at: Option<jiff::Timestamp>,
    /// The repeating series it is an occurrence of, and its number there.
    pub series_id: Option<i64>,
    pub series_index: Option<i16>,
    /// Minutes before it starts or is due that its reminders go out; `None`
    /// follows the creator's default and then the tenant setting.
    pub reminder_minutes: Option<Vec<i32>>,
    /// Whether each reminder is also emailed; `None` follows the tenant
    /// setting.
    pub reminder_email: Option<bool>,
    /// The tags it carries, in the order they were added: Base Picklists
    /// stable codes (`core.activity.tags`).
    pub tags: Vec<String>,
    pub version: i64,
}
impl Activity {
    /// What it is, read from its tags.
    pub fn shape(&self) -> Shape {
        Shape::of(&self.tags)
    }
    pub fn is_closed(&self) -> bool {
        self.closed_at.is_some()
    }
    fn reopen_status(&self) -> Option<Status> {
        let shape = self.shape();
        self.previous_open_status
            .filter(|status| shape.statuses().contains(status))
            .or_else(|| shape.opening())
    }
    /// When it happens or is due: the start of a call or meeting, a task's
    /// due date, else when it was logged.
    pub fn when(&self) -> jiff::Timestamp {
        self.starts_at.or(self.due_at).unwrap_or(self.created_at)
    }
    /// Its values as a draft, with no guests.
    pub fn draft(&self) -> Draft {
        Draft {
            title: self.title.clone(),
            status: self.status,
            priority: self.priority,
            direction: self.direction,
            starts_at: self.starts_at,
            ends_at: self.ends_at,
            due_at: self.due_at,
            start_at: self.start_at,
            outcome: self.outcome.clone(),
            location: self.location.clone(),
            join_url: self.join_url.clone(),
            meeting_type: self.meeting_type.clone(),
            description: self.description.clone(),
            internal_notes: self.internal_notes.clone(),
            related: self.related.clone(),
            shared: self.shared,
            assignee: Some(self.assignee_user_id),
            guests: Vec::new(),
            reminder_minutes: self.reminder_minutes.clone(),
            reminder_email: self.reminder_email,
            tags: self.tags.clone(),
            company: Some(self.company_id),
        }
    }
}

/// Open (calls, meetings and tasks still to do), closed (closed ones and
/// notes, which record something that happened), or both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Open,
    Closed,
    All,
}

/// Whose activities a list shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mine {
    /// Every activity the reader may see.
    #[default]
    Any,
    /// Assigned to the reader.
    Assignee,
    /// The reader is a guest.
    Guest,
    /// The reader takes part: creator, assignee or account guest. Never the
    /// oversight set of `core.activity.all.view` (the calendar feed).
    TakingPart,
    /// Open tasks, calls and meetings assigned to the reader, or calls and
    /// meetings they are an account guest of and have not declined. Listed
    /// from the moment they exist, not after a reminder.
    Todo,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    When,
    /// Nearest to this instant first, before or after it (the calendar feed).
    Nearest(jiff::Timestamp),
    Title,
    Status,
    Created,
}

/// A page of the reader's activities. `page` counts from 1.
#[derive(Clone, Debug)]
pub struct Filter {
    pub search: String,
    pub kind: Option<Shape>,
    pub state: State,
    pub mine: Mine,
    /// Related to this record; for a person, also where they are a guest.
    /// Shared activities on it count only when the reader may view it
    /// (`base/records.check`, which `list` asks).
    pub related: Option<Reference>,
    /// Calls and meetings that overlap this half-open range, and tasks due
    /// in it (a calendar). The page may then hold up to `CALENDAR_LIMIT`.
    pub between: Option<(jiff::Timestamp, jiff::Timestamp)>,
    /// The occurrences of one repeating series.
    pub series: Option<i64>,
    /// Only activities carrying this tag code.
    pub tag: Option<String>,
    /// Exclude activities carrying this tag code.
    pub exclude_tag: Option<String>,
    pub sort: Sort,
    pub descending: bool,
    pub page: i64,
    pub page_size: i64,
}
impl Default for Filter {
    fn default() -> Self {
        Self {
            search: String::new(),
            kind: None,
            state: State::Open,
            mine: Mine::Any,
            related: None,
            between: None,
            series: None,
            tag: None,
            exclude_tag: None,
            sort: Sort::When,
            descending: false,
            page: 1,
            page_size: 25,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Page {
    pub entries: Vec<Activity>,
    pub total: i64,
}

/// A guest of an activity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestRow {
    pub id: i64,
    pub user_id: Option<i64>,
    pub person: Option<bilibi_party_ids::PersonId>,
    pub email: Option<String>,
    /// `creator`, `assignee`, `related` or `invited`.
    pub role: String,
    /// `none`, `accepted`, `declined` or `tentative`.
    pub response: String,
    /// The current invitation request time, which can return to an earlier
    /// accepted request when a resend ends unsent.
    pub invited_at: Option<jiff::Timestamp>,
    /// When the mail transport accepted the recorded invitation email.
    pub invite_sent_at: Option<jiff::Timestamp>,
    /// The request time of the recorded acceptance, when known.
    pub invite_sent_for_at: Option<jiff::Timestamp>,
}

pub type WriteResult<T> = std::result::Result<T, WriteError>;
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("The activity could not be found.")]
    NotFound,
    #[error("You do not have permission to change this activity. Ask your administrator if you need access.")]
    Forbidden,
    #[error("Someone else changed this. Reload and try again.")]
    Stale,
    #[error("This activity is already done.")]
    AlreadyClosed,
    #[error("The assignee takes part until the activity is reassigned.")]
    AssigneeNotRemovable,
    #[error("Invalid input")]
    Invalid(Vec<FieldError>),
    #[error(transparent)]
    Access(#[from] Error),
}

/// The `core/activity` facade. Every call refreshes the scope and checks its
/// capability; no call takes a tenant or an actor from input.
pub struct Activities {
    authentication: Arc<Authentication>,
    records: Arc<Records>,
    directory: Arc<PrincipalDirectory>,
    events: Arc<Events>,
    notifications: Arc<bilibi_notifications::NotificationBoundary>,
    queue: Arc<bilibi_queue::Queue>,
    /// Whether the reminder sweep can run in a tenant (`Schedule::runs_here`).
    schedule: Arc<bilibi_schedule::Schedule>,
    calendars: Arc<bilibi_work_calendar::WorkCalendars>,
    settings: Arc<bilibi_settings::Settings>,
    templates: Arc<bilibi_templates::Templates>,
    step_up: Arc<bilibi_step_up::StepUp>,
    people: Arc<bilibi_person::PersonService>,
    /// The public site, whose primary hostname a feed link names.
    public: Arc<bilibi_public::Public>,
    /// The tenant's tag vocabulary (`TAGS`).
    picklists: Arc<bilibi_picklists::PickLists>,
    changes: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
}
impl Activities {
    pub(crate) fn subscribe(&self) -> bilibi_ui::page::Subscription {
        bilibi_ui::page::Subscription {
            receiver: self.changes.subscribe(),
        }
    }
    pub(crate) fn changes(&self) -> tokio::sync::broadcast::Sender<bilibi_ui::page::Change> {
        self.changes.clone()
    }
    async fn fresh(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Scope> {
        self.authentication.reprove(client, scope).await
    }
    pub(crate) fn records(&self) -> &Records {
        &self.records
    }
    fn store(&self) -> store::Store<'_> {
        store::Store {
            records: &self.records,
            directory: &self.directory,
            authentication: &self.authentication,
            events: &self.events,
            notifications: &self.notifications,
            queue: &self.queue,
            calendars: &self.calendars,
            settings: &self.settings,
            templates: &self.templates,
            people: &self.people,
            picklists: &self.picklists,
        }
    }

    /// One activity the reader may see. `NotFound` when there is none in the
    /// tenant; `Forbidden` when it is not the reader's to see.
    pub async fn get(&self, db: &Db, scope: &Scope, id: i64) -> Result<Activity> {
        self.get_on(&**db.get().await?, scope, id).await
    }
    /// [`Activities::get`] on the caller's connection or transaction, for a
    /// module that reads an activity inside its own write (ADR 38).
    pub async fn get_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Activity> {
        let scope = self.fresh(client, scope).await?;
        store::get(client, &scope, id).await
    }
    /// Whether the reminder sweep can run in `tenant`
    /// (`Schedule::runs_here`). The bell's To do does not wait for this.
    /// Whether the site's activity reminder sweep can run in `tenant`.
    pub async fn site_reminders_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        tenant: i64,
    ) -> Result<bool> {
        self.schedule
            .runs_here(client, reminders::DEFINITION, tenant)
            .await
    }
    /// Batch-inspects tasks linked to another module's records on the caller's
    /// connection, returning link integrity, caller visibility, current
    /// assignee, due time and whether alerts can run.
    pub async fn related_tasks_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        items: &[(i64, Reference)],
    ) -> Result<std::collections::HashMap<i64, RelatedTaskState>> {
        related_tasks::inspect(client, scope, &self.settings, &self.schedule, items).await
    }
    /// Whether the caller's own reminder defaults (or the tenant setting) would
    /// give a newly created task at least one alert offset.
    pub async fn new_task_offsets_on(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<Vec<i32>> {
        let defaults = reminder_defaults::read(&self.settings, client, scope).await?;
        if let Some(minutes) = defaults.minutes {
            return Ok(minutes);
        }
        let lead = self
            .settings
            .get(
                client,
                scope,
                bilibi_settings::Target::Tenant,
                contributions::REMINDER_MINUTES,
            )
            .await?
            .value
            .as_i64()
            .and_then(|minutes| i32::try_from(minutes).ok())
            .filter(|minutes| *minutes >= 0)
            .unwrap_or(15);
        Ok(vec![lead])
    }
    /// The guests of an activity the reader may see.
    pub async fn guests(&self, db: &Db, scope: &Scope, id: i64) -> Result<Vec<GuestRow>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        store::get(&**client, &scope, id).await?;
        store::guests(&**client, &scope, id).await
    }
    /// The guests' email addresses the reader may use, by guest id: an
    /// address guest's own, a person's as Core Person lets the reader read
    /// it. Account guests are told in the bell and have none.
    pub async fn guest_emails(
        &self,
        db: &Db,
        scope: &Scope,
        guests: &[GuestRow],
    ) -> Result<std::collections::HashMap<i64, String>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        invitations::guest_emails(&**client, &scope, guests).await
    }
    /// The unsaved copy of a closed activity Mark done and create new offers:
    /// its values, related record and guests, with the status reset.
    pub async fn follow_up(&self, db: &Db, scope: &Scope, id: i64) -> Result<Draft> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        let activity = store::get(&**client, &scope, id).await?;
        store::follow_up(&**client, &scope, &activity).await
    }
    /// Whether the reader may create activities.
    pub async fn may_create(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        store::may_create(&**client, scope).await
    }
    /// Whether the reader may change anyone's activities they can see
    /// (`core.activity.manage` with `core.activity.all.manage` reaching all
    /// of them), so a page with many rows asks once. With "my team's" reach
    /// each activity's own page decides.
    pub async fn may_edit_all(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        Ok(store::may_create(&**client, scope).await?
            && bilibi_authz::reach_proof(&**client, scope, MANAGE_ALL).await?
                == Some(bilibi_authz::Reach::All))
    }
    /// The dates from `first` to `last` (at most 731 days) as the work
    /// calendar of the reader's company resolves them; empty when the
    /// company has no default work calendar.
    pub async fn work_days(
        &self,
        db: &Db,
        scope: &Scope,
        first: jiff::civil::Date,
        last: jiff::civil::Date,
    ) -> Result<Vec<bilibi_work_calendar::Day>> {
        let Some(company) = scope.current_company().or(scope.actor().organisation()) else {
            return Ok(Vec::new());
        };
        match self.calendars.default_for(db, scope, company).await? {
            Some(code) => self.calendars.days(db, scope, &code, first, last).await,
            None => Ok(Vec::new()),
        }
    }
    /// Whether the reader may change, close or delete `activity`.
    pub async fn may_edit(&self, db: &Db, scope: &Scope, activity: &Activity) -> Result<bool> {
        self.may_edit_on(&**db.get().await?, scope, activity).await
    }
    /// [`Activities::may_edit`] on the caller's connection or transaction.
    pub async fn may_edit_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        activity: &Activity,
    ) -> Result<bool> {
        store::may_edit(client, scope, activity).await
    }

    /// The checks a create makes, with no write, on the client a plan hands
    /// its preview: the validated draft with its assignee and records
    /// resolved.
    pub async fn preview_create(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        draft: &Draft,
    ) -> WriteResult<Draft> {
        self.store().prepare_create(client, scope, draft).await
    }
    /// Creates `draft` in the caller's mutation transaction: the creator and
    /// the assignee become guests, and so does a related person. A shared
    /// held call, completed task or note records `core/activity.happened`.
    pub async fn create(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        draft: &Draft,
    ) -> WriteResult<Activity> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().create(tx, &scope, draft).await
    }
    /// Creates a follow-up task inside the caller's transaction as a named system principal.
    pub async fn create_system_task(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: SystemTaskInput,
    ) -> WriteResult<Activity> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().create_system_task(tx, &scope, input).await
    }
    /// Creates one event, its shape from its tags, as a named system principal.
    pub async fn create_system_event(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: SystemEventInput,
    ) -> WriteResult<Activity> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().create_system_event(tx, &scope, input).await
    }
    /// Creates a verified call event (the locked `call` tag, direction,
    /// outcome and times) as a named system principal.
    pub async fn create_system_call(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: SystemCallInput,
    ) -> WriteResult<Activity> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().create_system_call(tx, &scope, input).await
    }
    /// What `update` would store, with no write.
    pub async fn preview_update(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
        patch: &Patch,
    ) -> WriteResult<(Activity, Draft)> {
        self.store()
            .prepare_update(client, scope, id, version, patch)
            .await
    }
    /// Changes the fields `patch` names, fenced on `version`. A shared
    /// activity that has now happened, or one that has happened and is now
    /// shared, records `core/activity.happened`.
    pub async fn update(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        patch: &Patch,
    ) -> WriteResult<Activity> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().update(tx, &scope, id, version, patch).await
    }
    /// The activity Close would close, with no write.
    pub async fn preview_close(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> WriteResult<Activity> {
        store::prepare_close(client, scope, id, version).await
    }
    /// Calls and meetings to held, tasks to completed; a shared one records
    /// `core/activity.happened`. Refused when already done, and for a note.
    pub async fn close(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> WriteResult<Activity> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().close(tx, &scope, id, version).await
    }
    /// Closes the activity and returns an unsaved copy: the same values,
    /// related record and guests, with the status reset.
    pub async fn close_and_create_new(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> WriteResult<(Activity, Draft)> {
        let scope = self.fresh(tx.sql(), scope).await?;
        let closed = self.store().close(tx, &scope, id, version).await?;
        let copy = store::follow_up(tx.sql(), &scope, &closed).await?;
        Ok((closed, copy))
    }
    /// The activity Delete would remove, with no write.
    pub async fn preview_delete(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> WriteResult<Activity> {
        store::prepare_delete(client, scope, id, version).await
    }
    /// Removes task `id` when it is still about `related`, whoever created
    /// or owns it, in the caller's transaction. For the owner of `related`
    /// (Core Document's expiry reminder): call it after the owner's own
    /// authorization. A task already gone or about another record is left
    /// alone; cleanup that fails is an error, never ignored.
    pub async fn delete_related(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        related: &Reference,
    ) -> WriteResult<()> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().delete_related(tx, &scope, id, related).await
    }
    /// Removes the activity (soft delete), fenced on `version`.
    pub async fn delete(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> WriteResult<()> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().delete(tx, &scope, id, version).await
    }
    /// The checks `add_guest` makes, with no write.
    pub async fn preview_add_guest(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        guest: &Guest,
    ) -> WriteResult<(Activity, Guest)> {
        self.store()
            .prepare_add_guest(client, scope, id, guest)
            .await
    }
    /// Invites an account, a person the actor may view, or an email address
    /// to an activity the actor may change. Guest changes name no version and
    /// leave the activity's as it was.
    pub async fn add_guest(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        guest: &Guest,
    ) -> WriteResult<GuestRow> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().add_guest(tx, &scope, id, guest).await
    }
    /// The guest `remove_guest` would remove, with no write.
    pub async fn preview_remove_guest(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        guest: i64,
    ) -> WriteResult<(Activity, GuestRow)> {
        self.store()
            .prepare_remove_guest(client, scope, id, guest)
            .await
    }
    /// Removes a guest; the assignee stays until the activity is
    /// reassigned (`AssigneeNotRemovable`).
    pub async fn remove_guest(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        guest: i64,
    ) -> WriteResult<GuestRow> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().remove_guest(tx, &scope, id, guest).await
    }
    /// The guest whose answer `respond` would record, with no write.
    pub async fn preview_respond(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        guest: i64,
    ) -> WriteResult<(Activity, GuestRow)> {
        store::prepare_respond(client, scope, id, guest).await
    }
    /// Records a guest's answer. An account guest answers for themselves
    /// with `core.activity.view`; anyone else's answer needs the right to
    /// change the activity.
    pub async fn respond(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        guest: i64,
        response: Response,
    ) -> WriteResult<GuestRow> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().respond(tx, &scope, id, guest, response).await
    }
    /// Prepares the exact invitation message, per-recipient destinations,
    /// defaults and fingerprints for `id`, without writing.
    pub async fn prepare_invites(
        &self,
        db: &Db,
        scope: &Scope,
        id: i64,
        guest_ids: Option<&[i64]>,
    ) -> WriteResult<PreparedInvites> {
        let client = db.get().await.map_err(Error::from)?;
        let scope = self.fresh(&**client, scope).await?;
        self.store()
            .prepare_invites(&**client, &scope, id, guest_ids)
            .await
    }
    /// Latest recorded invitation attempt per guest for `id`.
    pub async fn latest_invitation_attempts(
        &self,
        db: &Db,
        scope: &Scope,
        id: i64,
    ) -> Result<std::collections::HashMap<i64, InviteAttempt>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        store::get(&**client, &scope, id).await?;
        invite_plan::latest_attempts_on(&**client, &scope, id).await
    }
    /// Reads one invitation send and every per-guest attempt belonging to it.
    pub async fn invitation_send(
        &self,
        db: &Db,
        scope: &Scope,
        send_id: i64,
    ) -> Result<InvitationSend> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        invite_plan::send_by_id_on(&**client, &scope, send_id).await
    }
    /// Who Send invites would reach, with no write.
    pub async fn preview_send_invites(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        input: &SendInvitesInput,
    ) -> WriteResult<Invites> {
        self.store()
            .prepare_send_invites(client, scope, id, input)
            .await
    }
    /// Notifies eligible account guests in the bell and queues an approved
    /// invitation snapshot for other selected guests with a usable address.
    pub async fn send_invites(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        input: &SendInvitesInput,
    ) -> WriteResult<Invites> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().send_invites(tx, &scope, id, input).await
    }
    /// The checks `create_person_guest` makes, with no write: the activity,
    /// the address guest and the person that would be created.
    pub async fn preview_create_person_guest(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        guest_id: i64,
        name: &str,
    ) -> WriteResult<(Activity, GuestRow, bilibi_person::PersonInput)> {
        self.store()
            .prepare_person_guest(client, scope, id, guest_id, name)
            .await
    }
    /// Creates a Core person named `name` with an email-address guest's
    /// address, and makes the guest that person instead of the address, in the
    /// caller's transaction and under the actor's right to create people.
    /// Refused when a person with that address exists: pick them instead.
    pub async fn create_person_guest(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        guest_id: i64,
        name: &str,
    ) -> WriteResult<GuestRow> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .create_person_guest(tx, &scope, id, guest_id, name)
            .await
    }
    /// Whether an email-address guest matches no Core person the reader may
    /// find, so the panel may offer to create one. `false` when the reader
    /// may not create people or look for a match.
    pub async fn may_create_person_for(&self, db: &Db, scope: &Scope, email: &str) -> Result<bool> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        let probe = bilibi_person::PersonInput {
            name: "Guest".into(),
            kind: bilibi_person::PersonKind::Human,
            email: Some(email.to_owned()),
            phone: None,
        };
        if bilibi_person::preview_person(&**client, &scope, &probe)
            .await
            .is_err()
        {
            return Ok(false);
        }
        let found = self
            .people
            .match_contact_in(
                &**client,
                &scope,
                &bilibi_person::ContactAddress::Email(email.to_owned()),
                1,
            )
            .await;
        Ok(matches!(found, Ok(m) if m.entries.is_empty() && m.complete()))
    }
    /// The reader's own reminder defaults ([`ReminderDefaults`]).
    pub async fn reminder_defaults(&self, db: &Db, scope: &Scope) -> Result<ReminderDefaults> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        reminder_defaults::may_read(&**client, &scope).await?;
        reminder_defaults::read(&self.settings, &**client, &scope).await
    }
    /// The checks `set_reminder_defaults` makes, with no write.
    pub async fn preview_set_reminder_defaults(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        defaults: &ReminderDefaults,
    ) -> WriteResult<ReminderDefaults> {
        reminder_defaults::prepare(client, scope, defaults).await
    }
    /// Stores the reader's reminder defaults in the caller's transaction:
    /// the offsets and email choice their new activities start with. Unset
    /// ones follow the tenant. Existing activities keep their own.
    pub async fn set_reminder_defaults(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        defaults: &ReminderDefaults,
    ) -> WriteResult<ReminderDefaults> {
        let scope = self.fresh(tx.sql(), scope).await?;
        reminder_defaults::write(&self.settings, tx, &scope, defaults).await
    }
    /// The repeating series `activity` is an occurrence of, with its rule
    /// and how many occurrences are still live. The caller read `activity`
    /// under the visibility rule.
    pub async fn series(
        &self,
        db: &Db,
        scope: &Scope,
        activity: &Activity,
    ) -> Result<Option<Series>> {
        let Some(id) = activity.series_id else {
            return Ok(None);
        };
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        store::repeating::series(&**client, &scope, id)
            .await
            .map(Some)
    }
    /// The checks a repeating create makes, with no write: the validated
    /// draft and one draft per occurrence.
    pub async fn preview_create_series(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        draft: &Draft,
        repeat: &Repeat,
    ) -> WriteResult<(Draft, Vec<Draft>)> {
        let plan = self
            .store()
            .prepare_series(client, scope, draft, repeat)
            .await?;
        Ok((plan.draft, plan.occurrences))
    }
    /// Creates a repeating call, meeting or task in the caller's mutation
    /// transaction: the series' rule and one activity per occurrence, each
    /// with the same guests and its own status and reminder. Returns the
    /// occurrences in order.
    pub async fn create_series(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        draft: &Draft,
        repeat: &Repeat,
    ) -> WriteResult<Vec<Activity>> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().create_series(tx, &scope, draft, repeat).await
    }
    /// What `update_series` would store, with no write: each occurrence it
    /// reaches before and after.
    pub async fn preview_update_series(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
        apply: Apply,
        patch: &Patch,
    ) -> WriteResult<Vec<(Activity, Draft)>> {
        let plans = self
            .store()
            .prepare_update_series(client, scope, id, version, apply, patch)
            .await?;
        let mut changes = Vec::with_capacity(plans.len());
        for (member, patch) in plans {
            changes.push(
                self.store()
                    .prepare_update(client, scope, member.id, member.version, &patch)
                    .await?,
            );
        }
        Ok(changes)
    }
    /// Changes the fields `patch` names on occurrence `id` (fenced on
    /// `version`) and on the later ones, or on every live occurrence. A new
    /// time moves each open occurrence by the same wall-clock amount; closed
    /// ones keep their times. Status changes one occurrence at a time.
    pub async fn update_series(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        apply: Apply,
        patch: &Patch,
    ) -> WriteResult<Vec<Activity>> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .update_series(tx, &scope, id, version, apply, patch)
            .await
    }
    /// The occurrences `delete_series` would remove, with no write.
    pub async fn preview_delete_series(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        version: i64,
        apply: Apply,
    ) -> WriteResult<Vec<Activity>> {
        store::repeating::prepare_delete_series(client, scope, id, version, apply).await
    }
    /// Removes occurrence `id` (fenced on `version`) and the later ones, or
    /// every live occurrence, held and completed ones included.
    pub async fn delete_series(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        apply: Apply,
    ) -> WriteResult<Vec<Activity>> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store()
            .delete_series(tx, &scope, id, version, apply)
            .await
    }
    /// Moves every live activity related to `from` to `to`, in the caller's
    /// transaction, after `base/records.check` of both for the caller. When
    /// `to` is a person, they become the `related` guest of the moved open
    /// calls and meetings, replacing the related email address. Each moved
    /// shared activity that has happened records `core/activity.happened`
    /// with reason `repointed`. Returns how many moved.
    pub async fn repoint(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        from: &Reference,
        to: &Reference,
    ) -> WriteResult<i64> {
        let scope = self.fresh(tx.sql(), scope).await?;
        self.store().repoint(tx, &scope, from, to).await
    }
}

pub(crate) mod tags;
pub use tags::TAGS;

inventory::submit! { Contribution::new(SEEDS, "core/activity.picklists", contributions::provenance!(), &Seed {
    version: "core-activity-picklists-v1", mode: SeedMode::Production,
    action: SeedAction::Service { service: bilibi_picklists::SEEDS_SERVICE, operation: "reconcile" },
}) }

// The four shape codes are module code, so a tenant that retired one gets it
// back (and keeps its label and position).
inventory::submit! { Contribution::new(SEEDS, "core/activity.picklists.locked", contributions::provenance!(), &Seed {
    version: "core-activity-picklists-v2", mode: SeedMode::Production,
    action: SeedAction::Service { service: bilibi_picklists::SEEDS_SERVICE, operation: "reconcile-locked:core.activity.tags" },
}) }

inventory::submit! { Module {
    id: MODULE, layer: Layer::Core,
    dependencies: &["base/table_columns", "base/agent_api", "base/authz", "base/bulk_data", "base/dashboard", "base/database", "base/datetime", "base/events", "base/grid", "base/locale", "base/mail", "base/templates", "base/menu", "base/notifications", "base/party_ids", "base/picklists", "base/principal_directory", "base/public", "base/queue", "base/records", "base/watchers", "base/schedule", "base/search", "base/settings", "base/step_up", "base/tenancy", "base/ui", "core/company", "core/person", "core/user", "core/work_calendar"],
    migrations: &[
        ("core-activity-001-activities", include_str!("../migrations/001-activities.sql")),
        ("core-activity-002-invitations", include_str!("../migrations/002-invitations.sql")),
        ("core-activity-003-series", include_str!("../migrations/003-series.sql")),
        ("core-activity-004-reminders", include_str!("../migrations/004-reminders.sql")),
        ("core-activity-005-calendar-feeds", include_str!("../migrations/005-calendar-feeds.sql")),
        ("core-activity-006-followups", include_str!("../migrations/006-followups.sql")),
        ("core-activity-007-rule-followups", include_str!("../migrations/007-rule-followups.sql")),
        ("core-activity-008-logical-followups", include_str!("../migrations/008-logical-followups.sql")),
        ("core-activity-009-watcher-followups", include_str!("../migrations/009-watcher-followups.sql")),
        ("core-activity-010-tags", include_str!("../migrations/010-tags.sql")),
        ("core-activity-011-todo-index", include_str!("../migrations/011-todo-index.sql")),
        ("core-activity-012-search", include_str!("../migrations/012-search.sql")),
        ("core-activity-013-uniform-events", include_str!("../migrations/013-uniform-events.sql")),
        ("core-activity-014-filed-by-principal", include_str!("../migrations/014-filed-by-principal.sql")),
        ("core-activity-015-previous-open-status", include_str!("../migrations/015-previous-open-status.sql")),
        ("core-activity-016-invitation-send-request", include_str!("../migrations/016-invitation-send-request.sql")),
        ("core-activity-017-invitation-sends", include_str!("../migrations/017-invitation-sends.sql")),
    ],
    services: &[Service { id: SERVICE, factory: |s| {
        let records: Arc<Records> = s.get(bilibi_records::SERVICE)?;
        // One installation, one Records service; a second factory run gets the same.
        let _ = RECORDS.set(records.clone());
        let activities = Arc::new(Activities {
            authentication: s.get("base/tenancy.authentication")?,
            records: records.clone(),
            directory: s.get("base/principal_directory.directory")?,
            events: s.get(bilibi_events::SERVICE)?,
            notifications: s.get("base/notifications.sink")?,
            queue: s.get("base/queue.store")?,
            schedule: s.get("base/schedule.store")?,
            calendars: s.get(bilibi_work_calendar::SERVICE)?,
            settings: s.get("base/settings.store")?,
            templates: s.get(bilibi_templates::SERVICE)?,
            step_up: s.get(bilibi_step_up::SERVICE)?,
            people: s.get(bilibi_person::SERVICE)?,
            public: s.get(bilibi_public::SERVICE)?,
            picklists: s.get(bilibi_picklists::SERVICE)?,
            changes: tokio::sync::broadcast::channel(256).0,
        });
        invitations::bind_bounce_desk(invitations::BounceDesk {
            mutations: s.get("base/database.mutations")?,
            authentication: s.get("base/tenancy.authentication")?,
            notifications: s.get("base/notifications.sink")?,
            changes: activities.changes(),
        })?;
        agent_operations::bind(activities.clone())?;
        follow_up::bind(activities.clone())?;
        let notices =
            s.get::<bilibi_notifications::NotificationBoundary>("base/notifications.sink")?;
        notices.register_todos(Arc::new(reminders::Todos {
            authentication: s.get("base/tenancy.authentication")?,
            records,
        }))?;
        notices.register_email(reminders::EMAIL_KIND, Arc::new(reminders::ReminderEmails {
            authentication: s.get("base/tenancy.authentication")?,
            notifications: notices.clone(),
            settings: s.get("base/settings.store")?,
            locales: s.get("base/locale.locales")?,
            display: s.get("base/datetime.display")?,
            templates: s.get(bilibi_templates::SERVICE)?,
            origin: std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:3000".into()).trim_end_matches('/').to_owned(),
        }))?;
        Ok(activities)
    }}, Service { id: reminders::HANDLER, factory: |s| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(reminders::Sweep {
            schedule: s.get("base/schedule.store")?,
            authentication: s.get("base/tenancy.authentication")?,
            notifications: s.get("base/notifications.sink")?,
            settings: s.get("base/settings.store")?,
            mutations: s.get("base/database.mutations")?,
            queue: s.get("base/queue.store")?,
        }))))
    }}, Service { id: guest_reminders::HANDLER, factory: |s| {
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(guest_reminders::GuestReminderJob {
            mailer: s.get("base/mail.mailer")?,
            templates: s.get(bilibi_templates::SERVICE)?,
            locales: s.get("base/locale.locales")?,
            settings: s.get("base/settings.store")?,
            directory: s.get("base/principal_directory.directory")?,
            authentication: s.get("base/tenancy.authentication")?,
        }))))
    }}, Service { id: guest_reminders::ENDED, factory: |_| {
        Ok(Arc::new(bilibi_queue::EndingService(Arc::new(guest_reminders::GuestRemindersEnded))))
    }}, Service { id: invitations::ENDED, factory: |s| {
        let activities: Arc<Activities> = s.get(SERVICE)?;
        Ok(Arc::new(bilibi_queue::EndingService(Arc::new(invitations::InvitesEnded {
            changes: activities.changes(),
        }))))
    }}, Service { id: invitations::HANDLER, factory: |s| {
        let activities: Arc<Activities> = s.get(SERVICE)?;
        Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(invitations::InviteJob {
            mailer: s.get("base/mail.mailer")?,
            templates: s.get(bilibi_templates::SERVICE)?,
            settings: s.get("base/settings.store")?,
            directory: s.get("base/principal_directory.directory")?,
            changes: activities.changes(),
        }))))
    }}, Service { id: FEED_SERVICE, factory: |s| {
        Ok(Arc::new(bilibi_public::LinkService::<Error>(Arc::new(feed::FeedLink(s.get(SERVICE)?)))))
    }}, Service { id: web::SERVICE, factory: |s| {
        Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages {
            activities: s.get(SERVICE)?,
            views: s.get(bilibi_grid::PAGE_VIEWS)?,
            users: s.get("core/user.accounts")?,
            records: s.get(bilibi_records::SERVICE)?,
            contracts: s.get(bilibi_agent_api::page::SERVICE)?,
            directory: s.get("base/principal_directory.directory")?,
            display: s.get("base/datetime.display")?,
            locales: s.get("base/locale.locales")?,
            step_up: s.get(bilibi_step_up::SERVICE)?,
            picklists: s.get(bilibi_picklists::SERVICE)?,
            }))))
    }}],
} }

bilibi_table_columns::owned_table! { "core/activity",
    bilibi_table_columns::OwnedTable::new("core_activities")
        .labels(&[
            ("assignee_user_id", "Assigned to"),
            ("call_outcome", "Call outcome"),
            ("closed_at", "Closed"),
            ("created_by", "Created by"),
            ("due_at", "Due"),
            ("ends_at", "Ends"),
            ("internal_notes", "Internal notes"),
            ("join_url", "Meeting link"),
            ("reminded_at", "Reminder sent"),
            ("reminder_email", "Reminder by email"),
            ("series_id", "Repeats as"),
            ("start_at", "Start work"),
            ("starts_at", "Starts"),
        ])
        .exclude(&[
            ("deleted_at", "Every row listed is kept"),
            ("followup_watcher_key", "An internal key of the program"),
            ("series_index", "The place in the series, which the program counts"),
        ])
}
