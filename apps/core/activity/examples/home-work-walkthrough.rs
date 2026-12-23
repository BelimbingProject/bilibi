//! Home work for one staff member: My work lists their open dated tasks and
//! planned calls, not a task they only created, and Recently opened keeps a
//! record page they loaded.
use bilibi_activity::{
    Activities, Common, Direction, Draft, EventInput, MyWork, Reference, Shape, Status,
    SystemCallInput, SystemTaskInput, WriteError, SYSTEM_CREATE,
};
use bilibi_authz::{
    SystemAuthentication, SystemPrincipalDefinition, SystemScope, VocabularyContribution,
    VOCABULARY,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_records::Records;
use bilibi_web::App;
use jiff::{Timestamp, ToSpan};
use std::{env, sync::Arc};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

/// A named worker the walkthrough lets create a verified call event.
const CALLER: &str = "walkthrough-caller";
inventory::submit! { Contribution::new(VOCABULARY, "walkthrough.system-caller", Provenance { module: "base/authz", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[], roles: &[],
    system_principals: &[SystemPrincipalDefinition { name: CALLER, capabilities: &[SYSTEM_CREATE, bilibi_person::VIEW] }],
}) }

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::main]
async fn main() -> Result<()> {
    if env::var("BILIBI_HOME_WORK").as_deref() != Ok("disposable") {
        return Err("Use BILIBI_HOME_WORK=disposable with a fresh migrated database".into());
    }
    let pool = bilibi_database_pool::pool(&env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO role_capabilities(tenant_id, role_id, capability) VALUES (1, 1, 'core.activity.view'), (1, 1, 'core.activity.manage') ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    let app = App::new(
        &pool,
        &env::var("APP_ORIGIN").unwrap_or_else(|_| "https://walkthrough.localhost".into()),
    )?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    let activities: Arc<Activities> = app.services.get(bilibi_activity::SERVICE)?;
    let records: Arc<Records> = app.services.get(bilibi_records::SERVICE)?;
    let now = Timestamp::now();
    // A system principal with the system-create key writes a verified call:
    // the locked call tag, its direction and outcome, and a held call that
    // has already ended.
    let grants = app
        .services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?;
    // The fixture's administrator (account 4) makes the grant; the manager
    // then works as the system principal it names.
    let administrator = {
        let client = db.get_mut().await?;
        let authentication = app
            .services
            .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?;
        authentication
            .authenticate(&**client, 1, 4, String::new())
            .await?
    };
    for capability in [SYSTEM_CREATE, bilibi_person::VIEW] {
        grants
            .set_system(db, &administrator, CALLER, capability, Some(true))
            .await?;
    }
    let system_call = {
        let client = db.get_mut().await?;
        let identity = SystemScope::rehydrate(&**client, scope.tenant(), Some(CALLER)).await?;
        let authentication = app
            .services
            .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?;
        let system = authentication.for_system(&**client, &identity).await?;
        let mut tx = app
            .mutations
            .begin(
                &mut *client,
                identity.mutation_context("activity.home-work.system"),
            )
            .await?;
        let call = activities
            .create_system_call(
                &mut tx,
                &system,
                SystemCallInput {
                    company: OrganisationId::new(1)?,
                    originating_user: scope.user(),
                    common: Common {
                        title: "System logged call".into(),
                        ..Common::default()
                    },
                    starts_at: now.checked_sub(jiff::SignedDuration::from_hours(1))?,
                    ends_at: now.checked_sub(jiff::SignedDuration::from_mins(30))?,
                    held: true,
                    outcome: Some("verified".into()),
                    direction: Direction::Inbound,
                },
            )
            .await?;
        tx.commit().await?;
        call
    };
    assert_eq!(system_call.tags, vec![Shape::Call.tag()]);
    assert_eq!(system_call.status, Some(Status::Held));
    assert_eq!(system_call.direction, Some(Direction::Inbound));
    assert_eq!(system_call.assignee_user_id, scope.user());

    let company = Reference::new("company", "1");
    let person = Reference::new("person", "1");
    // The same principal files a task and closes it once its reason passed:
    // deferred, with the reason for its assignee, once, and only while it is
    // still about the record it was filed for. A person may not close it so.
    let filed = {
        let client = db.get_mut().await?;
        let identity = SystemScope::rehydrate(&**client, scope.tenant(), Some(CALLER)).await?;
        let authentication = app
            .services
            .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?;
        let system = authentication.for_system(&**client, &identity).await?;
        let mut tx = app
            .mutations
            .begin(
                &mut *client,
                identity.mutation_context("activity.home-work.system-task"),
            )
            .await?;
        let task = activities
            .create_system_task(
                &mut tx,
                &system,
                SystemTaskInput {
                    company: OrganisationId::new(1)?,
                    originating_user: scope.user(),
                    task: EventInput {
                        common: Common {
                            title: "Follow up".into(),
                            description: Some("Call them back.".into()),
                            tags: vec![Shape::Task.tag()],
                            related: Some(person.clone()),
                            ..Common::default()
                        },
                        due_at: Some(now),
                        ..EventInput::default()
                    },
                },
            )
            .await?;
        let elsewhere = Reference::new("person", "999999");
        let why = "Closed: no longer needed.";
        assert!(
            !activities
                .close_system_task(&mut tx, &system, task.id, &elsewhere, why)
                .await?,
            "a task about another record is left alone"
        );
        assert!(
            activities
                .close_system_task(&mut tx, &system, task.id, &person, why)
                .await?
        );
        assert!(
            !activities
                .close_system_task(&mut tx, &system, task.id, &person, why)
                .await?,
            "a closed task is left alone"
        );
        tx.commit().await?;
        task.id
    };
    let closed = activities.get(db, &scope, filed).await?;
    assert_eq!(closed.status, Some(Status::Deferred));
    assert!(closed.is_closed());
    assert_eq!(
        closed.description.as_deref(),
        Some("Call them back.\n\nClosed: no longer needed.")
    );
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("activity.home-work.person-close"),
            )
            .await?;
        assert!(matches!(
            activities
                .close_system_task(&mut tx, &scope, filed, &person, "")
                .await,
            Err(WriteError::Access(bilibi_database::Error::Forbidden))
        ));
    }
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("activity.home-work.walkthrough"),
            )
            .await?;
        activities
            .create(
                &mut tx,
                &scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Task.tag()],
                        title: "Send the quotation".into(),
                        related: Some(company.clone()),
                        assignee: Some(scope.user()),
                        ..Common::default()
                    },
                    due_at: Some(now),
                    ..EventInput::default()
                }),
            )
            .await?;
        activities
            .create(
                &mut tx,
                &scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Task.tag()],
                        title: "Overdue follow-up".into(),
                        related: Some(company.clone()),
                        assignee: Some(scope.user()),
                        ..Common::default()
                    },
                    due_at: Some(
                        now.checked_sub(jiff::SignedDuration::from_hours(48))
                            .map_err(|error| format!("a date: {error}"))?,
                    ),
                    ..EventInput::default()
                }),
            )
            .await?;
        activities
            .create(
                &mut tx,
                &scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Task.tag()],
                        title: "Next month".into(),
                        assignee: Some(scope.user()),
                        ..Common::default()
                    },
                    due_at: Some(
                        now.checked_add(jiff::SignedDuration::from_hours(30 * 24))
                            .map_err(|error| format!("a date: {error}"))?,
                    ),
                    ..EventInput::default()
                }),
            )
            .await?;
        activities
            .create(
                &mut tx,
                &scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Task.tag()],
                        title: "No date".into(),
                        assignee: Some(scope.user()),
                        ..Common::default()
                    },
                    ..EventInput::default()
                }),
            )
            .await?;
        activities
            .create(
                &mut tx,
                &scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Task.tag()],
                        title: "Someone else's task".into(),
                        assignee: Some(2),
                        ..Common::default()
                    },
                    due_at: Some(now),
                    ..EventInput::default()
                }),
            )
            .await?;
        activities
            .create(
                &mut tx,
                &scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Call.tag()],
                        title: "Call the buyer".into(),
                        related: Some(company.clone()),
                        assignee: Some(scope.user()),
                        ..Common::default()
                    },
                    starts_at: Some(now.checked_add(1.hours()).map_err(|_| "a time")?),
                    ends_at: Some(now.checked_add(2.hours()).map_err(|_| "a time")?),
                    status: Some(Status::Scheduled),
                    direction: Some(Direction::Outbound),
                    ..EventInput::default()
                }),
            )
            .await?;
        let note = activities
            .create(
                &mut tx,
                &scope,
                &Draft::event(&EventInput {
                    common: Common {
                        tags: vec![Shape::Note.tag()],
                        title: "Shared note".into(),
                        related: Some(company.clone()),
                        shared: true,
                        assignee: Some(scope.user()),
                        ..Common::default()
                    },
                    ..EventInput::default()
                }),
            )
            .await?;
        tx.commit().await?;
        // The happened event a shared note records: version 2 carries the
        // tags, and the version 1 fields are still there for its readers.
        let client = db.get().await?;
        let row = client
            .query_one(
                "SELECT version,payload FROM base_events WHERE tenant_id=1 AND name='core/activity.happened' AND payload->>'activity'=$1 ORDER BY id DESC LIMIT 1",
                &[&note.id.to_string()],
            )
            .await?;
        assert_eq!(row.get::<_, i32>(0), 2, "the happened payload is version 2");
        let payload: serde_json::Value = row.get(1);
        assert_eq!(payload["tags"], serde_json::json!(["note"]));
        assert_eq!(payload["kind"], "note", "the version 1 field is kept");
        assert_eq!(payload["happened"], "note.added");
    }

    let until = now
        .checked_add(jiff::SignedDuration::from_hours(8 * 24))
        .map_err(|error| format!("a window: {error}"))?;
    let work: MyWork = activities.my_work(db, &scope, until).await?;
    let titles: Vec<&str> = work
        .entries
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(
        titles,
        ["Overdue follow-up", "Send the quotation", "Call the buyer"],
        "oldest open work first, without undated, far or reassigned tasks"
    );
    assert!(work.entries.iter().any(|item| {
        item.title == "Send the quotation"
            && item
                .related
                .as_ref()
                .is_some_and(|related| related.kind == "company" && related.id == "1")
    }));
    assert_eq!(work.total, 3);

    let recent = {
        let client = db.get().await?;
        records
            .remember_open(&**client, &scope, "/companies/1")
            .await?;
        records
            .remember_open(&**client, &scope, "/companies/1")
            .await?;
        records
            .remember_open(&**client, &scope, "/not-a-record")
            .await?;
        records.recently_opened(&**client, &scope).await?
    };
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].kind, "company");
    assert_eq!(recent[0].id, "1");
    let named = records.resolve(db, &scope, &recent).await?;
    assert_eq!(named[0].label.as_deref(), Some("Company 001"));
    let client = db.get().await?;
    client
        .execute(
            "INSERT INTO base_settings(key, tenant_id, scope_type, scope_id, value, is_encrypted) VALUES ('ui.dashboard.layout', 1, 'user', $1, '[\"b\", \"a\"]', false)",
            &[&scope.user()],
        )
        .await?;
    client
        .batch_execute(include_str!(
            "../../../base/dashboard/migrations/001-home-panels.sql"
        ))
        .await?;
    let kept: bool = client
        .query_one(
            "SELECT value = '[\"my-work\", \"recently-opened\", \"b\", \"a\"]'::jsonb FROM base_settings WHERE key = 'ui.dashboard.layout' AND tenant_id = 1 AND scope_id = $1",
            &[&scope.user()],
        )
        .await?
        .get(0);
    assert!(
        kept,
        "a saved grid gains both panels in front of its own ids"
    );
    println!("home work: my work and recently opened");
    Ok(())
}
