//! Owner-supplied choice controls on System Settings, on a disposable,
//! migrated database; no test harness. This example declares one string, one
//! list and one map setting with a choice contribution each, installs the
//! walkthrough fixture and serves the app, so a person can open
//! `/system/settings` and use a Select, a MultiSelect and a keyed choice.
//!
//!   BILIBI_DISPOSABLE_CHOICES_DEMO=yes DATABASE_URL=... \
//!   APP_ORIGIN=http://127.0.0.1:PORT BIND_ADDR=127.0.0.1:PORT \
//!     cargo run -p bilibi-settings-editor --example choices
//!
//! Sign in as admin@example.test (the fixture password).
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Target, ValueType, DEFINITIONS};
use bilibi_settings_editor::{
    ChoiceControl, ChoiceFuture, ChoiceSetting, ChoiceSource, CHOICE_SETTINGS,
};
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::{json, Value};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Outcome<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const MODE: &str = "walkthrough.choice_mode";
const COMPANIES: &str = "walkthrough.choice_companies";
const LEVELS: &str = "walkthrough.choice_levels";
const GLOBAL: &[ScopeKind] = &[ScopeKind::Global];

const fn provenance() -> Provenance {
    Provenance {
        module: "base/settings_editor",
        source: file!(),
        line: line!(),
    }
}

const fn editor(label: &'static str, help: &'static str) -> Option<Editor> {
    Some(Editor {
        group: "Walkthrough choices",
        label,
        help,
        capability: None,
        reveal_duration_ms: 5_000,
    })
}

fn list(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

fn map(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.values().all(Value::is_string))
}

/// The fixture's companies, read for the signed-in tenant: an owner-supplied
/// list that changes with the tenant's own data.
fn company_choices<'a>(
    client: &'a dyn ReadClient,
    scope: &'a Scope,
    _target: Target,
) -> ChoiceFuture<'a> {
    Box::pin(async move {
        let rows = client
            .query(
                "SELECT name, id::text FROM companies WHERE tenant_id = $1 ORDER BY id LIMIT 20",
                &[&scope.tenant()],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
            .collect())
    })
}

inventory::submit! { Contribution::new(DEFINITIONS, MODE, provenance(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: GLOBAL, default: || json!("fast"), nullable: false,
    encrypted: false, minimum: None, maximum: None, validator: None,
    editor: editor("Choice mode", "One value from a fixed list."),
})) }
inventory::submit! { Contribution::new(CHOICE_SETTINGS, MODE, provenance(), &ChoiceSetting {
    control: ChoiceControl::Select(ChoiceSource::Fixed(&[("Fast", "fast"), ("Careful", "careful")])),
}) }

inventory::submit! { Contribution::new(DEFINITIONS, COMPANIES, provenance(), &Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: GLOBAL, default: || json!([]), nullable: false,
    encrypted: false, minimum: None, maximum: None,
    validator: Some(bilibi_settings::Validator { accepts: list, message: "Choose companies from the list" }),
    editor: editor("Companies to keep", "Any number of the tenant's companies."),
})) }
inventory::submit! { Contribution::new(CHOICE_SETTINGS, COMPANIES, provenance(), &ChoiceSetting {
    control: ChoiceControl::MultiSelect(ChoiceSource::Owner(company_choices)),
}) }

inventory::submit! { Contribution::new(DEFINITIONS, LEVELS, provenance(), &Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: GLOBAL, default: || json!({}), nullable: false,
    encrypted: false, minimum: None, maximum: None,
    validator: Some(bilibi_settings::Validator { accepts: map, message: "Choose a level for each company" }),
    editor: editor("Minimum level by company", "One level per company, or none."),
})) }
inventory::submit! { Contribution::new(CHOICE_SETTINGS, LEVELS, provenance(), &ChoiceSetting {
    control: ChoiceControl::Keyed {
        keys: ChoiceSource::Owner(company_choices),
        values: ChoiceSource::Fixed(&[("Low", "low"), ("Medium", "medium"), ("High", "high")]),
    },
}) }

#[tokio::main]
async fn main() -> Outcome {
    if std::env::var("BILIBI_DISPOSABLE_CHOICES_DEMO").as_deref() != Ok("yes") {
        return Err(
            "Set BILIBI_DISPOSABLE_CHOICES_DEMO=yes and point DATABASE_URL at a disposable database."
                .into(),
        );
    }
    let env = |key: &str| -> Outcome<String> {
        std::env::var(key).map_err(|_| format!("{key} is not set").into())
    };
    let pool = bilibi_database_pool::pool(&env("DATABASE_URL")?)
        .map_err(|error| format!("open the database: {error}"))?;
    let mut unit = pool.open();
    let db = &mut unit;
    let origin = env("APP_ORIGIN")?;
    let bind = env("BIND_ADDR")?;
    bilibi_walkthrough_fixture::install(db)
        .await
        .map_err(|error| format!("install the walkthrough fixture: {error}"))?;
    db.get_mut()
        .await
        .map_err(|error| format!("connect: {error}"))?
        .execute(
            "INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING",
            &[],
        )
        .await
        .map_err(|error| format!("appoint the operator: {error}"))?;
    let app =
        bilibi_web::App::new(&pool, &origin).map_err(|error| format!("build the app: {error}"))?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")
        .map_err(|error| format!("find the grants service: {error}"))?
        .reconcile(db)
        .await
        .map_err(|error| format!("reconcile grants: {error}"))?;
    db.release();
    println!(
        "Sign in at {origin} as admin@example.test and open {origin}/system/settings, then Walkthrough choices."
    );
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    axum::serve(listener, bilibi_web::staff_router(app))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
