//! A fresh tenant lists an open task in the bell before any reminder runs,
//! marks one that is already late, and says on the task when a person switched
//! the reminder schedule off. A calendar slot's Ends typed by hand stays put
//! through More options. Explicit disposable database: this migrates
//! `DATABASE_URL` and installs the walkthrough fixture.
//!
//! BILIBI_DISPOSABLE_ACTIVITY_TODO=yes cargo run -p bilibi-web --example activity-todo-walkthrough
use bilibi_activity::{
    Activities, Common, Draft, EventInput, Filter, Frequency, Mine, Patch, Repeat, Shape,
};
use bilibi_authz::grants::Grants;
use bilibi_database::{Db, MutationBoundary};
use bilibi_notifications::NotificationBoundary;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use jiff::{SignedDuration, Timestamp};
use std::collections::HashMap;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

// The fixture manager files companies. This proof files their own activities.
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_authz::VOCABULARY, "activity-todo.manager", bilibi_module_registry::Provenance { module: "base/authz", source: file!(), line: line!() }, &bilibi_authz::VocabularyContribution {
    domains: &[],
    verbs: &[],
    capabilities: &[],
    roles: &[bilibi_authz::RoleDefinition::extension("manager", &["core.activity.view", "core.activity.manage"])],
    system_principals: &[],
}) }

const OFF: &str =
    "Reminders are off for this site. Ask your administrator to turn them on in Schedules.";
const LATER: &str = "Call the customer back";
const LATE: &str = "Send the quote";
const NOTE: &str = "A private note";
const SERIES: &str = "Check the order";

type Failure = Box<dyn std::error::Error>;

fn prove(label: &str, passed: bool) -> Result<(), Failure> {
    if !passed {
        return Err(format!("FAIL: {label}").into());
    }
    println!("PASS: {label}");
    Ok(())
}

/// The signed-in scope and its session token, which a live save carries as
/// its credential.
async fn login(
    db: &mut Db,
    app: &bilibi_web::App,
    email: &str,
) -> Result<(Scope, String), Failure> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    Ok((scope, login.token))
}

struct Proof {
    credential: String,
    boundary: std::sync::Arc<MutationBoundary>,
    activities: std::sync::Arc<Activities>,
    bells: std::sync::Arc<NotificationBoundary>,
    pages: std::sync::Arc<PageService<Scope, bilibi_database::Error>>,
}

