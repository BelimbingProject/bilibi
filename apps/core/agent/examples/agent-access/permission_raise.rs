//! Confirming a permission raise on `/ai/confirm/{id}` (ADR 43): no 2FA code
//! while Step-up is off for raising a permission, which is the default, and the
//! code step applies once the tenant turns it on.

use super::Checked;
use bilibi_agent::{AgentAccess, AgentClaims, STEP_UP_PERMISSION};
use bilibi_agent_api::{
    plans::{PlanAuthority, PlannedOperation, Plans},
    Registry,
};
use bilibi_database::{Db, Error};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::json;

pub(super) struct Fixture<'a> {
    pub plans: &'a Plans,
    pub registry: &'a Registry,
    pub pages: &'a PageService<Scope, Error>,
    pub grants: &'a AgentAccess,
    /// The claims of the connection whose permission is raised.
    pub claims: &'a AgentClaims,
    pub authority: &'a dyn PlanAuthority,
    /// The signed-in person who owns the connection.
    pub actor: &'a Scope,
    pub connection_id: i64,
}

pub(super) async fn check(db: &mut Db, fixture: Fixture<'_>) -> Checked<()> {
    println!("\n== permission raise confirmation ==");
    // The rest of the walkthrough carries on from the level found here.
    let found = level(db, &fixture).await?;

    // Step-up is off for this operation: the person confirms with one button.
    let id = raise(db, &fixture).await?;
    let mut page = open(db, &fixture, &id).await?;
    let shown = refresh(db, &fixture, &mut *page).await?;
    let confirmed = send(db, &fixture, &mut *page, json!({"type": "confirm"})).await?;
    if shown.contains("ai-confirm-code")
        || !shown.contains("Raise permission<")
        || !confirmed.contains("Permission raised")
        || level(db, &fixture).await? != "skip_review"
    {
        return Err("a raise with Step-up off must confirm without a 2FA code".into());
    }
    let status = status(db, &fixture, &id).await?;
    if status["status"] != "confirmed" || status["step_up_window_opened"] != false {
        return Err(format!("the AI was told a 2FA window opened: {status}").into());
    }
    println!("Step-up off: confirmed with no code, no 2FA window opened");

    // The tenant turned it on: no code or a wrong code changes nothing.
    db.get()
        .await?
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('step_up.policy',$1,'tenant',$1,$2,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
            &[&fixture.actor.tenant(), &json!({STEP_UP_PERMISSION: "on"})],
        )
        .await?;
    let id = raise(db, &fixture).await?;
    let mut page = open(db, &fixture, &id).await?;
    let shown = refresh(db, &fixture, &mut *page).await?;
    let missing = send(db, &fixture, &mut *page, json!({"type": "confirm"})).await?;
    let wrong = send(
        db,
        &fixture,
        &mut *page,
        json!({"type": "confirm", "code": "walkthrough.factor:000000"}),
    )
    .await?;
    if !shown.contains("ai-confirm-code")
        || !shown.contains("Raise permission with 2FA")
        || !missing.contains("Enter the current 6-digit code")
        || !wrong.contains("That code was not accepted")
        || level(db, &fixture).await? != "review"
    {
        return Err("a raise with Step-up on must need a valid 2FA code".into());
    }
    let confirmed = send(
        db,
        &fixture,
        &mut *page,
        json!({"type": "confirm", "code": "walkthrough.factor:123456"}),
    )
    .await?;
    let status = self::status(db, &fixture, &id).await?;
    if !confirmed.contains("Permission raised")
        || level(db, &fixture).await? != "skip_review"
        || status["step_up_window_opened"] != true
    {
        return Err(format!("a valid code must raise the permission: {status}").into());
    }
    println!("Step-up on: refused without a valid code, confirmed with one");

    db.get()
        .await?
        .execute(
            "DELETE FROM base_settings WHERE key='step_up.policy' AND tenant_id=$1",
            &[&fixture.actor.tenant()],
        )
        .await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM base_step_up_agent_windows WHERE connection_id=$1",
            &[&fixture.connection_id],
        )
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level=$2 WHERE id=$1",
            &[&fixture.connection_id, &found],
        )
        .await?;
    Ok(())
}

/// Lowers the connection, then asks for Save without asking as the AI does.
async fn raise(db: &mut Db, fixture: &Fixture<'_>) -> Checked<String> {
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='review' WHERE id=$1",
            &[&fixture.connection_id],
        )
        .await?;
    let scope = agent(db, fixture).await?;
    let committed = fixture
        .plans
        .commit(
            db,
            &scope,
            fixture.authority,
            &[PlannedOperation {
                key: "core.agent.permission.set".into(),
                input: json!({"level": "skip_review"}),
            }],
        )
        .await?;
    Ok(committed["results"][0]["result"]["result"]["confirm_id"]
        .as_str()
        .ok_or(Error::Internal)?
        .to_owned())
}

/// The connection's agent scope as it stands now.
async fn agent(db: &mut Db, fixture: &Fixture<'_>) -> Checked<Scope> {
    Ok(fixture
        .grants
        .seal(db, fixture.claims, "permission-raise", None)
        .await?)
}

async fn level(db: &mut Db, fixture: &Fixture<'_>) -> Checked<String> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT permission_level FROM core_agent_connections WHERE id=$1",
            &[&fixture.connection_id],
        )
        .await?
        .get(0))
}

async fn status(db: &mut Db, fixture: &Fixture<'_>, id: &str) -> Checked<serde_json::Value> {
    let scope = agent(db, fixture).await?;
    let answer = fixture
        .registry
        .read(
            db,
            &scope,
            "core.agent.confirm.status",
            &json!({"confirm_id": id, "wait_seconds": 0}),
        )
        .await?;
    Ok(answer["result"].clone())
}

async fn open(
    db: &mut Db,
    fixture: &Fixture<'_>,
    id: &str,
) -> Checked<Box<dyn LiveState<Scope, Error>>> {
    let path = std::collections::HashMap::from([("confirm".to_owned(), id.to_owned())]);
    let query = std::collections::HashMap::new();
    Ok(fixture
        .pages
        .0
        .mount(PageRequest {
            db,
            operation: "confirm",
            scope: Some(fixture.actor),
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?)
}

async fn refresh(
    db: &mut Db,
    fixture: &Fixture<'_>,
    page: &mut dyn LiveState<Scope, Error>,
) -> Checked<String> {
    Ok(page
        .update(LiveRequest {
            scope: fixture.actor,
            credential: "walkthrough-1-1",
            input: LiveInput::Refresh,
            db,
        })
        .await?
        .html)
}

async fn send(
    db: &mut Db,
    fixture: &Fixture<'_>,
    page: &mut dyn LiveState<Scope, Error>,
    event: serde_json::Value,
) -> Checked<String> {
    Ok(page
        .update(LiveRequest {
            scope: fixture.actor,
            credential: "walkthrough-1-1",
            input: LiveInput::Event(&event),
            db,
        })
        .await?
        .html)
}