impl Proof {
    async fn task(
        &self,
        db: &mut Db,
        scope: &Scope,
        title: &str,
        due: Timestamp,
    ) -> Result<bilibi_activity::Activity, Failure> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("walkthrough.activity-todo"))
            .await?;
        let activity = self
            .activities
            .create(
                &mut tx,
                scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Task.tag()],
                        title: title.into(),
                        ..Common::default()
                    },
                    due_at: Some(due),
                    ..EventInput::default()
                }),
            )
            .await
            .map_err(|error| format!("create {title}: {error:?}"))?;
        tx.commit().await?;
        db.release();
        Ok(activity)
    }

    async fn series(
        &self,
        db: &mut Db,
        scope: &Scope,
        title: &str,
        due: Timestamp,
    ) -> Result<Vec<bilibi_activity::Activity>, Failure> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(client, scope.mutation_context("walkthrough.activity-todo"))
            .await?;
        let created = self
            .activities
            .create_series(
                &mut tx,
                scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Task.tag()],
                        title: title.into(),
                        ..Common::default()
                    },
                    due_at: Some(due),
                    ..EventInput::default()
                }),
                &Repeat {
                    frequency: Frequency::Daily,
                    every: 1,
                    weekdays: Vec::new(),
                    until: None,
                    count: Some(3),
                    working_days_only: false,
                    timezone: "Etc/UTC".into(),
                },
            )
            .await
            .map_err(|error| format!("series {title}: {error}"))?;
        tx.commit().await?;
        db.release();
        Ok(created)
    }

    async fn titles(&self, db: &mut Db, scope: &Scope) -> Result<Vec<(String, bool)>, Failure> {
        db.release();
        let read = self.bells.todos(db, scope, Default::default()).await?;
        let lists = read.lists;
        Ok(lists
            .into_iter()
            .find(|list| list.label == "Activities")
            .map(|list| {
                list.items
                    .into_iter()
                    .map(|item| (item.title, item.due_at.is_some_and(|due| due <= read.now)))
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn html(&self, db: &mut Db, scope: &Scope, id: i64) -> Result<String, Failure> {
        let path = HashMap::from([("id".into(), id.to_string())]);
        let query = HashMap::new();
        Ok(self
            .pages
            .0
            .render(PageRequest {
                db,
                operation: "detail",
                scope: Some(scope),
                path: &path,
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .html)
    }
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_DISPOSABLE_ACTIVITY_TODO").as_deref() != Ok("yes") {
        return Err(
            "Set BILIBI_DISPOSABLE_ACTIVITY_TODO=yes on a disposable DATABASE_URL. This migrates it and installs the walkthrough fixture."
                .into(),
        );
    }
    bilibi_base::link();
    bilibi_core::link();
    bilibi_domains::link();
    bilibi_extensions::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    // The manager files activities under their selected desk.
    db.get().await?.execute(
        "UPDATE users SET last_desk_id=(SELECT id FROM user_desks WHERE tenant_id=1 AND user_id=1 AND company_id=1) WHERE tenant_id=1 AND id=1",
        &[],
    ).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43237")?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let (manager, credential) = login(db, &app, "manager@example.test").await?;
    let proof = Proof {
        credential,
        boundary: app
            .services
            .get::<MutationBoundary>("base/database.mutations")?,
        activities: app.services.get::<Activities>(bilibi_activity::SERVICE)?,
        bells: app
            .services
            .get::<NotificationBoundary>("base/notifications.sink")?,
        pages: app
            .services
            .get::<PageService<Scope, bilibi_database::Error>>("core/activity.pages")?,
    };

    let runs: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_schedule_runs WHERE key='core/activity.reminders'",
            &[],
        )
        .await?
        .get(0);
    prove("no reminder run has been claimed", runs == 0)?;

    let now = Timestamp::now();
    let late = proof
        .task(db, &manager, LATE, now - SignedDuration::from_hours(2))
        .await?;
    let later = proof
        .task(db, &manager, LATER, now + SignedDuration::from_hours(26))
        .await?;
    prove(
        "a new task is not stamped reminded",
        later.reminded_at.is_none(),
    )?;

    let client = db.get_mut().await?;
    let mut tx = proof
        .boundary
        .begin(
            client,
            manager.mutation_context("walkthrough.activity-todo"),
        )
        .await?;
    proof
        .activities
        .create(
            &mut tx,
            &manager,
            &Draft::event(&EventInput {
                common: Common {
                    tags: vec![Shape::Note.tag()],
                    title: NOTE.into(),
                    ..Common::default()
                },
                ..EventInput::default()
            }),
        )
        .await
        .map_err(|error| format!("note: {error}"))?;
    tx.commit().await?;
    db.release();

    let items = proof.titles(db, &manager).await?;
    prove(
        "the late task is first and marked overdue",
        items
            .first()
            .is_some_and(|(title, overdue)| title.contains(LATE) && *overdue),
    )?;
    prove(
        "the later task is listed and not overdue",
        items
            .iter()
            .any(|(title, overdue)| title.contains(LATER) && !*overdue),
    )?;
    prove(
        "a note is not to-do",
        items.iter().all(|(title, _)| !title.contains(NOTE)),
    )?;

    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    let todos = "core.user.todo.list";
    let filter = serde_json::json!({"company_id": 1, "role":"do", "since":now.to_string()});
    let work = registry.read(db, &manager, todos, &filter).await?;
    let first = &work["result"]["lists"][0]["items"][0];
    prove(
        "the agent read returns the same first task and its next operation",
        work["result"]["count"] == 2
            && first["title"] == items[0].0
            && first["overdue"] == true
            && first["next"]["operation"] == "core.activity.get"
            && first["next"]["input"]["id"] == late.id,
    )?;
    for exclude in [
        serde_json::json!({"company_id":2}),
        serde_json::json!({"role":"decide"}),
        serde_json::json!({"since":(now+SignedDuration::from_hours(1)).to_string()}),
    ] {
        let read = registry.read(db, &manager, todos, &exclude).await?;
        prove(
            "filter excludes these activities before counting",
            read["result"]["count"] == 0,
        )?;
    }

    let page = proof.list(db, &manager).await?;
    prove(
        "My to-do activities matches the bell",
        page.iter().any(|title| title == LATER) && page.iter().all(|title| title != NOTE),
    )?;

    let html = proof.html(db, &manager, later.id).await?;
    prove(
        "reminders run as installed, so the task does not say they are off",
        !html.contains(OFF),
    )?;
    let (admin, _) = login(db, &app, "admin@example.test").await?;
    let schedule = app
        .services
        .get::<bilibi_base::schedule::Schedule>("base/schedule.store")?;
    let client = db.get_mut().await?;
    schedule
        .set_enabled(client, &admin, "core/activity.reminders", false)
        .await?;
    db.release();
    let html = proof.html(db, &manager, later.id).await?;
    prove(
        "the task says reminders are off once disabled",
        html.contains(OFF),
    )?;
    let silenced = {
        let client = db.get_mut().await?;
        let mut tx = proof
            .boundary
            .begin(
                client,
                manager.mutation_context("walkthrough.activity-todo"),
            )
            .await?;
        let updated = proof
            .activities
            .update(
                &mut tx,
                &manager,
                later.id,
                later.version,
                &Patch {
                    reminder_minutes: Some(Some(Vec::new())),
                    ..Patch::default()
                },
            )
            .await
            .map_err(|error| format!("silence: {error}"))?;
        tx.commit().await?;
        db.release();
        updated
    };
    let quiet = proof.html(db, &manager, silenced.id).await?;
    prove(
        "an activity set to no reminder does not blame the site",
        !quiet.contains(OFF),
    )?;

    let client = db.get_mut().await?;
    let mut tx = proof
        .boundary
        .begin(
            client,
            manager.mutation_context("walkthrough.activity-todo"),
        )
        .await?;
    proof
        .activities
        .close(&mut tx, &manager, late.id, late.version)
        .await
        .map_err(|error| format!("close: {error}"))?;
    tx.commit().await?;
    db.release();
    let after = registry.read(db, &manager, todos, &filter).await?;
    prove(
        "closing removes it from the agent read",
        after["result"]["count"] == 1
            && after["result"]["lists"][0]["items"][0]["next"]["input"]["id"] == later.id,
    )?;
    let left = proof.titles(db, &manager).await?;
    prove(
        "closing removes it from To do",
        left.iter().all(|(title, _)| !title.contains(LATE)),
    )?;

    let occurrences = proof
        .series(db, &manager, SERIES, now + SignedDuration::from_hours(48))
        .await?;
    prove(
        "a series creates more than one occurrence",
        occurrences.len() > 1,
    )?;
    let shown = proof.titles(db, &manager).await?;
    prove(
        "To do shows only the next occurrence of a series",
        shown
            .iter()
            .filter(|(title, _)| title.contains(SERIES))
            .count()
            == 1,
    )?;
    let listed = proof.list(db, &manager).await?;
    prove(
        "My to-do activities shows only that next occurrence",
        listed.iter().filter(|title| title.contains(SERIES)).count() == 1,
    )?;
    let indexes: (i64, i64) = {
        let row = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FILTER (WHERE indexname='core_activities_todo_idx'), count(*) FILTER (WHERE indexname='core_activities_reminded_idx') FROM pg_indexes WHERE schemaname='public'",
                &[],
            )
            .await?;
        (row.get(0), row.get(1))
    };
    prove(
        "the to-do index exists and the reminded index is gone",
        indexes == (1, 0),
    )?;
    // Choose 14:00-15:00 on the calendar, then submit the compact form. The
    // Ends box follows Starts in the browser while it carries data-follows.
    let slot = |start: &str, end: &str, more: bool, typed: bool| {
        let mut event = serde_json::json!({
            "type": "slot_save",
            "slot[title]": "Visit the customer",
            "slot[kind]": "meeting",
            "slot[start]": start,
            "slot[end]": end,
        });
        if more {
            event["slot[more]"] = "true".into();
        }
        if typed {
            event["ends_typed"] = true.into();
        }
        event
    };
    let (two, three, five) = ("2030-01-07T14:00", "2030-01-07T15:00", "2030-01-07T17:00");
    let refused = proof
        .slot(db, &manager, vec![slot("soon", three, false, false)])
        .await?;
    prove(
        "a refused slot save keeps an untouched Ends following",
        refused.contains(r#"data-follows="slot[start]""#)
            && refused.contains(r#"data-follows-minutes="60""#),
    )?;
    let untouched = proof
        .slot(db, &manager, vec![slot(two, three, true, false)])
        .await?;
    prove(
        "More options keeps an untouched Ends following",
        untouched.contains(r#"data-follows="activity[starts_at]""#)
            && untouched.contains(r#"data-follows-minutes="60""#),
    )?;
    let typed = proof
        .slot(db, &manager, vec![slot(two, five, true, true)])
        .await?;
    prove(
        "More options keeps a typed Ends put",
        typed.contains(five) && !typed.contains("data-follows="),
    )?;
    // New task and New note show only the times their kind saves, so a
    // typed time is never dropped, and a change of kind carries them.
    let new = |kind: &str| serde_json::json!({"type": "new", "kind": kind});
    let names = |html: &str| {
        ["starts_at", "ends_at", "due_at", "start_at"]
            .map(|key| html.contains(&format!(r#"name="activity[{key}]""#)))
    };
    let task = proof.events(db, &manager, vec![new("task")]).await?;
    prove(
        "New task shows Due and Start, not Starts and Ends",
        names(&task) == [false, false, true, true],
    )?;
    let note = proof.events(db, &manager, vec![new("note")]).await?;
    prove(
        "New note shows no time fields",
        names(&note) == [false, false, false, false],
    )?;
    let (start, due) = ("2030-01-08T10:00", "2030-01-08T11:00");
    let carried = proof
        .events(
            db,
            &manager,
            vec![
                new("meeting"),
                serde_json::json!({
                    "type": "activity_change",
                    "activity[title]": "Plan the visit",
                    "activity[kind]": "task",
                    "activity[starts_at]": start,
                    "activity[ends_at]": due,
                }),
            ],
        )
        .await?;
    prove(
        "a meeting's typed Starts and Ends become the task's Start and Due",
        names(&carried) == [false, false, true, true]
            && carried.contains(&format!(r#"value="{start}""#))
            && carried.contains(&format!(r#"value="{due}""#)),
    )?;
    let back = proof
        .events(
            db,
            &manager,
            vec![
                new("task"),
                serde_json::json!({
                    "type": "activity_change",
                    "activity[kind]": "meeting",
                    "activity[due_at]": due,
                    "activity[start_at]": start,
                }),
            ],
        )
        .await?;
    prove(
        "a task's typed Start and Due become the meeting's Starts and Ends",
        names(&back) == [true, true, false, false]
            && back.contains(&format!(r#"value="{start}""#))
            && back.contains(&format!(r#"value="{due}""#)),
    )?;
    // A date field draws its value twice (the posted value and its picker),
    // so count the posted values only.
    let shown = |html: &str, time: &str| {
        html.matches(&format!(r#"value="{time}" data-date-value"#))
            .count()
    };
    let slot_task = proof
        .slot(
            db,
            &manager,
            vec![
                slot(two, three, true, false),
                serde_json::json!({
                    "type": "activity_change",
                    "activity[kind]": "task",
                    "activity[starts_at]": two,
                    "activity[ends_at]": three,
                }),
            ],
        )
        .await?;
    prove(
        "a slot opened as a meeting and switched to a task falls due at its start, with no Start",
        names(&slot_task) == [false, false, true, true]
            && shown(&slot_task, two) == 1
            && shown(&slot_task, three) == 0,
    )?;
    let round_trip = proof
        .events(
            db,
            &manager,
            vec![
                new("task"),
                serde_json::json!({
                    "type": "activity_change",
                    "activity[kind]": "meeting",
                    "activity[due_at]": start,
                    "activity[start_at]": "",
                }),
                serde_json::json!({
                    "type": "activity_change",
                    "activity[kind]": "task",
                    "activity[starts_at]": start,
                    "activity[ends_at]": due,
                }),
            ],
        )
        .await?;
    prove(
        "a task with only Due typed keeps it, with no Start, after Meeting and back",
        names(&round_trip) == [false, false, true, true]
            && shown(&round_trip, start) == 1
            && shown(&round_trip, due) == 0,
    )?;
    // A Save can leave before the change reply patches the dialog.
    const PLANNED_FAST: &str = "Fast planned call";
    proof.fast_planned_call(db, &manager, PLANNED_FAST).await?;
    let planned: bool = db.get().await?.query_one(
        "SELECT status = 'scheduled' AND starts_at > now() FROM core_activities WHERE tenant_id=$1 AND subject=$2",
        &[&manager.tenant(), &PLANNED_FAST],
    ).await?.get(0);
    prove(
        "a fast Save keeps the recomputed planned call times",
        planned,
    )?;
    const DIALOG_TASK: &str = "Call back the supplier";
    proof
        .events(
            db,
            &manager,
            vec![
                new("task"),
                serde_json::json!({
                    "type": "save_event",
                    "activity[title]": DIALOG_TASK,
                    "activity[kind]": "task",
                    "activity[due_at]": due,
                    "activity[start_at]": start,
                }),
            ],
        )
        .await?;
    let saved: Option<(bool, bool, f64)> = db
        .get()
        .await?
        .query_opt(
            "SELECT due_at IS NOT NULL, start_at IS NOT NULL, extract(epoch FROM due_at - start_at)::float8 FROM core_activities WHERE tenant_id=$1 AND subject=$2",
            &[&manager.tenant(), &DIALOG_TASK],
        )
        .await?
        .map(|row| (row.get(0), row.get(1), row.get(2)));
    prove(
        "a task saved from the dialog keeps its Due and Start",
        saved == Some((true, true, 3600.0)),
    )?;
    // A source failing independently must not make the other work disappear.
    struct Unavailable;
    impl bilibi_notifications::TodoSource for Unavailable {
        fn key(&self) -> &'static str {
            "walkthrough.unavailable"
        }
        fn label(&self) -> &'static str {
            "Unavailable list"
        }
        fn role(&self) -> bilibi_notifications::TodoRole {
            bilibi_notifications::TodoRole::Do
        }
        fn read<'a>(
            &'a self,
            _: &'a mut Db,
            _: &'a Scope,
            _: bilibi_notifications::TodoQuery,
        ) -> bilibi_notifications::TodoFuture<'a> {
            Box::pin(async { Err(bilibi_database::Error::Internal) })
        }
    }
    proof
        .bells
        .register_todos(std::sync::Arc::new(Unavailable))?;
    let partial = registry
        .read(db, &manager, todos, &serde_json::json!({}))
        .await?;
    prove(
        "the read names an unavailable list and keeps the other work",
        partial["result"]["incomplete"] == serde_json::json!(["Unavailable list"])
            && partial["result"]["count"].as_u64().is_some_and(|n| n > 0),
    )?;
    let badge = proof
        .bells
        .todos(
            db,
            &manager,
            bilibi_notifications::TodoQuery {
                counts_only: true,
                ..Default::default()
            },
        )
        .await?;
    prove(
        "the closed bell keeps the other work",
        badge.skipped == ["Unavailable list"] && badge.count > 0,
    )?;
    // A review belongs to one account. The panel must use the same scoped
    // preview even while another source is unavailable.
    db.get().await?.execute(
        "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations)
         SELECT lpad(n::text,32,'0'),$1,CASE WHEN n=7 THEN $2::bigint+1 ELSE $2 END,1,sha256(gen_random_uuid()::text::bytea),
                jsonb_build_object('operation', jsonb_build_object('title','Review order ' || n)), '[]'
         FROM generate_series(1,7) n",
        &[&manager.tenant(), &manager.user()],
    ).await?;
    let task = proof
        .task(db, &manager, "Confirm delivery", Timestamp::now())
        .await?;
    let panel = proof
        .pages
        .0
        .render(PageRequest {
            db,
            operation: "my_work",
            scope: Some(&manager),
            path: &HashMap::from([("entry".into(), "my-work".into())]),
            query: &HashMap::from([
                ("editing".into(), "false".into()),
                ("refresh".into(), "60000".into()),
            ]),
            body: &[],
            framed: false,
        })
        .await?
        .html;
    prove(
        "My work keeps one activity, the reader's five review links and named See all when a source fails",
        panel.contains("my-work-incomplete")
            && panel.matches(&format!("href=\"/activities/{}\"", task.id)).count() == 1
            && panel.matches("href=\"/ai/reviews/").count() == 5
            && !panel.contains("target=\"_top\"")
            && !panel.contains("data-record-select")
            && panel.contains("href=\"/ai/reviews\"")
            && panel.contains("title=\"See all AI reviews\"")
            && panel.contains(">See all AI reviews</a>")
            && panel.contains("Review order 6")
            && !panel.contains("Review order 7"),
    )?;
    let framed_panel = proof
        .pages
        .0
        .render(PageRequest {
            db,
            operation: "my_work",
            scope: Some(&manager),
            path: &HashMap::from([("entry".into(), "my-work".into())]),
            query: &HashMap::from([
                ("editing".into(), "false".into()),
                ("refresh".into(), "60000".into()),
            ]),
            body: &[],
            framed: true,
        })
        .await?
        .html;
    prove(
        "framed My work opens module to-dos in _top while keeping core activity record links",
        framed_panel.matches("href=\"/ai/reviews/").count() == 5
            && framed_panel.matches("target=\"_top\"").count() == 5
            && !framed_panel.contains("data-path=\"/ai/reviews/")
            && framed_panel.contains(&format!(
                "data-path=\"/activities/{}\" data-record-select",
                task.id
            ))
            && framed_panel.contains("title=\"See all AI reviews\"")
            && framed_panel.contains(">See all AI reviews</a>"),
    )?;
    println!("activity to-do walkthrough passed");
    Ok(())
}

impl Proof {
    /// A status change and Save post the same old rendering before a patch.
    async fn fast_planned_call(
        &self,
        db: &mut Db,
        scope: &Scope,
        title: &str,
    ) -> Result<(), Failure> {
        let (path, query) = (HashMap::new(), HashMap::new());
        let mut page = self
            .pages
            .0
            .mount(PageRequest {
                db,
                operation: "list",
                scope: Some(scope),
                path: &path,
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("the Activities list is not live")?;
        let new = serde_json::json!({"type": "new", "kind": "call"});
        let html = page
            .update(LiveRequest {
                db,
                scope,
                credential: &self.credential,
                input: LiveInput::Event(&new),
            })
            .await?
            .html;
        let filled = |name: &str| -> Result<String, Failure> {
            let prefix = format!(r#"name="activity[{name}]" value=""#);
            let value = html
                .split_once(&prefix)
                .ok_or("missing filled time")?
                .1
                .split_once('"')
                .ok_or("missing filled value")?
                .0;
            Ok(value.to_owned())
        };
        let starts = filled("starts_filled")?;
        let ends = filled("ends_filled")?;
        for event in ["activity_change", "save_event"] {
            let snapshot = serde_json::json!({
                "type": event, "activity[title]": title, "activity[kind]": "call",
                "activity[status]": "planned", "activity[starts_at]": starts,
                "activity[ends_at]": ends, "activity[starts_filled]": starts,
                "activity[ends_filled]": ends,
            });
            page.update(LiveRequest {
                db,
                scope,
                credential: &self.credential,
                input: LiveInput::Event(&snapshot),
            })
            .await?;
        }
        Ok(())
    }

    /// Mounts the Activities list, chooses a free slot and sends `events`.
    async fn slot(
        &self,
        db: &mut Db,
        scope: &Scope,
        events: Vec<serde_json::Value>,
    ) -> Result<String, Failure> {
        // The calendar is drawn in the reader's zone, and says which it was.
        let zone: String = db
            .get()
            .await?
            .query_one(
                "SELECT base_company_zone($1,$2)",
                &[
                    &scope.tenant(),
                    &scope.current_company().map(|company| company.get()),
                ],
            )
            .await?
            .get(0);
        db.release();
        let choose = serde_json::json!({
            "type": "calendar_slot",
            "timezone": zone,
            "date": "2030-01-07",
            "minute": 840,
            "length": 60,
        });
        let events = std::iter::once(choose).chain(events).collect();
        self.events(db, scope, events).await
    }

    /// Mounts the Activities list and sends `events` in order: the page's
    /// HTML after the last one.
    async fn events(
        &self,
        db: &mut Db,
        scope: &Scope,
        events: Vec<serde_json::Value>,
    ) -> Result<String, Failure> {
        let (path, query) = (HashMap::new(), HashMap::new());
        let mut page = self
            .pages
            .0
            .mount(PageRequest {
                db,
                operation: "list",
                scope: Some(scope),
                path: &path,
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("the Activities list is not live")?;
        let mut html = String::new();
        for value in events {
            html = page
                .update(LiveRequest {
                    db,
                    scope,
                    credential: &self.credential,
                    input: LiveInput::Event(&value),
                })
                .await?
                .html;
        }
        Ok(html)
    }

    async fn list(&self, db: &mut Db, scope: &Scope) -> Result<Vec<String>, Failure> {
        let page = self
            .activities
            .list(
                db,
                scope,
                &Filter {
                    mine: Mine::Todo,
                    ..Filter::default()
                },
            )
            .await?;
        Ok(page
            .entries
            .into_iter()
            .map(|activity| activity.title)
            .collect())
    }
}
