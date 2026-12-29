//! Manual walkthrough of the device, consent, token, refresh, replay,
//! revocation and PKCE flows against an explicitly supplied disposable
//! database, run after the host's `migrate`. No test harness or
//! assertions; every outcome is printed for inspection. Clock-dependent waits
//! are replaced by explicit SQL time travel on the disposable rows, and each
//! such step says so. Raw codes and tokens are never printed in full.
use bilibi_agent::{
    code_challenge, normalize_user_code, AgentAccess, AgentClaims, AuthorizeParams,
    ClientRegistration, CodeExchange, Decision, OAuthError, Throttle, CLIENT_ID, LIST_CONNECTIONS,
    REVOKE_CONNECTION, SEEN_LIMIT, SET_HANDLE, SWITCH_OFF_CONNECTION,
};
use bilibi_agent_api::{
    plans::{CommitReview, PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_audit::RequestInfo;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_module_registry::Services;
use bilibi_tenancy::{Authentication, ProofFuture, Scope};
use bilibi_user::UserService;
use serde_json::json;
use std::time::{Duration, Instant, SystemTime};
use tokio_postgres::{Client, Transaction};

#[path = "agent-access/first_desk.rs"]
mod first_desk;
#[path = "agent-access/permission_raise.rs"]
mod permission_raise;
#[path = "agent-access/provider_lock.rs"]
mod provider_lock;

struct WalkthroughFactor;
impl bilibi_step_up::Provider for WalkthroughFactor {
    fn enrolled<'a>(
        &'a self,
        _: &'a dyn bilibi_tenancy::ProofClient,
        account: bilibi_step_up::FactorAccount,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async move { Ok(account.tenant() == 1 && account.user() == 1) })
    }
    fn start<'a>(
        &'a self,
        _: &'a Scope,
        _: bilibi_step_up::Purpose<'a>,
    ) -> ProofFuture<'a, bilibi_step_up::Challenge> {
        Box::pin(async {
            Ok(bilibi_step_up::Challenge {
                availability: bilibi_step_up::Availability::Ready,
                masked_destination: None,
                retry_after_seconds: None,
            })
        })
    }
    fn spend<'a>(
        &'a self,
        _: &'a Scope,
        code: &'a str,
        _: bilibi_step_up::Purpose<'a>,
    ) -> ProofFuture<'a, bilibi_step_up::Spent> {
        Box::pin(async move {
            Ok(if code == "123456" {
                bilibi_step_up::Spent::Accepted
            } else {
                bilibi_step_up::Spent::Rejected
            })
        })
    }
    fn prompt<'a>(&'a self, _: &'a Scope, _: &'a str) -> ProofFuture<'a, String> {
        Box::pin(async { Ok("/walkthrough".into()) })
    }
    fn setup<'a>(&'a self, _: &'a Scope, _: &'a str) -> ProofFuture<'a, String> {
        Box::pin(async { Ok("/walkthrough".into()) })
    }
    fn lifecycle<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: bilibi_step_up::FactorAccount,
        _: bilibi_step_up::Lifecycle,
    ) -> ProofFuture<'a, Vec<bilibi_database::Change>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct AgentPlan<'a> {
    grants: &'a AgentAccess,
    claims: &'a AgentClaims,
}
impl PlanAuthority for AgentPlan<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .grants
                .prove(tx, self.claims, true, "workplace-proof", None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}
fn reference_operation(value: i64, version: i64) -> PlannedOperation {
    PlannedOperation {
        key: "base.agent_api.reference.write".into(),
        input: json!({"value":value,"expected_version":version}),
    }
}
async fn check_deskless_contact_review(
    db: &mut Db,
    services: &Services,
    authentication: &Authentication,
    grants: &AgentAccess,
    registry: &Registry,
    plans: &Plans,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use bilibi_agent_api::mcp::{self, Outcome, Session};

    // Disposable fixture: active Core Admin, with the same no-Person/no-desk
    // shape as a newly admitted tenant admin. Do this after the desk tests.
    db.get()
        .await?
        .batch_execute(
            "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=6;
             UPDATE users SET person_id=NULL,last_desk_id=NULL WHERE tenant_id=1 AND id=6",
        )
        .await?;
    let actor = authentication
        .authenticate(&**db.get().await?, 1, 6, "walkthrough".into())
        .await?;
    let (deskless_id, tokens) = connect(db, grants, &actor, "Deskless contact review").await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='review' WHERE id=$1",
            &[&deskless_id],
        )
        .await?;
    let claims = grants.authenticate(db, &tokens.access_token, None).await?;
    let scope = grants
        .seal(db, &claims, "deskless-contact-review", None)
        .await?;
    if scope.actor().person().is_some() || scope.current_company().is_some() {
        return Err("contact regression must use an unlinked membership with no desk".into());
    }
    let authority = AgentPlan {
        grants,
        claims: &claims,
    };
    let step_up = services.get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    let reviews = services.get::<bilibi_agent_api::Reviews>("base/agent_api.reviews")?;
    let session = || Session {
        scope: &scope,
        authority: &authority,
        step_up: &step_up,
        reviews: &reviews,
        chat: None,
    };
    let key = "core.person.create";
    let entries: Vec<_> = (1..=19)
        .map(|i| json!({"name":format!("Deskless Review Contact {i}"),"kind":"human","phone":format!("+60 12 500 {i:04}")}))
        .collect();
    let operations: Vec<_> = entries
        .iter()
        .cloned()
        .map(|input| PlannedOperation {
            key: key.into(),
            input,
        })
        .collect();
    let mut mixed = operations[..1].to_vec();
    mixed.push(PlannedOperation {
        key: "core.affiliation.create".into(),
        input: json!({"person_id":1,"organisation_id":1,"title":"Deskless"}),
    });
    // ADR 19: a desk is not a grant. A contact and its link to a company
    // belong to no one workplace, so neither step asks for a desk.
    let preview = plans.preview(db, &authority, &mixed).await?;
    if preview["valid"] != true {
        return Err(format!("a deskless contact-and-link plan was refused: {preview}").into());
    }
    println!("Deskless plan with a contact and a company link previews without a desk");
    let load_plan = mcp::card_call(
        db,
        registry,
        plans,
        session(),
        "plan",
        json!({"operations":[{"key":"base.bulk_data.import.load","input":{
            "record_type":"core/person.contacts",
            "columns":["name"], "rows":[["Deskless bulk fixture"]],
            "dry_run":true
        }}]}),
    )
    .await?;
    if load_plan["structuredContent"]["valid"] != true {
        return Err(format!(
            "a deskless fast-load dry run was refused: {}",
            load_plan["structuredContent"]
        )
        .into());
    }
    println!("MCP deskless fast load plans its dry run without a desk");

    let Outcome::Reply(open) = mcp::dispatch(
        db,
        registry,
        plans,
        Some(session()),
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"review_entries","arguments":{"key":key,"entries":[entries[0]]}
        }}),
    )
    .await
    else {
        return Err("could not open the deskless contact review".into());
    };
    let review_id = open["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or("deskless contact review did not return an ID")?;
    let ids = [review_id.to_owned()];
    for (reader, expected) in [(&actor, Some("Deskless Review Contact 1")), (&scope, None)] {
        let pending = reviews
            .list_pending(&**db.get().await?, reader, 1, 0, Some(&ids))
            .await?;
        if pending.len() != 1 || pending[0].draft_name.as_deref() != expected {
            return Err("only the browser should receive the proposed contact name".into());
        }
    }
    // Simulate losing the first response to a correction. Commit using the
    // recovered card, then retry again before the client reports completion.
    let correction = json!({"key":key,"entries":entries,"replaces":review_id});
    let mut replacement = None;
    for _ in 0..2 {
        let card =
            bilibi_agent_api::open_review(db, registry, plans, &session(), correction.clone())
                .await
                .map_err(|e| e.into_error())?;
        let id = card["review_id"].as_str().ok_or("replacement missing ID")?;
        if id == review_id
            || replacement.as_deref().is_some_and(|prior| prior != id)
            || !card["review_url"]
                .as_str()
                .is_some_and(|url| url.ends_with(id))
        {
            return Err("a replacement retry must recover the same review and URL".into());
        }
        replacement = Some(id.to_owned());
    }
    let review_id = replacement.ok_or("missing replacement")?;
    let mut different = correction.clone();
    different["entries"][0]["name"] = json!("Different proposal");
    if bilibi_agent_api::open_review(db, registry, plans, &session(), different)
        .await
        .is_ok()
    {
        return Err("a different correction cannot reuse the same predecessor".into());
    }
    let checked = mcp::card_call(
        db,
        registry,
        plans,
        session(),
        "plan",
        json!({"operations":operations}),
    )
    .await?;
    let plan = &checked["structuredContent"];
    if plan["valid"] != true
        || !plan["work_company_id"].is_null()
        || plan["results"].as_array().map(Vec::len) != Some(19)
    {
        return Err("deskless contact review did not validate all 19 entries".into());
    }
    let unreviewed = mcp::card_call(
        db,
        registry,
        plans,
        session(),
        "commit",
        json!({"operations":operations,"without_review":true,"request_key":plan["request_key"]}),
    )
    .await?;
    if unreviewed["structuredContent"]["error"] != "review_required" {
        return Err(
            "deskless contact creation must still honor the connection's review requirement".into(),
        );
    }
    let saved = mcp::card_call(
        db,
        registry,
        plans,
        session(),
        "commit",
        json!({"operations":operations,"review_id":review_id}),
    )
    .await?;
    if saved["structuredContent"]["results"]
        .as_array()
        .map(Vec::len)
        != Some(19)
    {
        return Err("the reviewed contact write did not return all 19 results".into());
    }
    let count: i64 = db.get().await?.query_one(
        "SELECT count(*) FROM persons WHERE tenant_id=1 AND name LIKE 'Deskless Review Contact %'",
        &[],
    ).await?.get(0);
    if count != 19 {
        return Err(
            "exactly the 19 reviewed contacts must be persisted in the owning tenant".into(),
        );
    }
    if bilibi_agent_api::open_review(db, registry, plans, &session(), correction)
        .await
        .is_ok()
    {
        return Err("a replacement retry must not reopen saved rows".into());
    }
    grants.revoke(db, &actor, deskless_id).await?;
    let ended = db
        .get()
        .await?
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE id=$3 AND status='cancelled'
            AND jsonb_array_length(record_refs)=19 AND card='{}' AND original_operations='[]'
            AND committed_batches='[]')
         FROM base_agent_api_reviews WHERE tenant_id=$1 AND connection_id=$2",
            &[&scope.tenant(), &deskless_id, &review_id],
        )
        .await?;
    if ended.get::<_, i64>(0) != 2 || ended.get::<_, i64>(1) != 1 {
        return Err("revocation must retain one receipt and leave no extra draft".into());
    }
    println!(
        "19 reviewed contacts saved by deskless Core Admin; direct bypass and mixed work refused"
    );
    Ok(())
}

fn outcome<T>(result: &std::result::Result<T, OAuthError>) -> String {
    match result {
        Ok(_) => "ok".into(),
        Err(error) => format!("refused: {error}"),
    }
}
/// A fixed-width hint that proves a value changed without revealing it.
fn hint(value: &str) -> String {
    format!("{}…({} chars)", &value[..6], value.len())
}
async fn stored_plaintext(client: &Client, table: &str, raw: &str) -> Result<bool> {
    let sql =
        format!("SELECT coalesce(bool_or(t::text LIKE '%' || $1 || '%'), false) FROM {table} t");
    Ok(client.query_one(&sql, &[&raw]).await?.get(0))
}
async fn connection_state(client: &Client, id: i64) -> Result<String> {
    let row = client
        .query_one(
            "SELECT revoked_at IS NOT NULL, expires_at>now(), (SELECT count(*) FROM core_agent_tokens WHERE connection_id=$1), (SELECT count(*) FROM core_agent_tokens WHERE connection_id=$1 AND used_at IS NOT NULL) FROM core_agent_connections WHERE id=$2",
            &[&id, &id],
        )
        .await?;
    Ok(format!(
        "revoked={} unexpired={} tokens={} spent={}",
        row.get::<_, bool>(0),
        row.get::<_, bool>(1),
        row.get::<_, i64>(2),
        row.get::<_, i64>(3)
    ))
}
/// One approved device connection, polled after its receipt is due.
async fn connect(
    db: &mut Db,
    grants: &AgentAccess,
    actor: &Scope,
    label: &str,
) -> std::result::Result<(i64, bilibi_agent::TokenResponse), OAuthError> {
    let start = grants.start_device(db, CLIENT_ID, label).await?;
    grants
        .decide(db, actor, &start.user_code, Decision::Approve)
        .await?;
    // Time travel: the client is allowed to poll now.
    db.get()
        .await
        .map_err(Error::from)?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await
        .map_err(Error::from)?;
    let tokens = grants.exchange(db, CLIENT_ID, &start.device_code).await?;
    let id: i64 = db
        .get()
        .await
        .map_err(Error::from)?
        .query_one(
            "SELECT max(id) FROM core_agent_connections WHERE agent_id=$1",
            &[&label],
        )
        .await
        .map_err(Error::from)?
        .get(0);
    Ok((id, tokens))
}
/// The session row a browser sign-in writes (its id the token's digest); a
/// credential reset ends it.
async fn sign_in_session(client: &Client, tenant: i64, user: i64) -> Result<()> {
    let id = bilibi_base::session::session_id(&format!("walkthrough-{tenant}-{user}"));
    client
        .execute(
            "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,$2,$3,'walkthrough',now()+interval '24 hours','portable') ON CONFLICT (id) DO NOTHING",
            &[&id, &tenant, &user],
        )
        .await?;
    Ok(())
}
async fn check_connections_ui(
    db: &mut Db,
    scope: &Scope,
    page: &mut dyn bilibi_ui::page::LiveState<Scope, Error>,
    id: i64,
) -> Result<()> {
    use bilibi_ui::page::{LiveInput, LiveRequest};

    let original: String = db
        .get()
        .await?
        .query_one(
            "SELECT COALESCE(display_label, agent_id) FROM core_agent_connections WHERE id = $1",
            &[&id],
        )
        .await?
        .get(0);
    let initial = page
        .update(LiveRequest {
            scope,
            credential: "walkthrough-1-1",
            input: LiveInput::Refresh,
            db,
        })
        .await?
        .html;
    let status_cell = format!("id=\"agent-connections-cell-{id}-status\"");
    let last_used_cell = format!("id=\"agent-connections-cell-{id}-last_used\"");
    let refusal_cell = format!("id=\"agent-connections-cell-{id}-latest_refusal\"");
    let cell = |html: &str, id: &str| -> Option<String> {
        html.split_once(id)
            .and_then(|(_, rest)| rest.split_once("</td>"))
            .map(|(cell, _)| cell.to_owned())
    };
    let status = cell(&initial, &status_cell).ok_or(Error::Internal)?;
    let last_used = cell(&initial, &last_used_cell).ok_or(Error::Internal)?;
    let initial_refusal = cell(&initial, &refusal_cell).ok_or(Error::Internal)?;
    let refusal_body = initial_refusal
        .split_once('>')
        .map(|(_, body)| body)
        .unwrap_or("");
    let setup = initial.find("How to connect your AI bot to Bilibi");
    let trouble = initial.find("Trouble connecting?");
    let role_caps = initial.find("AI permission limits by role");
    let primary = initial.find("id=\"ai-device\"").is_some_and(|at| {
        initial[at..]
            .find('>')
            .is_some_and(|end| initial[at..at + end].contains("bg-action"))
    });
    if !status.contains(&format!("id=\"connection-toggle-{id}\""))
        || !initial.contains(&format!(
            "id=\"connection-label-{id}\" data-hook=\"InlineEdit\""
        ))
        || initial.contains("rename-connection-dialog")
        || !matches!((setup, trouble, role_caps), (Some(a), Some(b), Some(c)) if a < b && b < c)
        || !initial.contains("chat_next")
        || initial.contains("Test connection")
        || status.contains("Connected")
        || !last_used.contains("Not used yet")
        || !refusal_body.is_empty()
        || !primary
    {
        return Err(Error::Internal);
    }

    let changed = "Walkthrough app name";
    for (expected, value, status) in [
        (original.as_str(), "", "error"),
        (original.as_str(), changed, "saved"),
        (original.as_str(), "Stale rename", "conflict"),
        (changed, original.as_str(), "saved"),
    ] {
        let event = json!({
            "type": "rename_connection_label", "id": id.to_string(), "field": "label",
            "original": expected, "value": value,
        });
        let html = page
            .update(LiveRequest {
                scope,
                credential: "walkthrough-1-1",
                input: LiveInput::Event(&event),
                db,
            })
            .await?
            .html;
        let field = format!("id=\"connection-label-{id}\" data-hook=\"InlineEdit\"");
        let state = html
            .split_once(&field)
            .and_then(|(_, rest)| rest.split_once('>'))
            .map(|(state, _)| state)
            .ok_or(Error::Internal)?;
        if !state.contains(&format!("data-status=\"{status}\"")) {
            return Err(Error::Internal);
        }
        if status == "conflict" && !state.contains("data-value=\"Walkthrough app name\"") {
            return Err(Error::Internal);
        }
    }
    // A connection that has been used shows the real Last used time, and no
    // control claims the bot is live now: Test connection is gone, and a
    // switched-off connection keeps its history without saying Connected.
    let used_at = SystemTime::now();
    db.get().await?.execute(
        "INSERT INTO base_integration_exchanges(public_id,tenant_id,direction,system,operation,endpoint,path,response_status,outcome,user_id,connection_id,occurred_at) VALUES($1,$2,'incoming','bilibi','hello','/mcp','/mcp',200,'success',$3,$4,$5)",
        &[
            &format!("walkthrough-{id}"),
            &scope.tenant(),
            &scope.user(),
            &id.to_string(),
            &used_at,
        ],
    )
    .await?;
    let used = page
        .update(LiveRequest {
            scope,
            credential: "walkthrough-1-1",
            input: LiveInput::Refresh,
            db,
        })
        .await?
        .html;
    let used_status = cell(&used, &status_cell).ok_or(Error::Internal)?;
    let used_last = cell(&used, &last_used_cell).ok_or(Error::Internal)?;
    if used_last.contains("Not used yet")
        || used_status.contains("Connected")
        || used.contains("Test connection")
    {
        return Err(Error::Internal);
    }
    let switch_off = json!({"type": "switch_off", "id": id.to_string()});
    let off = page
        .update(LiveRequest {
            scope,
            credential: "walkthrough-1-1",
            input: LiveInput::Event(&switch_off),
            db,
        })
        .await?
        .html;
    let off_status = cell(&off, &status_cell).ok_or(Error::Internal)?;
    let off_last = cell(&off, &last_used_cell).ok_or(Error::Internal)?;
    if !off_status.contains("aria-checked=\"false\"")
        || off_status.contains("Connected")
        || off_last.contains("Not used yet")
    {
        return Err(Error::Internal);
    }
    let switch_on = json!({"type": "switch_on", "id": id.to_string()});
    page.update(LiveRequest {
        scope,
        credential: "walkthrough-1-1",
        input: LiveInput::Event(&switch_on),
        db,
    })
    .await?;
    // A revoked connection with an empty handle omits bare "@" and omits "Latest refusal: None",
    // while a recorded refusal still renders in Latest refusal.
    let revoked_id: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO core_agent_connections(tenant_id,user_id,identity_id,client_id,agent_id,handle,approved_client,revoked_at,end_reason) \
             VALUES($1,$2,$2,'bilibi-native','Revoked empty handle',NULL,'Chrome on Linux',now(),NULL) RETURNING id",
            &[&scope.tenant(), &scope.user()],
        )
        .await?
        .get(0);
    // Ended connections stay out of the table until the person asks for them.
    let row_handle = format!("id=\"agent-connections-cell-{revoked_id}-handle\"");
    let hidden = page
        .update(LiveRequest {
            scope,
            credential: "walkthrough-1-1",
            input: LiveInput::Refresh,
            db,
        })
        .await?
        .html;
    if cell(&hidden, &row_handle).is_some() {
        return Err(Error::Internal);
    }
    let show_earlier = json!({"type": "show_earlier"});
    let after_revoked = page
        .update(LiveRequest {
            scope,
            credential: "walkthrough-1-1",
            input: LiveInput::Event(&show_earlier),
            db,
        })
        .await?
        .html;
    let revoked_handle = cell(&after_revoked, &row_handle).ok_or(Error::Internal)?;
    let revoked_refusal = cell(
        &after_revoked,
        &format!("id=\"agent-connections-cell-{revoked_id}-latest_refusal\""),
    )
    .ok_or(Error::Internal)?;
    fn body_of(td: &str) -> &str {
        td.split_once('>').map(|(_, body)| body).unwrap_or("")
    }
    if !body_of(&revoked_handle).is_empty() || !body_of(&revoked_refusal).is_empty() {
        return Err(Error::Internal);
    }
    db.get()
        .await?
        .execute(
            "INSERT INTO core_agent_connection_refusals(connection_id,tenant_id,reason,occurred_at) \
             VALUES($1,$2,'ai_switched_off',now())",
            &[&revoked_id, &scope.tenant()],
        )
        .await?;
    let with_refusal = page
        .update(LiveRequest {
            scope,
            credential: "walkthrough-1-1",
            input: LiveInput::Refresh,
            db,
        })
        .await?
        .html;
    let shown_refusal = cell(
        &with_refusal,
        &format!("id=\"agent-connections-cell-{revoked_id}-latest_refusal\""),
    )
    .ok_or(Error::Internal)?;
    if !shown_refusal.contains("switched off") {
        return Err(Error::Internal);
    }
    db.get()
        .await?
        .execute(
            "DELETE FROM core_agent_connections WHERE id = $1",
            &[&revoked_id],
        )
        .await?;
    println!(
        "AI Connect: inline rename, validation, stale edit, honest Last used (also while switched off), no live Connected claim, empty refusal/handle omission, Status switch and admin placement passed"
    );
    Ok(())
}

struct RoleCapCheck<'a> {
    plans: &'a Plans,
    registry: &'a Registry,
    grants: &'a AgentAccess,
    claims: &'a AgentClaims,
    authority: &'a AgentPlan<'a>,
    actor: &'a Scope,
    connection_id: i64,
    custom_role_id: i64,
}

type Checked<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Raises a role cap as a person does: on the AI Connect page.
async fn raise_cap_in_browser(
    db: &mut Db,
    actor: &Scope,
    page: &mut dyn bilibi_ui::page::LiveState<Scope, Error>,
    role: &str,
    level: &str,
) -> Checked<()> {
    use bilibi_ui::page::{LiveInput, LiveRequest};
    for event in [
        json!({"type": "role_cap", "role_code": role}),
        json!({"type": "confirm_role_cap", "level": level}),
    ] {
        page.update(LiveRequest {
            scope: actor,
            credential: "walkthrough-1-1",
            input: LiveInput::Event(&event),
            db,
        })
        .await?;
    }
    Ok(())
}

/// Lowering a role cap cancels only the unexpired pending raises that this
/// edit makes ineligible, against each connection's resulting workplace, and
/// audits each cancellation on its connection. Expired, unavailable and
/// unrelated requests are left for their own status check, and both review
/// surfaces say that the cancellation is permanent.
async fn check_role_cap_cancellation_scope(
    db: &mut Db,
    pool: &bilibi_database_pool::Pool,
    check: RoleCapCheck<'_>,
    page: &mut dyn bilibi_ui::page::LiveState<Scope, Error>,
) -> Checked<()> {
    use bilibi_ui::page::{LiveInput, LiveRequest};

    println!("\n== role-cap cancellation scope ==");
    let RoleCapCheck {
        plans,
        registry,
        grants,
        claims,
        authority,
        actor,
        connection_id,
        custom_role_id,
    } = check;
    let set_cap = async |db: &mut Db, scope: &Scope, role: &str, level: &str| -> Checked<()> {
        plans
            .commit(
                db,
                scope,
                authority,
                &[PlannedOperation {
                    key: bilibi_agent::SET_ROLE_CAP.into(),
                    input: json!({"role_code": role, "level": level}),
                }],
            )
            .await?;
        Ok(())
    };
    let raise = async |db: &mut Db, scope: &Scope| -> Checked<String> {
        let committed = plans
            .commit(
                db,
                scope,
                authority,
                &[PlannedOperation {
                    key: "core.agent.permission.set".into(),
                    input: json!({"level": "skip_review"}),
                }],
            )
            .await?;
        let result = &committed["results"][0]["result"]["result"];
        if result["status"] != "confirmation_required" {
            return Err("a permission raise must wait for 2FA".into());
        }
        Ok(result["confirm_id"]
            .as_str()
            .ok_or(Error::Internal)?
            .to_owned())
    };
    let stored = async |db: &mut Db, id: &str| -> Checked<String> {
        Ok(db
            .get()
            .await?
            .query_one(
                "SELECT status FROM core_agent_confirmations WHERE id=$1",
                &[&id],
            )
            .await?
            .get(0))
    };
    let reported = async |db: &mut Db, scope: &Scope, id: &str| -> Checked<String> {
        let status = registry
            .read(
                db,
                scope,
                "core.agent.confirm.status",
                &json!({"confirm_id": id, "wait_seconds": 0}),
            )
            .await?;
        Ok(status["result"]["status"]
            .as_str()
            .ok_or(Error::Internal)?
            .to_owned())
    };
    let add_role = async |db: &mut Db, code: &str| -> Checked<i64> {
        Ok(db
            .get()
            .await?
            .query_one(
                "INSERT INTO roles(tenant_id,name,code,is_system,grant_all,description) VALUES(1,$1,$1,false,false,'Walkthrough custom role') RETURNING id",
                &[&code],
            )
            .await?
            .get(0))
    };
    let permanent = "Restoring the cap does not reopen them";

    // Both review surfaces say that the cancellation is permanent.
    let preview = plans
        .preview(
            db,
            authority,
            &[PlannedOperation {
                key: bilibi_agent::SET_ROLE_CAP.into(),
                input: json!({"role_code": "ops_custom", "level": "review"}),
            }],
        )
        .await?;
    if preview["valid"] != true || !preview.to_string().contains(permanent) {
        return Err("the agent preview must say that cancelled raises stay cancelled".into());
    }
    let open = json!({"type": "role_cap", "role_code": "ops_custom"});
    let dialog = page
        .update(LiveRequest {
            scope: actor,
            credential: "walkthrough-1-1",
            input: LiveInput::Event(&open),
            db,
        })
        .await?
        .html;
    if !dialog.contains("id=\"role-cap-dialog\"")
        || !dialog.contains("permanently cancels pending permission raises")
        || !dialog.contains(permanent)
    {
        return Err("the browser dialog must say that cancelled raises stay cancelled".into());
    }
    let close = json!({"type": "cancel_role_cap"});
    page.update(LiveRequest {
        scope: actor,
        credential: "walkthrough-1-1",
        input: LiveInput::Event(&close),
        db,
    })
    .await?;
    println!("agent preview and browser dialog: cancelled raises stay cancelled");

    // An expired link is reported as expired, never cancelled by a cap write.
    let scope = grants.seal(db, claims, "cap-scope", None).await?;
    let expired = raise(db, &scope).await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_confirmations SET expires_at=now()-interval '1 second' WHERE id=$1",
            &[&expired],
        )
        .await?;
    set_cap(db, &scope, "ops_custom", "review").await?;
    let left = stored(db, &expired).await?;
    raise_cap_in_browser(db, actor, page, "ops_custom", "skip_review").await?;
    let shown = reported(db, &scope, &expired).await?;
    if left != "pending" || shown != "expired" {
        return Err(format!("an expired raise was {left}, then reported {shown}").into());
    }
    println!("expired raise left to expire: reported {shown}");

    // A raise the edit makes ineligible is cancelled and audited on its
    // connection, with no confirmation link or session in the facts.
    let since: i64 = db
        .get()
        .await?
        .query_one("SELECT coalesce(max(id),0) FROM base_audit_mutations", &[])
        .await?
        .get(0);
    let audited = raise(db, &scope).await?;
    set_cap(db, &scope, "ops_custom", "review").await?;
    let state = stored(db, &audited).await?;
    raise_cap_in_browser(db, actor, page, "ops_custom", "skip_review").await?;
    let session = bilibi_base::session::session_id("walkthrough-1-1");
    let evidence = db
        .get()
        .await?
        .query_one(
            "SELECT count(*), coalesce(bool_or(concat(old_values::text,new_values::text) LIKE '%'||$3||'%' OR concat(old_values::text,new_values::text) LIKE '%'||$4||'%' OR concat(old_values::text,new_values::text) ~* 'confirm|session'), false) FROM base_audit_mutations WHERE id>$1 AND auditable_type='agent_connection' AND auditable_id=$2 AND new_values->>'reason'='role_cap_lowered' AND new_values->>'permission_request'='cancelled' AND new_values->>'requested_permission'='skip_review'",
            &[&since, &connection_id.to_string(), &audited, &session],
        )
        .await?;
    let (rows, leaked): (i64, bool) = (evidence.get(0), evidence.get(1));
    if state != "cancelled" || rows != 1 || leaked {
        return Err(format!(
            "a capped raise was {state} with {rows} audit rows (link or session leaked: {leaked})"
        )
        .into());
    }
    println!("capped raise cancelled; audit rows on the connection: {rows}, link or session in facts: {leaked}");

    // Editing a role the person does not hold cancels nothing, even when the
    // request was already above the person's cap before the edit.
    let unheld = add_role(db, "ops_unheld").await?;
    let unrelated = raise(db, &scope).await?;
    set_cap(db, &scope, "ops_unheld", "skip_review").await?;
    let eligible = stored(db, &unrelated).await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=1 AND role_id=$1",
            &[&custom_role_id],
        )
        .await?;
    set_cap(db, &scope, "ops_unheld", "review").await?;
    let already_above = stored(db, &unrelated).await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,1,$1)",
            &[&custom_role_id],
        )
        .await?;
    let shown = reported(db, &scope, &unrelated).await?;
    if eligible != "pending" || already_above != "pending" || shown != "pending" {
        return Err(format!(
            "an unrelated role edit left the raise {eligible}, then {already_above}, reported {shown}"
        )
        .into());
    }
    println!("unrelated role edits left the raise pending");

    // A working membership that is temporarily unavailable keeps its request.
    let other_session = bilibi_base::session::session_id("walkthrough-1-3");
    let other_connection: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO core_agent_connections(tenant_id,user_id,agent_id,expires_at,enabled_session_id) VALUES(1,3,'Walkthrough unavailable app',now()+interval '1 hour',$1) RETURNING id",
            &[&other_session],
        )
        .await?
        .get(0);
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,3,$1)",
            &[&custom_role_id],
        )
        .await?;
    let unavailable: String = db
        .get()
        .await?
        .query_one(
            "INSERT INTO core_agent_confirmations(id,tenant_id,user_id,step_up_tenant_id,step_up_user_id,connection_id,connection_tenant_id,connection_user_id,browser_session_hash,kind,operation,reason,requested_permission,expires_at) VALUES(md5('walkthrough-unavailable-'||$1::bigint),1,3,1,3,$1::bigint,1,3,sha256(convert_to($2,'UTF8')),'permission',$3,'code_required','skip_review',now()+interval '10 minutes') RETURNING id",
            &[&other_connection, &other_session, &bilibi_agent::STEP_UP_PERMISSION],
        )
        .await?
        .get(0);
    let status: String = db
        .get()
        .await?
        .query_one(
            "UPDATE users u SET status='suspended' FROM users before WHERE u.tenant_id=1 AND u.id=3 AND before.tenant_id=u.tenant_id AND before.id=u.id RETURNING before.status",
            &[],
        )
        .await?
        .get(0);
    set_cap(db, &scope, "ops_custom", "review").await?;
    let while_unavailable = stored(db, &unavailable).await?;
    db.get()
        .await?
        .execute(
            "UPDATE users SET status=$1 WHERE tenant_id=1 AND id=3",
            &[&status],
        )
        .await?;
    raise_cap_in_browser(db, actor, page, "ops_custom", "skip_review").await?;
    let after_return = stored(db, &unavailable).await?;
    db.get()
        .await?
        .batch_execute(&format!(
            "DELETE FROM core_agent_confirmations WHERE connection_id={other_connection}; DELETE FROM core_agent_connections WHERE id={other_connection}; DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=3 AND role_id={custom_role_id};"
        ))
        .await?;
    if while_unavailable != "pending" || after_return != "pending" {
        return Err(format!(
            "a raise with an unavailable membership was {while_unavailable}, then {after_return}"
        )
        .into());
    }
    println!("unavailable working membership kept its raise pending");

    // A working-company change in flight finishes before the cap write
    // compares caps, which then judges the raise in the resulting company.
    let desk = add_role(db, "ops_desk").await?;
    let desks: Vec<i64> = db
        .get()
        .await?
        .query(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) SELECT 1,u.id,c FROM users u CROSS JOIN unnest(ARRAY[1,2]::bigint[]) c WHERE u.tenant_id=1 AND u.id=1 ON CONFLICT DO NOTHING RETURNING company_id",
            &[],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    db.get()
        .await?
        .batch_execute(&format!(
            "UPDATE principal_roles SET company_id=1 WHERE tenant_id=1 AND user_id=1 AND role_id={custom_role_id}; INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(1,1,{desk},2);"
        ))
        .await?;
    set_cap(db, &scope, "ops_desk", "skip_review").await?;
    plans
        .commit(
            db,
            &scope,
            authority,
            &[PlannedOperation {
                key: "core.agent.company.switch".into(),
                input: json!({"company_id": 1}),
            }],
        )
        .await?;
    let in_company = grants.seal(db, claims, "company-1", None).await?;
    if in_company.current_company().map(|company| company.get()) != Some(1)
        || in_company.agent().map(|agent| agent.permission_cap())
            != Some(bilibi_tenancy::AgentPermission::SkipReview)
    {
        return Err("the connection must work in company 1 at Save without asking".into());
    }
    let switching = raise(db, &in_company).await?;
    // A concurrent request on its own unit switches the company and holds
    // its transaction open until told to commit.
    let (ready_tx, ready) = tokio::sync::oneshot::channel::<()>();
    let (commit, commit_rx) = tokio::sync::oneshot::channel::<()>();
    let switch_unit = pool.open();
    let switch = tokio::spawn(async move {
        let held = switch_unit.get().await?;
        held.batch_execute(&format!(
            "BEGIN; UPDATE core_agent_connections SET previous_tenant_id=acting_tenant_id,previous_user_id=acting_user_id,previous_company_id=acting_company_id,acting_company_id=2,switched_at=clock_timestamp() WHERE id={connection_id};"
        ))
        .await?;
        let _ = ready_tx.send(());
        let _ = commit_rx.await;
        held.batch_execute("COMMIT").await?;
        Ok::<(), Error>(())
    });
    ready.await?;
    let open = json!({"type": "role_cap", "role_code": "ops_desk"});
    page.update(LiveRequest {
        scope: actor,
        credential: "walkthrough-1-1",
        input: LiveInput::Event(&open),
        db,
    })
    .await?;
    let finished = std::cell::Cell::new(false);
    let lower = json!({"type": "confirm_role_cap", "level": "review"});
    let (lowered, waited) = tokio::join!(
        async {
            let lowered = page
                .update(LiveRequest {
                    scope: actor,
                    credential: "walkthrough-1-1",
                    input: LiveInput::Event(&lower),
                    db,
                })
                .await;
            finished.set(true);
            lowered
        },
        async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let waited = !finished.get();
            let _ = commit.send(());
            waited
        }
    );
    lowered?;
    switch.await??;
    let state = stored(db, &switching).await?;
    let caps = registry
        .read(db, actor, bilibi_agent::LIST_ROLE_CAPS, &json!({}))
        .await;
    let desk_cap = caps.as_ref().ok().and_then(|caps| {
        caps["result"]["roles"]
            .as_array()?
            .iter()
            .find(|role| role["code"] == "ops_desk")
            .map(|role| role["cap"].clone())
    });
    db.get()
        .await?
        .batch_execute(&format!(
            "UPDATE core_agent_connections SET acting_company_id=NULL,previous_company_id=NULL WHERE id={connection_id}; UPDATE principal_roles SET company_id=NULL WHERE tenant_id=1 AND user_id=1 AND role_id={custom_role_id}; DELETE FROM principal_roles WHERE tenant_id=1 AND role_id IN ({desk},{unheld}); DELETE FROM roles WHERE tenant_id=1 AND id IN ({desk},{unheld});"
        ))
        .await?;
    for company in desks {
        db.get()
            .await?
            .execute(
                "DELETE FROM user_desks WHERE tenant_id=1 AND company_id=$1 AND user_id=1",
                &[&company],
            )
            .await?;
    }
    if !waited || state != "cancelled" || desk_cap != Some(json!("review")) {
        return Err(format!(
            "the cap write waited for the company switch: {waited}; raise {state}; cap {desk_cap:?}"
        )
        .into());
    }
    println!("cap write waited for the company switch and cancelled the raise in company 2");
    Ok(())
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    if [
        bilibi_tenancy::AgentPermission::Review.label(),
        bilibi_tenancy::AgentPermission::SkipReview.label(),
        bilibi_tenancy::AgentPermission::Full.label(),
    ] != ["Ask before saving", "Save without asking", "Full access"]
    {
        return Err(Error::Internal.into());
    }
    // The explicit opt-in protects normal development data from fixture writes.
    if std::env::var("BILIBI_DISPOSABLE_AGENT_ACCESS_DEMO").as_deref() != Ok("yes") {
        return Err(Error::Invalid.into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    let mut services = Services::default();
    services.provide(
        "bootstrap.independent",
        std::sync::Arc::new(pool.independent()),
    )?;
    services.provide(
        "bootstrap.background",
        std::sync::Arc::new(pool.background()),
    )?;
    services.provide(
        "bootstrap.composition",
        std::sync::Arc::new(bilibi_web::composition()),
    )?;
    services.install(&modules)?;
    let grants = services.get::<AgentAccess>("core/agent.grants")?;
    let registry = services.get::<Registry>("base/agent_api.registry")?;
    let plans = services.get::<Plans>("base/agent_api.plans")?;
    let companies =
        services.get::<bilibi_core::company::CompanyService>(bilibi_core::company::SERVICE)?;
    let users = services.get::<UserService>("core/user.accounts")?;
    let sessions = services.get::<bilibi_session::Sessions>(bilibi_session::SERVICE)?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let client = db.get().await?;
    // Approving a connection ties it to a real browser session, so give each
    // stand-in login the session row its sign-in would have written.
    for (tenant, user) in [(1_i64, 1_i64), (1, 3), (1, 4), (1, 6), (2, 5)] {
        sign_in_session(client, tenant, user).await?;
    }
    let actor = sessions.check(&**client, "walkthrough-1-1").await?;
    let other = authentication
        .authenticate(&**client, 2, 5, "walkthrough".into())
        .await?;
    // Reset only this module's disposable rows so reruns are readable.
    client
        .batch_execute("DELETE FROM core_agent_devices; DELETE FROM core_agent_connections;")
        .await?;
    println!("== device authorization ==");
    println!(
        "unknown client:   {}",
        outcome(&grants.start_device(db, "other-client", "codex").await)
    );
    println!(
        "blank agent id:   {}",
        outcome(&grants.start_device(db, CLIENT_ID, "   ").await)
    );
    let start = grants.start_device(db, CLIENT_ID, "Codex CLI").await?;
    println!(
        "started:          user_code={} device_code={} expires_in={} interval={}",
        start.user_code,
        hint(&start.device_code),
        start.expires_in,
        start.interval
    );
    println!(
        "normalized input: {:?} -> {:?}",
        format!(" {} ", start.user_code.to_lowercase().replace('-', "")),
        normalize_user_code(&format!(
            " {} ",
            start.user_code.to_lowercase().replace('-', "")
        ))
    );
    println!(
        "first poll:       {}",
        outcome(&grants.exchange(db, CLIENT_ID, &start.device_code).await)
    );
    println!(
        "early poll:       {}",
        outcome(&grants.exchange(db, CLIENT_ID, &start.device_code).await)
    );
    println!(
        "early poll again: {}",
        outcome(&grants.exchange(db, CLIENT_ID, &start.device_code).await)
    );
    let interval: i32 = db
        .get()
        .await?
        .query_one("SELECT interval FROM core_agent_devices", &[])
        .await?
        .get(0);
    println!("poll interval after two early polls: {interval}s (5 + 5 + 5)");
    println!(
        "unknown code:     {}",
        outcome(&grants.device(db, &actor, "ZZZZ-ZZZZ").await)
    );
    let review = grants.device(db, &actor, &start.user_code).await?;
    println!(
        "review:           agent_id={:?} receipt ends in {}s",
        review.agent_id,
        review
            .expires_at
            .duration_since(SystemTime::now())
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    println!(
        "approve:          {}",
        outcome(
            &grants
                .decide(db, &actor, &start.user_code, Decision::Approve)
                .await
        )
    );
    println!(
        "approve again:    {}",
        outcome(
            &grants
                .decide(db, &actor, &start.user_code, Decision::Approve)
                .await
        )
    );
    println!(
        "poll before due:  {}",
        outcome(&grants.exchange(db, CLIENT_ID, &start.device_code).await)
    );
    println!("time travel: next_poll_at = now()");
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = grants.exchange(db, CLIENT_ID, &start.device_code).await?;
    println!(
        "redeemed:         access={} refresh={} token_type={} expires_in={} scope={:?}",
        hint(&tokens.access_token),
        hint(&tokens.refresh_token),
        tokens.token_type,
        tokens.expires_in,
        tokens.scope
    );
    println!(
        "redeem again:     {}",
        outcome(&grants.exchange(db, CLIENT_ID, &start.device_code).await)
    );
    let device_row = db.get().await?.query_one("SELECT status, octet_length(device_hash), octet_length(user_hash) FROM core_agent_devices", &[]).await?;
    println!(
        "receipt row:      status={} device_hash={} bytes user_hash={} bytes",
        device_row.get::<_, String>(0),
        device_row.get::<_, i32>(1),
        device_row.get::<_, i32>(2)
    );
    println!(
        "raw device code in any device row: {}",
        stored_plaintext(&**db.get().await?, "core_agent_devices", &start.device_code).await?
    );
    println!(
        "raw access token in any token row: {}",
        stored_plaintext(
            &**db.get().await?,
            "core_agent_tokens",
            &tokens.access_token
        )
        .await?
    );
    let connection_id: i64 = db
        .get()
        .await?
        .query_one("SELECT max(id) FROM core_agent_connections", &[])
        .await?
        .get(0);
    println!(
        "connection {connection_id}: {}",
        connection_state(&**db.get().await?, connection_id).await?
    );

    println!("\n== bearer authentication ==");
    let claims = grants.authenticate(db, &tokens.access_token, None).await?;
    println!(
        "valid token:      connection={} tenant={} user={} organisation={:?} person={:?}",
        claims.connection, claims.tenant, claims.user, claims.organisation, claims.person
    );
    db.get().await?.batch_execute(
        "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(9001,2,1,'Ada Manager') ON CONFLICT DO NOTHING;
         INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(2,9001,5) ON CONFLICT DO NOTHING;
         UPDATE roles SET code='manager' WHERE tenant_id=1 AND id=1 AND code IS NULL;
         INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'admin.agent.permission-cap.manage') ON CONFLICT DO NOTHING;
         INSERT INTO user_two_factor(identity_id,secret,confirmed_at) VALUES(1,'{}',now()) ON CONFLICT (identity_id) DO UPDATE SET confirmed_at=now();
         INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('step_up.policy',2,'tenant',2,'{\"core.user.sign_in\":\"on\"}',false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value;"
    ).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "production").await?;
    db.get().await?.execute(
        "UPDATE core_agent_connections SET enabled_session_id=$2,permission_level='full' WHERE id=$1",
        &[&connection_id, &bilibi_base::session::session_id("walkthrough-1-1")],
    ).await?;
    let mut full_claims = claims.clone();
    full_claims.enabled_session = Some(bilibi_base::session::session_id("walkthrough-1-1"));
    let authority = AgentPlan {
        grants: &grants,
        claims: &full_claims,
    };
    let full_scope = grants.seal(db, &full_claims, "tenant-factor", None).await?;
    if full_scope.agent().map(|agent| agent.permission())
        != Some(bilibi_tenancy::AgentPermission::Full)
        || full_scope.agent().map(|agent| agent.permission_cap())
            != Some(bilibi_tenancy::AgentPermission::Full)
    {
        return Err(Error::Internal.into());
    }
    // Without any active role, the effective cap fails closed to Ask before saving.
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=1 AND role_id=1",
            &[],
        )
        .await?;
    let without_role = grants
        .seal(db, &full_claims, "no-active-role", None)
        .await?;
    if without_role.agent().map(|agent| agent.permission())
        != Some(bilibi_tenancy::AgentPermission::Review)
        || without_role.agent().map(|agent| agent.permission_cap())
            != Some(bilibi_tenancy::AgentPermission::Review)
    {
        return Err(Error::Internal.into());
    }
    db.get().await?.execute(
        "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,1,1) ON CONFLICT DO NOTHING",
        &[],
    ).await?;
    // Verify per-role caps via core.agent.role_cap.list/.set (built-in + custom roles,
    // multi-role highest cap, direct deny on manage capability, immediate lowering,
    // direct-save refusal, permission.set refusal, and pending confirmation cancellation).
    let listed_caps = registry
        .read(db, &full_scope, bilibi_agent::LIST_ROLE_CAPS, &json!({}))
        .await?;
    if listed_caps["result"]["default_cap"] != "full"
        || !listed_caps["result"]["roles"]
            .as_array()
            .is_some_and(|roles| {
                roles
                    .iter()
                    .any(|r| r["code"] == "manager" && r["cap"] == "full")
            })
    {
        return Err(Error::Internal.into());
    }
    // Lower manager cap to review via core.agent.role_cap.set (single-op commit).
    plans
        .commit(
            db,
            &full_scope,
            &authority,
            &[PlannedOperation {
                key: bilibi_agent::SET_ROLE_CAP.into(),
                input: json!({"role_code": "manager", "level": "review"}),
            }],
        )
        .await?;
    let capped_scope = grants.seal(db, &full_claims, "role-capped", None).await?;
    if capped_scope.agent().map(|agent| agent.permission())
        != Some(bilibi_tenancy::AgentPermission::Review)
        || capped_scope.agent().map(|agent| agent.permission_cap())
            != Some(bilibi_tenancy::AgentPermission::Review)
    {
        return Err(Error::Internal.into());
    }
    // Stored permission is still 'full', so direct saves must be refused immediately.
    if !matches!(
        plans
            .commit_with_review(
                db,
                &capped_scope,
                &authority,
                &[PlannedOperation {
                    key: "core.agent.connection.rename".into(),
                    input: json!({"label": "Blocked direct save"}),
                }],
                CommitReview::WithoutReview,
            )
            .await,
        Err(bilibi_agent_api::Error::ReviewRequired { .. })
    ) {
        return Err(Error::Internal.into());
    }
    // Raising above the cap via core.agent.permission.set is rejected in preview and commit.
    if plans
        .preview(
            db,
            &authority,
            &[PlannedOperation {
                key: "core.agent.permission.set".into(),
                input: json!({"level": "skip_review"}),
            }],
        )
        .await?["valid"]
        != false
    {
        return Err(Error::Internal.into());
    }
    // Custom role cap + multi-role highest cap: add a custom role capped at skip_review.
    let custom_role_id: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO roles(tenant_id,name,code,is_system,grant_all,description) VALUES(1,'Ops Custom','ops_custom',false,false,'Walkthrough custom role') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,1,$1)",
            &[&custom_role_id],
        )
        .await?;
    // Missing cap entry on custom role defaults to Full, so max(review, full) == full.
    let multi_default = grants.seal(db, &full_claims, "multi-default", None).await?;
    if multi_default.agent().map(|agent| agent.permission_cap())
        != Some(bilibi_tenancy::AgentPermission::Full)
    {
        return Err(Error::Internal.into());
    }
    // Cap custom role to skip_review -> max(review, skip_review) == skip_review.
    plans
        .commit(
            db,
            &multi_default,
            &authority,
            &[PlannedOperation {
                key: bilibi_agent::SET_ROLE_CAP.into(),
                input: json!({"role_code": "ops_custom", "level": "skip_review"}),
            }],
        )
        .await?;
    let multi_capped = grants.seal(db, &full_claims, "multi-capped", None).await?;
    if multi_capped.agent().map(|agent| agent.permission_cap())
        != Some(bilibi_tenancy::AgentPermission::SkipReview)
        || multi_capped.agent().map(|agent| agent.permission())
            != Some(bilibi_tenancy::AgentPermission::SkipReview)
    {
        return Err(Error::Internal.into());
    }
    // Direct deny on admin.agent.permission-cap.manage refuses listing and editing caps.
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,$1,false) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&bilibi_agent::MANAGE_PERMISSION_CAPS],
        )
        .await?;
    if !matches!(
        registry
            .read(db, &multi_capped, bilibi_agent::LIST_ROLE_CAPS, &json!({}))
            .await,
        Err(bilibi_agent_api::Error::Forbidden)
    ) {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=1 AND capability=$1",
            &[&bilibi_agent::MANAGE_PERMISSION_CAPS],
        )
        .await?;
    let keep_review = [PlannedOperation {
        key: "core.agent.permission.set".into(),
        input: json!({"level": "review"}),
    }];
    let lowered = plans
        .commit(db, &multi_capped, &authority, &keep_review)
        .await?;
    if lowered["results"][0]["result"]["result"]["status"] != "changed" {
        return Err(Error::Internal.into());
    }

    let review_scope = grants.seal(db, &full_claims, "before-raise", None).await?;
    let raise = [PlannedOperation {
        key: "core.agent.permission.set".into(),
        input: json!({"level": "skip_review"}),
    }];
    let raise_preview = plans.preview(db, &authority, &raise).await?;
    let raise_commit = plans.commit(db, &review_scope, &authority, &raise).await?;
    let result = &raise_commit["results"][0]["result"]["result"];
    let agent_confirm = result["confirm_id"].as_str().ok_or(Error::Internal)?;
    if raise_preview["valid"] != true
        || result["status"] != "confirmation_required"
        || result["permission"] != "review"
        || result["requested_permission"] != "skip_review"
        || !result["confirm_url"]
            .as_str()
            .is_some_and(|url| url.ends_with(&format!("/ai/confirm/{agent_confirm}")))
    {
        return Err(Error::Internal.into());
    }
    let agent_status = registry
        .read(
            db,
            &review_scope,
            "core.agent.confirm.status",
            &json!({"confirm_id": agent_confirm, "wait_seconds": 0}),
        )
        .await?;
    if agent_status["result"]["status"] != "pending" {
        return Err(Error::Internal.into());
    }

    let pages = services.get::<bilibi_ui::page::PageService<Scope, Error>>("core/agent.pages")?;
    let empty = std::collections::HashMap::new();
    let mut page = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "connections",
            scope: Some(&actor),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?;
    check_connections_ui(db, &actor, &mut *page, connection_id).await?;

    let open = json!({"type":"permission", "id":connection_id.to_string()});
    page.update(bilibi_ui::page::LiveRequest {
        scope: &actor,
        credential: "walkthrough-1-1",
        input: bilibi_ui::page::LiveInput::Event(&open),
        db,
    })
    .await?;
    let raise_event = json!({"type":"confirm_permission", "level":"skip_review"});
    let browser_raise = page
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&raise_event),
            db,
        })
        .await?;
    let (_, browser_confirm) = browser_raise
        .redirect
        .as_deref()
        .and_then(|url| url.rsplit_once("/ai/confirm/"))
        .ok_or(Error::Internal)?;
    if browser_confirm == agent_confirm {
        return Err(Error::Internal.into());
    }

    let unchanged = plans
        .commit(db, &review_scope, &authority, &keep_review)
        .await?;
    let status_input = json!({"confirm_id": browser_confirm, "wait_seconds": 0});
    let pending = registry
        .read(
            db,
            &review_scope,
            "core.agent.confirm.status",
            &status_input,
        )
        .await?;
    if unchanged["results"][0]["result"]["result"]["status"] != "unchanged"
        || pending["result"]["status"] != "pending"
    {
        return Err(Error::Internal.into());
    }
    plans
        .commit(
            db,
            &review_scope,
            &authority,
            &[PlannedOperation {
                key: bilibi_agent::SET_ROLE_CAP.into(),
                input: json!({"role_code": "ops_custom", "level": "review"}),
            }],
        )
        .await?;
    // The capped connection cannot restore its own cap, at preview or commit:
    // the answer sends the person to the page, and the cap stays.
    let own_raise = [PlannedOperation {
        key: bilibi_agent::SET_ROLE_CAP.into(),
        input: json!({"role_code": "ops_custom", "level": "skip_review"}),
    }];
    let preview = plans.preview(db, &authority, &own_raise).await?;
    let refused = plans
        .commit(db, &review_scope, &authority, &own_raise)
        .await
        .err()
        .map(|error| format!("{error:?}"))
        .unwrap_or_default();
    let still = grants
        .seal(db, &full_claims, "cap-raise-refused", None)
        .await?;
    if preview["valid"] != false
        || !preview.to_string().contains("/settings/ai-connections")
        || !refused.contains("/settings/ai-connections")
        || still.agent().map(|agent| agent.permission_cap())
            != Some(bilibi_tenancy::AgentPermission::Review)
    {
        return Err(format!("an AI raised its own role cap: {preview} {refused}").into());
    }
    println!("an AI connection cannot raise a role cap; the person is sent to the page");
    raise_cap_in_browser(db, &actor, &mut *page, "ops_custom", "skip_review").await?;
    let restored_scope = grants.seal(db, &full_claims, "cap-restored", None).await?;
    if restored_scope.agent().map(|agent| agent.permission_cap())
        != Some(bilibi_tenancy::AgentPermission::SkipReview)
    {
        return Err(Error::Internal.into());
    }
    let cancelled = registry
        .read(
            db,
            &restored_scope,
            "core.agent.confirm.status",
            &status_input,
        )
        .await?;
    let stored: String = db
        .get()
        .await?
        .query_one(
            "SELECT permission_level FROM core_agent_connections WHERE id=$1",
            &[&connection_id],
        )
        .await?
        .get(0);
    if cancelled["result"]["status"] != "cancelled" || stored != "review" {
        return Err(Error::Internal.into());
    }
    check_role_cap_cancellation_scope(
        db,
        &pool,
        RoleCapCheck {
            plans: &plans,
            registry: &registry,
            grants: &grants,
            claims: &full_claims,
            authority: &authority,
            actor: &actor,
            connection_id,
            custom_role_id,
        },
        &mut *page,
    )
    .await?;
    // Restore core_admin to full, remove temporary custom role, and restore connection permission.
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=1 AND role_id=$1",
            &[&custom_role_id],
        )
        .await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM roles WHERE tenant_id=1 AND id=$1",
            &[&custom_role_id],
        )
        .await?;
    raise_cap_in_browser(db, &actor, &mut *page, "manager", "full").await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM base_settings WHERE tenant_id=1 AND key=$1",
            &[&bilibi_agent::ROLE_PERMISSION_CAPS],
        )
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='full' WHERE id=$1",
            &[&connection_id],
        )
        .await?;
    println!("Role permission caps enforced across seal/plan/commit/confirmations: true");
    db.get().await?.execute(
        "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,1,'base.agent-api.reference.update'),(1,1,'admin.user.two-factor-reset') ON CONFLICT DO NOTHING",
        &[],
    ).await?;
    let version = db
        .get()
        .await?
        .query_opt(
            "SELECT version FROM base_agent_api_reference WHERE tenant_id=1",
            &[],
        )
        .await?
        .map_or(0, |row| row.get(0));
    let reviewed = [reference_operation(77, version)];
    if plans.preview(db, &authority, &reviewed).await?["valid"] != true {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='skip_review' WHERE id=$1",
            &[&connection_id],
        )
        .await?;
    if !matches!(
        plans
            .commit_with_review(
                db,
                &full_scope,
                &authority,
                &reviewed,
                CommitReview::ReviewedCard
            )
            .await,
        Err(bilibi_agent_api::Error::Backend(Error::Conflict))
    ) {
        return Err(Error::Internal.into());
    }
    let unchanged = db
        .get()
        .await?
        .query_opt(
            "SELECT version FROM base_agent_api_reference WHERE tenant_id=1",
            &[],
        )
        .await?
        .map_or(0, |row| row.get::<_, i64>(0));
    if unchanged != version {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='full' WHERE id=$1",
            &[&connection_id],
        )
        .await?;
    plans
        .commit_with_review(
            db,
            &full_scope,
            &authority,
            &reviewed,
            CommitReview::ReviewedCard,
        )
        .await?;
    println!("Reviewed commit rejects a lowered connection permission: true");
    db.get().await?.execute(
        "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('step_up.policy',1,'tenant',1,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=excluded.value",
        &[&json!({(bilibi_user::SIGN_IN): "on"})],
    ).await?;
    db.get().await?.execute(
        "UPDATE sessions SET stepped_up_at=now(),step_up_used_at=now(),step_up_spent_at=NULL WHERE id=$1",
        &[&bilibi_base::session::session_id("walkthrough-1-1")],
    ).await?;
    db.release();
    let step_up = services.get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    step_up
        .require(&actor, bilibi_user::SIGN_IN, "walkthrough")
        .await?;
    step_up
        .require(&full_scope, bilibi_user::SIGN_IN, "walkthrough")
        .await?;
    let limited_scope = full_scope
        .clone()
        .with_agent_permission(bilibi_tenancy::AgentPermission::SkipReview);
    if !matches!(
        step_up
            .require(&limited_scope, bilibi_user::SIGN_IN, "walkthrough")
            .await,
        Err(Error::StepUpRequired {
            reason: "code_required",
            ..
        })
    ) {
        return Err(Error::Internal.into());
    }
    db.get().await?.execute(
        "UPDATE sessions SET stepped_up_at=now()-interval '1 hour',step_up_used_at=now()-interval '1 hour' WHERE id=$1",
        &[&bilibi_base::session::session_id("walkthrough-1-1")],
    ).await?;
    db.release();
    let browser_refusal = step_up
        .require(&actor, bilibi_user::SIGN_IN, "walkthrough")
        .await;
    let agent_refusal = step_up
        .require(&full_scope, bilibi_user::SIGN_IN, "walkthrough")
        .await;
    if !matches!(
        browser_refusal,
        Err(Error::StepUpRequired {
            reason: "window_expired",
            ..
        })
    ) || !matches!(
        agent_refusal,
        Err(Error::StepUpRequired {
            reason: "window_expired",
            ..
        })
    ) {
        return Err(Error::Internal.into());
    }
    println!("Full access shares the browser's live and expired 2FA window: true");
    step_up.register(
        bilibi_step_up::Method::new("walkthrough.factor", "Walkthrough factor"),
        std::sync::Arc::new(WalkthroughFactor),
    )?;
    let direct_code = full_scope
        .clone()
        .presenting_step_up("walkthrough.factor:123456");
    step_up
        .require(&direct_code, bilibi_user::SIGN_IN, "walkthrough")
        .await?;
    step_up
        .require(&full_scope, bilibi_user::SIGN_IN, "walkthrough")
        .await?;
    db.get().await?.execute("DELETE FROM base_step_up_agent_windows WHERE tenant_id=1 AND user_id=1 AND connection_id=$1", &[&connection_id]).await?;
    db.release();
    let confirmation = grants
        .create_step_up_confirmation(db, &full_scope, bilibi_user::SIGN_IN, "window_expired", &[])
        .await?;
    let confirmed = grants
        .submit_confirmation(db, &actor, &confirmation.id, "walkthrough.factor:123456")
        .await?;
    if confirmed.status != "confirmed" {
        return Err(Error::Internal.into());
    }
    step_up
        .require(&full_scope, bilibi_user::SIGN_IN, "walkthrough")
        .await?;
    step_up
        .require(&full_scope, bilibi_user::SIGN_IN, "walkthrough")
        .await?;
    db.get().await?.execute("UPDATE base_settings SET value=$1 WHERE key='step_up.policy' AND tenant_id=1 AND scope_type='tenant' AND scope_id=1", &[&json!({(bilibi_user::SIGN_IN): "every_time"})]).await?;
    db.release();
    step_up
        .require(&full_scope, bilibi_user::SIGN_IN, "walkthrough")
        .await?;
    if !matches!(
        step_up
            .require(&full_scope, bilibi_user::SIGN_IN, "walkthrough")
            .await,
        Err(Error::StepUpRequired {
            reason: "every_time",
            ..
        })
    ) {
        return Err(Error::Internal.into());
    }
    println!(
        "Direct and browser confirmations open a sliding window; every-time proof is single-use: true"
    );
    let reset_target: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM users WHERE tenant_id=1 AND id<>$1 ORDER BY id LIMIT 1",
            &[&actor.user()],
        )
        .await?
        .get(0);
    let reset = [PlannedOperation {
        key: "core.user.two_factor.reset".into(),
        input: json!({"user_id": reset_target}),
    }];
    plans.preview(db, &authority, &reset).await?;
    let reset_outcome = plans.commit(db, &full_scope, &authority, &reset).await;
    if !matches!(&reset_outcome,
        Err(bilibi_agent_api::Error::Backend(Error::StepUpRequired { operation, .. })) if *operation == "core.user.two_factor.reset")
    {
        return Err(Error::Internal.into());
    }
    println!("Full access without a fresh code is refused an always-required 2FA reset: true");
    db.get()
        .await?
        .execute(
            "DELETE FROM base_settings WHERE key='step_up.policy' AND tenant_id=1",
            &[],
        )
        .await?;
    permission_raise::check(
        db,
        permission_raise::Fixture {
            plans: &plans,
            registry: &registry,
            pages: &*services
                .get::<bilibi_ui::page::PageService<Scope, Error>>("core/agent.pages")?,
            grants: &grants,
            claims: &full_claims,
            authority: &authority,
            actor: &actor,
            connection_id,
        },
    )
    .await?;
    let switch = [PlannedOperation {
        key: "core.agent.tenant.switch".into(),
        input: json!({"tenant_id": 2}),
    }];
    plans.preview(db, &authority, &switch).await?;
    if !matches!(plans.commit(db, &full_scope, &authority, &switch).await,
        Err(bilibi_agent_api::Error::Backend(Error::StepUpRequired { operation, .. })) if operation == bilibi_user::SIGN_IN)
    {
        return Err(Error::Internal.into());
    }
    println!("Full access still requires the target tenant's sign-in factor: true");
    let permission = PlannedOperation {
        key: "core.agent.permission.set".into(),
        input: json!({"level": "review"}),
    };
    let version = db
        .get()
        .await?
        .query_one(
            "SELECT version FROM base_agent_api_reference WHERE tenant_id=1",
            &[],
        )
        .await?
        .get::<_, i64>(0);
    for context_change in [permission.clone(), switch[0].clone()] {
        for mixed in [
            vec![context_change.clone(), reference_operation(88, version)],
            vec![reference_operation(88, version), context_change.clone()],
        ] {
            if !matches!(
                plans.preview(db, &authority, &mixed).await,
                Err(bilibi_agent_api::Error::InvalidInput(_))
            ) || !matches!(
                plans.commit(db, &full_scope, &authority, &mixed).await,
                Err(bilibi_agent_api::Error::InvalidInput(_))
            ) {
                return Err(Error::Internal.into());
            }
        }
    }
    let row = db.get().await?.query_one(
        "SELECT permission_level, acting_tenant_id, (SELECT version FROM base_agent_api_reference WHERE tenant_id=1) FROM core_agent_connections WHERE id=$1",
        &[&connection_id],
    ).await?;
    if row.get::<_, String>(0) != "full"
        || row.get::<_, Option<i64>>(1).is_some()
        || row.get::<_, i64>(2) != version
    {
        return Err(Error::Internal.into());
    }
    plans
        .commit(db, &full_scope, &authority, &[permission])
        .await?;
    let lowered = grants.seal(db, &full_claims, "lowered", None).await?;
    if lowered.agent().map(|agent| agent.permission())
        != Some(bilibi_tenancy::AgentPermission::Review)
    {
        return Err(Error::Internal.into());
    }
    if plans
        .preview(db, &authority, &[reference_operation(88, version)])
        .await?["permission"]
        != "review"
    {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='full' WHERE id=$1",
            &[&connection_id],
        )
        .await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM base_settings WHERE key='step_up.policy' AND tenant_id=2",
            &[],
        )
        .await?;
    let changed = plans.commit(db, &full_scope, &authority, &switch).await?;
    let switched = grants.seal(db, &full_claims, "switched", None).await?;
    if switched.tenant() != 2
        || switched.agent().map(|agent| agent.permission())
            != Some(bilibi_tenancy::AgentPermission::Full)
        || changed["results"][0]["result"]["result"]["permission"] != "full"
    {
        return Err(Error::Internal.into());
    }
    let back = [PlannedOperation {
        key: "core.agent.tenant.switch".into(),
        input: json!({"tenant_id": 1}),
    }];
    plans.preview(db, &authority, &back).await?;
    plans.commit(db, &switched, &authority, &back).await?;
    let home = grants.seal(db, &full_claims, "back-home", None).await?;
    if home.tenant() != 1
        || home.agent().map(|agent| agent.permission())
            != Some(bilibi_tenancy::AgentPermission::Full)
    {
        return Err(Error::Internal.into());
    }
    // No role in the destination: clamp the reply and subsequent requests
    // but keep the stored level so it is usable again on returning home.
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=2 AND user_id=9001 AND role_id=5",
            &[],
        )
        .await?;
    plans.preview(db, &authority, &switch).await?;
    let changed = plans.commit(db, &home, &authority, &switch).await?;
    let capped = grants
        .seal(db, &full_claims, "capped-destination", None)
        .await?;
    if capped.tenant() != 2
        || capped.agent().map(|agent| agent.permission())
            != Some(bilibi_tenancy::AgentPermission::Review)
        || changed["results"][0]["result"]["result"]["permission"] != "review"
    {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(2,9001,5)",
            &[],
        )
        .await?;
    let restored = grants
        .seal(db, &full_claims, "restored-destination-role", None)
        .await?;
    if restored.agent().map(|agent| agent.permission())
        != Some(bilibi_tenancy::AgentPermission::Full)
    {
        return Err(Error::Internal.into());
    }
    println!("MCP tenant switch preserves Full access; destination caps still apply: true");
    db.get()
        .await?
        .execute(
            "UPDATE users SET status='deleted',deleted_at=now() WHERE tenant_id=2 AND id=9001",
            &[],
        )
        .await?;
    let unavailable = grants
        .list_connections(db, &actor)
        .await?
        .into_iter()
        .find(|row| row.id == connection_id)
        .ok_or(Error::Internal)?;
    if unavailable.working_available
        || unavailable.permission != bilibi_tenancy::AgentPermission::Full
    {
        return Err(Error::Internal.into());
    }
    for _ in 0..2 {
        if !matches!(
            grants.seal(db, &full_claims, "unavailable", None).await,
            Err(OAuthError::TenantUnavailable)
        ) {
            return Err(Error::Internal.into());
        }
    }
    if plans
        .preview(db, &authority, &[reference_operation(88, version)])
        .await
        .is_ok()
        || plans
            .commit(
                db,
                &full_scope,
                &authority,
                &[reference_operation(88, version)],
            )
            .await
            .is_ok()
    {
        return Err(Error::Internal.into());
    }
    let row = db.get().await?.query_one("SELECT permission_level, acting_tenant_id, acting_user_id, (SELECT version FROM base_agent_api_reference WHERE tenant_id=1) FROM core_agent_connections WHERE id=$1", &[&connection_id]).await?;
    if row.get::<_, String>(0) != "full"
        || row.get::<_, Option<i64>>(1) != Some(2)
        || row.get::<_, Option<i64>>(2) != Some(9001)
        || row.get::<_, i64>(3) != version
    {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute(
            "UPDATE users SET status='active',deleted_at=NULL WHERE tenant_id=2 AND id=9001",
            &[],
        )
        .await?;
    let restored = grants
        .list_connections(db, &actor)
        .await?
        .into_iter()
        .find(|row| row.id == connection_id)
        .ok_or(Error::Internal)?;
    if !restored.working_available || restored.permission != bilibi_tenancy::AgentPermission::Full {
        return Err(Error::Internal.into());
    }
    let resumed = grants.seal(db, &full_claims, "restored", None).await?;
    if resumed.tenant() != 2
        || resumed.agent().map(|agent| agent.permission())
            != Some(bilibi_tenancy::AgentPermission::Full)
    {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute(
            "UPDATE users SET status='deleted',deleted_at=now() WHERE tenant_id=2 AND id=9001",
            &[],
        )
        .await?;
    let mut status = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "ai_status",
            scope: Some(&actor),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?;
    let status_view = status
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Refresh,
            db,
        })
        .await?;
    if !status_view.html.contains("Full access")
        || !status_view
            .html
            .contains("AI cannot act in this tenant now")
    {
        return Err(Error::Internal.into());
    }
    let mut page = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "connections",
            scope: Some(&actor),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?;
    let lower = json!({"type":"confirm_permission", "level":"review"});
    let raise = json!({"type":"confirm_permission", "level":"full"});
    let chooser = page
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&open),
            db,
        })
        .await?;
    if !chooser.html.contains("Full access")
        || !chooser.html.contains("AI cannot act in this tenant now")
    {
        return Err(Error::Internal.into());
    }
    page.update(bilibi_ui::page::LiveRequest {
        scope: &actor,
        credential: "walkthrough-1-1",
        input: bilibi_ui::page::LiveInput::Event(&lower),
        db,
    })
    .await?;
    let row = db.get().await?.query_one("SELECT permission_level, acting_tenant_id, acting_user_id FROM core_agent_connections WHERE id=$1", &[&connection_id]).await?;
    if row.get::<_, String>(0) != "review"
        || row.get::<_, Option<i64>>(1) != Some(2)
        || row.get::<_, Option<i64>>(2) != Some(9001)
    {
        return Err(Error::Internal.into());
    }
    page.update(bilibi_ui::page::LiveRequest {
        scope: &actor,
        credential: "walkthrough-1-1",
        input: bilibi_ui::page::LiveInput::Event(&open),
        db,
    })
    .await?;
    if page
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&raise),
            db,
        })
        .await
        .is_ok()
    {
        return Err(Error::Internal.into());
    }
    let stored: String = db
        .get()
        .await?
        .query_one(
            "SELECT permission_level FROM core_agent_connections WHERE id=$1",
            &[&connection_id],
        )
        .await?
        .get(0);
    if stored != "review" {
        return Err(Error::Internal.into());
    }
    println!("Unavailable membership permits lowering and refuses raising: true");
    db.get().await?.execute(
        "UPDATE core_agent_connections SET acting_tenant_id=NULL, acting_user_id=NULL, acting_company_id=NULL, permission_level='full' WHERE id=$1",
        &[&connection_id],
    ).await?;
    grants.set_enabled(db, &actor, connection_id, false).await?;
    let disabled = grants
        .list_connections(db, &actor)
        .await?
        .into_iter()
        .find(|row| row.id == connection_id)
        .ok_or(Error::Internal)?;
    if disabled.enabled || disabled.permission != bilibi_tenancy::AgentPermission::Full {
        return Err(Error::Internal.into());
    }
    let shown = status
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Refresh,
            db,
        })
        .await?;
    if !shown.html.contains("Full access")
        || !shown
            .html
            .contains(&format!("app-ai-permission-{connection_id}"))
    {
        return Err(Error::Internal.into());
    }
    let chooser = page
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&open),
            db,
        })
        .await?;
    if !chooser.html.contains("Full access")
        || !chooser
            .html
            .contains("Turn on this connection to raise permissions.")
    {
        return Err(Error::Internal.into());
    }
    page.update(bilibi_ui::page::LiveRequest {
        scope: &actor,
        credential: "walkthrough-1-1",
        input: bilibi_ui::page::LiveInput::Event(&lower),
        db,
    })
    .await?;
    page.update(bilibi_ui::page::LiveRequest {
        scope: &actor,
        credential: "walkthrough-1-1",
        input: bilibi_ui::page::LiveInput::Event(&open),
        db,
    })
    .await?;
    let chooser = page
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&raise),
            db,
        })
        .await?;
    let stored: String = db
        .get()
        .await?
        .query_one(
            "SELECT permission_level FROM core_agent_connections WHERE id=$1",
            &[&connection_id],
        )
        .await?
        .get(0);
    if stored != "review" || chooser.redirect.is_some() {
        return Err(Error::Internal.into());
    }
    println!("Disabled connection shows its permission and allows only lowering: true");
    db.get().await?.execute("UPDATE core_agent_connections SET enabled_session_id=$2,permission_level='full' WHERE id=$1", &[&connection_id, &bilibi_base::session::session_id("walkthrough-1-1")]).await?;
    println!(
        "Context changes must be committed alone and take effect on subsequent requests: true"
    );
    db.get().await?.batch_execute("DELETE FROM base_settings WHERE key='step_up.policy' AND tenant_id=2; DELETE FROM user_two_factor WHERE identity_id=1; DELETE FROM principal_roles WHERE tenant_id=2 AND user_id=9001; DELETE FROM users WHERE id=9001 AND tenant_id=2;").await?;
    println!(
        "wrong resource:   {}",
        outcome(
            &grants
                .authenticate(db, &tokens.access_token, Some("https://mcp.example"))
                .await
        )
    );
    println!(
        "garbage token:    {}",
        outcome(&grants.authenticate(db, "not-a-token", None).await)
    );
    println!(
        "refresh as token: {}",
        outcome(&grants.authenticate(db, &tokens.refresh_token, None).await)
    );

    println!("\n== provider desk and agent plan binding ==");
    db.get().await?
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,6,1),(1,6,2) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE users SET last_desk_id=1 WHERE tenant_id=1 AND id=6",
            &[],
        )
        .await?;
    first_desk::reviewed_company(db, &sessions, &grants, &plans, &services).await?;
    let remembered_provider_actor = authentication
        .authenticate(&**db.get().await?, 1, 6, "walkthrough".into())
        .await?;
    db.get().await?
        .execute(
            "DELETE FROM user_external_identities WHERE provider_id IN (SELECT id FROM user_identity_providers WHERE public_id='walkthrough-provider')",
            &[],
        )
        .await?;
    db.get()
        .await?
        .execute(
            "DELETE FROM user_identity_providers WHERE public_id='walkthrough-provider'",
            &[],
        )
        .await?;
    let provider: i64 = db.get().await?
        .query_one("INSERT INTO user_identity_providers(tenant_id,company_id,public_id,configured_by,method,enabled,version) VALUES(1,2,'walkthrough-provider',6,'oidc',true,1) RETURNING id", &[])
        .await?
        .get(0);
    let link: i64 = db.get().await?
        .query_one("INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) VALUES(1,$1,2,6,'https://id.example.test','agent') RETURNING id", &[&provider])
        .await?
        .get(0);
    let provider_connection: i64 = db.get().await?
        .query_one("INSERT INTO core_agent_connections(tenant_id,user_id,person_id,agent_id,client_id,expires_at,provider_public,provider_version,provider_link,provider_token_hash,enabled_session_id) VALUES(1,6,3,'Company identity provider','company-provider',now()+interval '1 hour','walkthrough-provider',1,$1,sha256(convert_to('walkthrough-provider-token','UTF8')),encode(sha256(convert_to('walkthrough-1-6','UTF8')),'hex')) RETURNING id", &[&link])
        .await?
        .get(0);
    let provider_claims = AgentClaims {
        connection: provider_connection,
        tenant: remembered_provider_actor.tenant(),
        user: remembered_provider_actor.user(),
        identity: None,
        organisation: remembered_provider_actor.actor().organisation(),
        person: remembered_provider_actor.actor().person(),
        enabled_session: Some(bilibi_base::session::session_id("walkthrough-1-6")),
    };
    let provider_company = users
        .prove_provider_access(
            &**db.get().await?,
            &remembered_provider_actor,
            "walkthrough-provider",
            1,
            link,
        )
        .await?;
    let provider_actor = authentication
        .reprove_work_company(
            &**db.get().await?,
            &remembered_provider_actor,
            provider_company,
        )
        .await?;
    println!(
        "provider company overrides remembered desk: {}",
        provider_actor.current_company() == Some(provider_company)
            && remembered_provider_actor.current_company() != Some(provider_company)
    );
    let browser = users
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    println!("browser session for desk switch created: true");
    let authority = AgentPlan {
        grants: &grants,
        claims: &provider_claims,
    };
    users
        .choose_company(
            db,
            &browser.token,
            &browser.csrf,
            Some(2),
            &RequestInfo::default(),
        )
        .await?;
    let version = db
        .get()
        .await?
        .query_opt(
            "SELECT version FROM base_agent_api_reference WHERE tenant_id=1",
            &[],
        )
        .await?
        .map_or(0, |row| row.get(0));
    let operations = [reference_operation(91, version)];
    // Another session holds the provider's company row.
    let held_company = bilibi_walkthrough_fixture::Held::open(
        &pool,
        &format!(
            "SELECT id FROM companies WHERE tenant_id=1 AND id={} FOR UPDATE",
            provider_company.get()
        ),
    )
    .await?;
    let started = Instant::now();
    let held_seal = grants
        .seal(db, &provider_claims, "workplace-proof", None)
        .await;
    if !matches!(
        held_seal,
        Err(OAuthError::Other(ref error)) if error.is_retryable_lock_contention()
    ) || started.elapsed() > Duration::from_secs(2)
    {
        return Err(Error::Internal.into());
    }
    let started = Instant::now();
    let held_plan = plans.preview(db, &authority, &operations).await;
    if !matches!(
        held_plan,
        Err(bilibi_agent_api::Error::Backend(Error::Conflict))
    ) || started.elapsed() > Duration::from_secs(2)
    {
        return Err(Error::Internal.into());
    }
    println!("held company row returned retryable proof and plan refusals: true");
    held_company.release().await?;
    let plan = plans.preview(db, &authority, &operations).await?;
    let captured_company = plan["work_company_id"].as_i64().ok_or(Error::Internal)?;
    if captured_company != provider_company.get() {
        return Err(Error::Unauthorized.into());
    }
    println!("agent dry run used provider desk B: true");
    users
        .choose_company(
            db,
            &browser.token,
            &browser.csrf,
            Some(1),
            &RequestInfo::default(),
        )
        .await?;
    println!("browser session switched from desk B to desk A: true");
    let agent_scope = grants
        .seal(db, &provider_claims, "workplace-proof", None)
        .await?;
    if agent_scope.current_company() != Some(provider_company) {
        return Err(Error::Unauthorized.into());
    }
    println!("provider-bound agent grant re-proved after switch: true");
    provider_lock::check(db, &grants, &provider_claims, provider).await?;
    plans
        .commit(db, &agent_scope, &authority, &operations)
        .await?;
    println!("browser desk changed after preview; agent write rechecked and committed: true");
    let version = db
        .get()
        .await?
        .query_one(
            "SELECT version FROM base_agent_api_reference WHERE tenant_id=1",
            &[],
        )
        .await?
        .get(0);
    let operations = [reference_operation(92, version)];
    let plan = plans.preview(db, &authority, &operations).await?;
    let captured_company = plan["work_company_id"].as_i64().ok_or(Error::Internal)?;
    if captured_company != provider_company.get() {
        return Err(Error::Unauthorized.into());
    }
    db.get()
        .await?
        .execute(
            "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=6 AND company_id=2",
            &[],
        )
        .await?;
    let lost_desk = plans
        .commit(db, &agent_scope, &authority, &operations)
        .await;
    if lost_desk.is_ok() {
        return Err(Error::Unauthorized.into());
    }
    println!("captured desk removed after preview; commit refused: true");
    db.get().await?
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,6,2) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    users.logout(db, &browser.token, &browser.csrf).await?;
    // Another session holds the desk row.
    let held_desk = bilibi_walkthrough_fixture::Held::open(
        &pool,
        "SELECT id FROM user_desks WHERE tenant_id=1 AND user_id=6 AND company_id=2 FOR UPDATE",
    )
    .await?;
    // A desk row held by another transaction: the workplace proof takes the
    // company before the desk and bounds its wait, so the plan is refused as
    // retryable instead of hanging.
    let started = Instant::now();
    let held_desk_plan = plans.preview(db, &authority, &operations).await;
    if !matches!(
        held_desk_plan,
        Err(bilibi_agent_api::Error::Backend(Error::Conflict))
    ) || started.elapsed() > Duration::from_secs(2)
    {
        return Err(Error::Internal.into());
    }
    println!("held desk row returned a retryable plan refusal: true");
    // Archiving changes the company's status only. It keeps the desks (their
    // people still read the archived company's records) and locks no desk
    // row, so it finishes while the desk row is still held: there is no
    // company/desk lock cycle for an archive to deadlock on.
    tokio::time::timeout(
        Duration::from_secs(2),
        companies.archive_company(db, &actor, 2, Some("Walkthrough lock order")),
    )
    .await
    .map_err(|_| Error::Internal)??;
    let kept: bool = db.get().await?
        .query_one(
            "SELECT c.status='archived' AND EXISTS(SELECT 1 FROM user_desks d WHERE d.tenant_id=c.tenant_id AND d.company_id=c.id AND d.user_id=6) FROM companies c WHERE c.tenant_id=1 AND c.id=2",
            &[],
        )
        .await?
        .get(0);
    if !kept {
        return Err(Error::Internal.into());
    }
    held_desk.release().await?;
    println!("archive finished behind the held desk row and kept the desk: true");

    println!("\n== observed agent IDs ==");
    for stated in [
        Some("Codex CLI"),
        Some("codex-cli 2.1"),
        None,
        Some("codex-cli 2.1"),
    ] {
        println!(
            "observe {:?}: {}",
            stated.unwrap_or("<none>"),
            outcome(&grants.observe(db, &claims, stated, None, None).await)
        );
    }
    let listed = grants.list_connections(db, &actor).await?;
    println!(
        "listed: {} connection(s); first agent_id={:?} also seen as {:?}",
        listed.len(),
        listed[0].agent_id,
        listed[0].seen_agent_ids.keys().collect::<Vec<_>>()
    );
    for index in 0..25 {
        grants
            .observe(
                db,
                &claims,
                Some(&format!("rotating-id-{index:02}")),
                None,
                None,
            )
            .await?;
    }
    let seen = &grants.list_connections(db, &actor).await?[0].seen_agent_ids;
    println!(
        "after 25 more distinct IDs: kept {} of limit {SEEN_LIMIT}; oldest kept={:?}; '(not stated)' kept={}",
        seen.len(),
        seen.iter()
            .min_by_key(|(name, at)| (at.as_str(), name.as_str()))
            .map(|(name, _)| name),
        seen.contains_key("(not stated)")
    );
    println!(
        "other tenant lists: {} connection(s)",
        grants.list_connections(db, &other).await?.len()
    );

    println!("\n== refresh rotation and replay ==");
    println!(
        "wrong client:     {}",
        outcome(
            &grants
                .refresh(db, "chatgpt", &tokens.refresh_token, None)
                .await
        )
    );
    let rotated = grants
        .refresh(db, CLIENT_ID, &tokens.refresh_token, None)
        .await?;
    println!(
        "rotated:          access={} refresh={} expires_in={}",
        hint(&rotated.access_token),
        hint(&rotated.refresh_token),
        rotated.expires_in
    );
    println!(
        "first access token after rotation: {}",
        outcome(&grants.authenticate(db, &tokens.access_token, None).await)
    );
    println!(
        "connection {connection_id}: {}",
        connection_state(&**db.get().await?, connection_id).await?
    );
    println!(
        "replay first refresh token within grace: {}",
        outcome(
            &grants
                .refresh(db, CLIENT_ID, &tokens.refresh_token, None)
                .await
        )
    );
    // Age the spent refresh token past the one-minute reuse grace window.
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_tokens SET used_at = now() - interval '2 minutes' WHERE connection_id = $1 AND kind = 'refresh' AND used_at IS NOT NULL",
            &[&connection_id],
        )
        .await?;
    println!(
        "replay first refresh token after grace: {}",
        outcome(
            &grants
                .refresh(db, CLIENT_ID, &tokens.refresh_token, None)
                .await
        )
    );
    println!(
        "connection {connection_id}: {}",
        connection_state(&**db.get().await?, connection_id).await?
    );
    println!(
        "rotated access token now: {}",
        outcome(&grants.authenticate(db, &rotated.access_token, None).await)
    );
    println!(
        "rotated refresh token now: {}",
        outcome(
            &grants
                .refresh(db, CLIENT_ID, &rotated.refresh_token, None)
                .await
        )
    );
    println!(
        "observe on revoked grant: {}",
        outcome(&grants.observe(db, &claims, Some("late"), None, None).await)
    );

    println!("\n== refusal ==");
    let denied = grants.start_device(db, CLIENT_ID, "Denied agent").await?;
    println!(
        "deny:             {}",
        outcome(
            &grants
                .decide(db, &actor, &denied.user_code, Decision::Deny)
                .await
        )
    );
    println!(
        "poll after deny:  {}",
        outcome(&grants.exchange(db, CLIENT_ID, &denied.device_code).await)
    );

    println!("\n== expiry ==");
    let stale = grants.start_device(db, CLIENT_ID, "Slow agent").await?;
    println!("time travel: receipt expires_at = now() - 1s");
    db.get().await?
        .execute(
            "UPDATE core_agent_devices SET expires_at=now()-interval '1 second' WHERE status='pending'",
            &[],
        )
        .await?;
    println!(
        "review expired:   {}",
        outcome(&grants.device(db, &actor, &stale.user_code).await)
    );
    println!(
        "approve expired:  {}",
        outcome(
            &grants
                .decide(db, &actor, &stale.user_code, Decision::Approve)
                .await
        )
    );
    println!(
        "poll expired:     {}",
        outcome(&grants.exchange(db, CLIENT_ID, &stale.device_code).await)
    );
    let (ended_id, ended) = connect(db, &grants, &actor, "Ending agent").await?;
    println!("time travel: connection {ended_id} expires_at = now() - 1s");
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET expires_at=now()-interval '1 second' WHERE id=$1",
            &[&ended_id],
        )
        .await?;
    println!(
        "access after end: {}",
        outcome(&grants.authenticate(db, &ended.access_token, None).await)
    );
    println!(
        "refresh after end: {}",
        outcome(
            &grants
                .refresh(db, CLIENT_ID, &ended.refresh_token, None)
                .await
        )
    );

    println!("\n== injected identity proof ==");
    let (frozen_id, frozen) = connect(db, &grants, &actor, "Frozen agent").await?;
    println!("account 1 suspended (UPDATE users SET status='suspended')");
    db.get()
        .await?
        .execute("UPDATE users SET status='suspended' WHERE id=1", &[])
        .await?;
    println!(
        "refresh while suspended: {}",
        outcome(
            &grants
                .refresh(db, CLIENT_ID, &frozen.refresh_token, None)
                .await
        )
    );
    println!(
        "connection {frozen_id}: {} (refusal did not spend the token)",
        connection_state(&**db.get().await?, frozen_id).await?
    );
    db.get()
        .await?
        .execute("UPDATE users SET status='active' WHERE id=1", &[])
        .await?;
    println!(
        "refresh after reinstatement: {}",
        outcome(
            &grants
                .refresh(db, CLIENT_ID, &frozen.refresh_token, None)
                .await
        )
    );

    println!("\n== revocation by owner ==");
    let (own_id, own) = connect(db, &grants, &actor, "Revoked agent").await?;
    println!(
        "other tenant revokes {own_id}: {}",
        outcome(&grants.revoke(db, &other, own_id).await)
    );
    println!(
        "owner revokes {own_id}:        {}",
        outcome(&grants.revoke(db, &actor, own_id).await)
    );
    println!(
        "owner revokes again:      {}",
        outcome(&grants.revoke(db, &actor, own_id).await)
    );
    println!(
        "access after revoke:      {}",
        outcome(&grants.authenticate(db, &own.access_token, None).await)
    );

    println!("\n== account credential resets revoke AI ==");
    let staff = sessions
        .check(&**db.get().await?, "walkthrough-1-3")
        .await?;
    let (reset_id, reset_connection) = connect(db, &grants, &staff, "Password reset agent").await?;
    let reset_resource = "https://bilibi.localhost/mcp";
    let reset_callback = "https://reset-client.example.test/callback";
    let reset_verifier = "walkthrough-reset-code-verifier-with-enough-entropy";
    let reset_client = grants
        .register_client(
            db,
            &serde_json::from_value::<ClientRegistration>(json!({
                "client_name":"Reset check app",
                "redirect_uris":[reset_callback]
            }))
            .unwrap(),
        )
        .await?;
    let reset_client_id = reset_client["client_id"].as_str().unwrap().to_owned();
    let reset_params = AuthorizeParams {
        client_id: reset_client_id.clone(),
        redirect_uri: reset_callback.into(),
        response_type: "code".into(),
        resource: reset_resource.into(),
        scope: None,
        code_challenge: code_challenge(reset_verifier),
        code_challenge_method: "S256".into(),
        state: None,
    };
    let reset_code = grants
        .authorize(db, &staff, &reset_params, reset_resource)
        .await?;
    let reset_token = "walkthrough-password-reset-token";
    db.get().await?
        .execute(
            "INSERT INTO password_reset_tokens(identity_id,token_hash,created_at,expires_at) VALUES((SELECT identity_id FROM users WHERE tenant_id=1 AND id=3),sha256(convert_to($1,'UTF8')),now(),now()+interval '1 hour') ON CONFLICT (identity_id) DO UPDATE SET token_hash=excluded.token_hash,created_at=excluded.created_at,expires_at=excluded.expires_at",
            &[&reset_token],
        )
        .await?;
    users
        .reset_password(
            db,
            "staff@example.test",
            reset_token,
            "walkthrough-reset-secret",
        )
        .await?;
    let reset_refused = grants
        .authenticate(db, &reset_connection.access_token, None)
        .await;
    if !matches!(
        reset_refused,
        Err(OAuthError::ConnectionEnded {
            ref end_reason,
            ..
        }) if end_reason.as_deref() == Some("password_reset")
    ) {
        return Err(Error::Internal.into());
    }
    let reset_code_refused = grants
        .exchange_code(
            db,
            &CodeExchange {
                code: reset_code,
                client_id: reset_client_id.clone(),
                redirect_uri: reset_callback.into(),
                code_verifier: reset_verifier.into(),
                resource: reset_resource.into(),
            },
            reset_resource,
        )
        .await;
    if !matches!(reset_code_refused, Err(OAuthError::InvalidGrant)) {
        return Err(Error::Internal.into());
    }
    println!(
        "password reset: pending approval refused invalid_grant and next bearer refused connection_ended(password_reset); {}",
        connection_state(&**db.get().await?, reset_id).await?
    );

    let approval_after_reset = grants
        .authorize(db, &staff, &reset_params, reset_resource)
        .await;
    if !matches!(
        approval_after_reset,
        Err(OAuthError::Other(Error::Unauthorized))
    ) {
        return Err("approval after password reset was not refused with its ended session".into());
    }
    println!("password reset before approval: ended browser session refused approval: true");

    sign_in_session(&**db.get().await?, 1, 3).await?;
    let (two_factor_id, two_factor_connection) =
        connect(db, &grants, &staff, "2FA reset agent").await?;
    db.get().await?
        .execute(
            "INSERT INTO user_two_factor(identity_id,secret,confirmed_at) VALUES((SELECT identity_id FROM users WHERE tenant_id=1 AND id=3),'{}',now()) ON CONFLICT (identity_id) DO UPDATE SET confirmed_at=now()",
            &[],
        )
        .await?;
    users
        .reset_two_factor_by_email(db, "staff@example.test")
        .await?;
    let two_factor_refused = grants
        .authenticate(db, &two_factor_connection.access_token, None)
        .await;
    if !matches!(two_factor_refused, Err(OAuthError::ConnectionEnded { .. })) {
        return Err(Error::Internal.into());
    }
    println!(
        "2FA reset: next bearer refused connection_ended; {}",
        connection_state(&**db.get().await?, two_factor_id).await?
    );
    let ended: i64 = db.get().await?
        .query_one(
            "SELECT count(*) FROM core_agent_connections WHERE tenant_id=1 AND user_id=3 AND revoked_at IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    println!("ended connections retained for Connected AI page: {ended}");

    println!("\n== PKCE authorization code (MCP) ==");
    let resource = "https://bilibi.localhost/mcp";
    let callback = "https://chatgpt.com/connector_platform_oauth_redirect";
    let registration = |uri: &str| {
        serde_json::from_value::<ClientRegistration>(
            json!({"client_name":"ChatGPT", "redirect_uris":[uri]}),
        )
        .unwrap()
    };
    println!(
        "register wildcard client: {}",
        outcome(
            &grants
                .register_client(db, &registration("https://*.chatgpt.com/cb"))
                .await
        )
    );
    println!(
        "register http client: {}",
        outcome(
            &grants
                .register_client(db, &registration("http://chatgpt.com/cb"))
                .await
        )
    );
    let registered = grants.register_client(db, &registration(callback)).await?;
    let registered_id = registered["client_id"].as_str().unwrap();
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk-verifier";
    let params = AuthorizeParams {
        client_id: registered_id.into(),
        redirect_uri: callback.into(),
        response_type: "code".into(),
        resource: resource.into(),
        scope: None,
        code_challenge: code_challenge(verifier),
        code_challenge_method: "S256".into(),
        state: Some("xyz".into()),
    };
    for (label, broken) in [
        (
            "unknown client",
            AuthorizeParams {
                client_id: "claude".into(),
                ..params.clone()
            },
        ),
        (
            "unregistered callback",
            AuthorizeParams {
                redirect_uri: "https://chatgpt.com/other".into(),
                ..params.clone()
            },
        ),
        (
            "plain PKCE",
            AuthorizeParams {
                code_challenge_method: "plain".into(),
                ..params.clone()
            },
        ),
        (
            "other resource",
            AuthorizeParams {
                resource: "https://elsewhere".into(),
                ..params.clone()
            },
        ),
        (
            "other scope",
            AuthorizeParams {
                scope: Some("admin".into()),
                ..params.clone()
            },
        ),
    ] {
        println!(
            "{label:<22}{}",
            outcome(&grants.authorization_request(db, &broken, resource).await)
        );
    }
    let request = grants.authorization_request(db, &params, resource).await?;
    println!(
        "valid request:        client_name={:?} state={:?} scope={:?}",
        request.client_name, request.state, request.scope
    );
    let code = grants.authorize(db, &actor, &params, resource).await?;
    println!("consented:            code={}", hint(&code));
    let exchange = CodeExchange {
        code: code.clone(),
        client_id: registered_id.into(),
        redirect_uri: callback.into(),
        code_verifier: verifier.into(),
        resource: resource.into(),
    };
    println!(
        "wrong verifier:       {}",
        outcome(
            &grants
                .exchange_code(
                    db,
                    &CodeExchange {
                        code_verifier: format!("{verifier}x"),
                        ..exchange.clone()
                    },
                    resource,
                )
                .await
        )
    );
    println!(
        "wrong resource:       {}",
        outcome(
            &grants
                .exchange_code(db, &exchange, "https://elsewhere")
                .await
        )
    );
    let mcp = grants.exchange_code(db, &exchange, resource).await?;
    println!(
        "redeemed:             access={} scope={:?} expires_in={}",
        hint(&mcp.access_token),
        mcp.scope,
        mcp.expires_in
    );
    println!(
        "bearer for resource:  {}",
        outcome(
            &grants
                .authenticate(db, &mcp.access_token, Some(resource))
                .await
        )
    );
    println!(
        "bearer without resource: {}",
        outcome(&grants.authenticate(db, &mcp.access_token, None).await)
    );
    let mcp_rotated = grants
        .refresh(db, "chatgpt", &mcp.refresh_token, Some(resource))
        .await;
    println!("refresh as chatgpt:   {}", outcome(&mcp_rotated));
    println!(
        "code replay:          {}",
        outcome(&grants.exchange_code(db, &exchange, resource).await)
    );
    println!(
        "bearer after replay:  {}",
        outcome(
            &grants
                .authenticate(db, &mcp.access_token, Some(resource))
                .await
        )
    );
    println!(
        "raw code in any code row: {}",
        stored_plaintext(&**db.get().await?, "core_agent_authorization_codes", &code).await?
    );

    println!("\n== device grant for the MCP resource ==");
    // A cloud app has no browser callback: it asks the device grant for the
    // MCP audience, and may not name itself.
    let foreign = grants
        .start_device_for(
            db,
            CLIENT_ID,
            Some("Cloud bot"),
            Some("https://elsewhere/mcp"),
            resource,
        )
        .await;
    println!("foreign resource:     {}", outcome(&foreign));
    let cloud = grants
        .start_device_for(db, CLIENT_ID, None, Some(resource), resource)
        .await?;
    let review = grants.device(db, &actor, &cloud.user_code).await?;
    println!("unnamed request:      reviewed as {:?}", review.agent_id);
    grants
        .decide(db, &actor, &cloud.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let cloud_tokens = grants.exchange(db, CLIENT_ID, &cloud.device_code).await?;
    let at_mcp = grants
        .authenticate(db, &cloud_tokens.access_token, Some(resource))
        .await;
    let at_other = grants
        .authenticate(
            db,
            &cloud_tokens.access_token,
            Some("https://other.example/mcp"),
        )
        .await;
    println!("token scope:          {:?}", cloud_tokens.scope);
    println!("bearer at /mcp:       {}", outcome(&at_mcp));
    println!("bearer at other:      {}", outcome(&at_other));
    let wrong_resource = grants
        .refresh(
            db,
            CLIENT_ID,
            &cloud_tokens.refresh_token,
            Some("https://other.example/mcp"),
        )
        .await;
    let refreshed = grants
        .refresh(db, CLIENT_ID, &cloud_tokens.refresh_token, Some(resource))
        .await?;
    let renewed = grants
        .authenticate(db, &refreshed.access_token, Some(resource))
        .await?;
    println!("refresh with wrong resource: {}", outcome(&wrong_resource));
    println!("refresh for resource: same approved connection");
    if !matches!(foreign, Err(OAuthError::InvalidTarget))
        || review.agent_id != bilibi_agent::DEFAULT_APP
        || cloud_tokens.scope.as_deref() != Some("bilibi")
        || !matches!(at_other, Err(OAuthError::InvalidToken))
        || !matches!(wrong_resource, Err(OAuthError::InvalidGrant))
        || !matches!(at_mcp, Ok(original) if original.connection == renewed.connection)
    {
        return Err(
            "the device grant did not retain the approved MCP connection across refresh".into(),
        );
    }

    println!("\n== device grant for a registered client ==");
    // A cloud app registers itself for the device grant, with no callback,
    // and only that client redeems the code it was issued.
    let cloud = grants
        .register_client(
            db,
            &serde_json::from_value(json!({
                "client_name": "Cloud app",
                "grant_types": [bilibi_agent::DEVICE_GRANT, "refresh_token"],
            }))?,
        )
        .await?;
    let cloud_client = cloud["client_id"].as_str().unwrap_or_default().to_owned();
    println!(
        "registered:           grant_types={} redirect_uris={}",
        cloud["grant_types"], cloud["redirect_uris"]
    );
    let neither = grants
        .register_client(
            db,
            &serde_json::from_value(
                json!({"client_name": "No grant", "grant_types": ["refresh_token"]}),
            )?,
        )
        .await;
    println!("neither grant:        {}", outcome(&neither));
    let unregistered = grants
        .start_device_for(db, "nobody-registered-this", None, None, resource)
        .await;
    println!("unknown client:       {}", outcome(&unregistered));
    let code_only = grants
        .start_device_for(db, registered_id, None, None, resource)
        .await;
    println!("code-grant client:    {}", outcome(&code_only));
    let by_client = grants
        .start_device_for(db, &cloud_client, None, Some(resource), resource)
        .await?;
    let named = grants.device(db, &actor, &by_client.user_code).await?;
    println!("review names:         {:?}", named.agent_id);
    grants
        .decide(db, &actor, &by_client.user_code, Decision::Approve)
        .await?;
    let foreign_redeem = grants.exchange(db, CLIENT_ID, &by_client.device_code).await;
    println!("redeem as another:    {}", outcome(&foreign_redeem));
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let own_redeem = grants
        .exchange(db, &cloud_client, &by_client.device_code)
        .await;
    println!("redeem as itself:     {}", outcome(&own_redeem));
    if cloud["redirect_uris"] != json!([])
        || !matches!(neither, Err(OAuthError::InvalidClientMetadata))
        || !matches!(unregistered, Err(OAuthError::InvalidClient))
        || !matches!(code_only, Err(OAuthError::UnauthorizedClient))
        || named.agent_id != "Cloud app"
        || !matches!(foreign_redeem, Err(OAuthError::InvalidClient))
        || own_redeem.is_err()
    {
        return Err("the device grant did not hold a registered client to its own code".into());
    }

    println!("\n== Claude's published client metadata ==");
    // Claude lists a jwt-bearer grant Bilibi does not offer. Both ways in keep
    // the grants Bilibi supports and drop that one (#1513).
    let claude_id = "https://claude.ai/oauth/mcp-oauth-client-metadata";
    let claude: serde_json::Value =
        serde_json::from_str(include_str!("agent-access/claude-client-metadata.json"))?;
    let fetched = ClientRegistration::from_document(claude_id, claude.clone())?;
    println!(
        "metadata document:    grant_types={}",
        fetched["grant_types"]
    );
    let registered = grants
        .register_client(db, &serde_json::from_value(claude.clone())?)
        .await?;
    println!(
        "dynamic registration: grant_types={}",
        registered["grant_types"]
    );
    let mut unsupported = claude.clone();
    unsupported["grant_types"] = json!(["urn:ietf:params:oauth:grant-type:jwt-bearer"]);
    let unsupported_document = ClientRegistration::from_document(claude_id, unsupported.clone());
    let unsupported_registration = grants
        .register_client(db, &serde_json::from_value(unsupported)?)
        .await;
    let Err(OAuthError::ClientDocument(why)) = unsupported_document else {
        return Err("a document with no supported grant was not refused".into());
    };
    println!("no supported grant:   document {why}");
    println!(
        "no supported grant:   registration {}",
        outcome(&unsupported_registration)
    );
    let supported = json!(["authorization_code", "refresh_token"]);
    if fetched["grant_types"] != supported
        || registered["grant_types"] != supported
        || !matches!(
            unsupported_registration,
            Err(OAuthError::InvalidClientMetadata)
        )
    {
        return Err("Claude's metadata was not reduced to the supported grants".into());
    }

    println!("\n== AI Connect in the audit log ==");
    // Every step leaves one action record; a refusal keeps its plain reason
    // and no record holds a code, verifier or token.
    let steps: Vec<(String, String, String, i64)> = db
        .get()
        .await?
        .query(
            "SELECT event, payload->>'result', coalesce(payload->>'reason',''), count(*) \
             FROM base_audit_actions WHERE event LIKE 'agent\\_access.%' \
             GROUP BY 1,2,3 ORDER BY 1,2,3",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    for (event, result, reason, count) in &steps {
        println!("{event:<34}{result:<10}{count:>3}  {reason}");
    }
    for (event, result, reason) in [
        ("agent_access.client.register", "ok", ""),
        (
            "agent_access.client.register",
            "refused",
            "the registration lists no grant_types that Bilibi supports",
        ),
        (
            "agent_access.code.exchange",
            "refused",
            "the PKCE code verifier does not match",
        ),
        (
            "agent_access.code.exchange",
            "refused",
            "the code was used twice, so the connection was ended",
        ),
        ("agent_access.connection.authorize", "committed", ""),
        ("agent_access.connection.end", "committed", ""),
        ("agent_access.device.start", "ok", ""),
    ] {
        if !steps
            .iter()
            .any(|step| step.0 == event && step.1 == result && step.2 == reason)
        {
            return Err(format!("no {result} audit record for {event} {reason}").into());
        }
    }
    for secret in [
        code.as_str(),
        verifier,
        &mcp.access_token,
        &mcp.refresh_token,
    ] {
        if stored_plaintext(&**db.get().await?, "base_audit_actions", secret).await? {
            return Err("an audit record holds a code, verifier or token".into());
        }
    }

    println!("\n== user-code guessing ==");
    // One account's lookups in a minute are bounded, so a signed-in person
    // cannot search for someone else's pending code.
    let mut misses = 0u32;
    let mut slowed = 0u32;
    for _ in 0..=bilibi_agent::DEVICE_LOOKUPS_PER_MINUTE {
        match grants.device(db, &other, "ZZZZ-ZZZZ").await {
            Err(OAuthError::InvalidUserCode) => misses += 1,
            Err(OAuthError::SlowDown) => slowed += 1,
            answer => return Err(format!("unexpected lookup answer: {}", outcome(&answer)).into()),
        }
    }
    println!("lookups by one account: {misses} missed, then {slowed} refused with slow_down");
    if misses != bilibi_agent::DEVICE_LOOKUPS_PER_MINUTE || slowed != 1 {
        return Err("user-code lookups were not bounded per account".into());
    }

    println!("\n== device receipt cleanup ==");
    // The public endpoint writes a receipt per request; the scheduled worker
    // deletes them a day after they expired. Time travel: every finished
    // receipt of this run expired two days ago.
    let waiting = grants.start_device(db, CLIENT_ID, "Still waiting").await?;
    let aged = db.get().await?
        .execute(
            "UPDATE core_agent_devices SET expires_at=now()-interval '2 days' WHERE status IN ('used','denied','approved')",
            &[],
        )
        .await?;
    let connections_before: i64 = db
        .get()
        .await?
        .query_one("SELECT count(*) FROM core_agent_connections", &[])
        .await?
        .get(0);
    let deleted = grants.prune_devices(db).await?;
    let left: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM core_agent_devices WHERE expires_at < now()-interval '1 day'",
            &[],
        )
        .await?
        .get(0);
    let connections_after: i64 = db
        .get()
        .await?
        .query_one("SELECT count(*) FROM core_agent_connections", &[])
        .await?
        .get(0);
    let still_waiting = grants.device(db, &actor, &waiting.user_code).await;
    println!("receipts aged two days: {aged}; deleted: {deleted}; old ones left: {left}");
    println!("a receipt still waiting: {}", outcome(&still_waiting));
    println!("connections before and after: {connections_before} and {connections_after}");
    if aged == 0
        || deleted != aged
        || left != 0
        || still_waiting.is_err()
        || connections_before != connections_after
    {
        return Err("the device receipt cleanup did not delete exactly the old receipts".into());
    }
    println!("second run deletes: {}", grants.prune_devices(db).await?);

    println!("\n== host throttle ==");
    let throttle = Throttle::default();
    let decisions: Vec<bool> = (0..4)
        .map(|_| throttle.allow("device:203.0.113.9", 3))
        .collect();
    println!("four requests with limit 3 per minute: {decisions:?}");

    println!("\n== shared AI Connect connection operations ==");
    sign_in_session(&**db.get().await?, 1, 1).await?;
    let (conn_a_id, conn_a) = connect(db, &grants, &actor, "Primary MCP").await?;
    let (conn_b_id, conn_b) = connect(db, &grants, &actor, "Secondary MCP").await?;
    let (foreign_id, _) = connect(db, &grants, &other, "Foreign tenant MCP").await?;
    let claims_a = grants.authenticate(db, &conn_a.access_token, None).await?;
    let agent_scope_a = grants.seal(db, &claims_a, "conn-ops", None).await?;
    let auth_a = AgentPlan {
        grants: &grants,
        claims: &claims_a,
    };

    let listed_all = registry
        .read(db, &agent_scope_a, LIST_CONNECTIONS, &json!({}))
        .await?;
    let entries = listed_all["result"]["entries"]
        .as_array()
        .ok_or(Error::Internal)?;
    let row_a = entries
        .iter()
        .find(|entry| entry["id"] == conn_a_id)
        .ok_or(Error::Internal)?;
    let row_b = entries
        .iter()
        .find(|entry| entry["id"] == conn_b_id)
        .ok_or(Error::Internal)?;
    let initial_handle_a = row_a["handle"]
        .as_str()
        .filter(|h| !h.is_empty())
        .ok_or(Error::Internal)?
        .to_owned();
    let initial_handle_b = row_b["handle"]
        .as_str()
        .filter(|h| !h.is_empty())
        .ok_or(Error::Internal)?
        .to_owned();
    if row_a["current"] != true
        || row_a["status"] != "on"
        || row_b["current"] != false
        || row_b["status"] != "on"
        || entries.iter().any(|entry| entry["id"] == foreign_id)
    {
        return Err(Error::Internal.into());
    }
    let impersonated = authentication
        .authenticate_session(
            &**db.get().await?,
            1,
            1,
            Some(3),
            None,
            "walkthrough".into(),
        )
        .await?;
    if !matches!(
        registry
            .read(db, &impersonated, LIST_CONNECTIONS, &json!({}))
            .await,
        Err(bilibi_agent_api::Error::Forbidden)
    ) {
        return Err(Error::Internal.into());
    }
    println!("list as agent ok (self current=true, other current=false, impersonation forbidden)");

    // Calling AI sets its own @handle through core.agent.connection.set_handle.
    let described_handle = registry
        .describe(&**db.get().await?, &agent_scope_a, SET_HANDLE)
        .await?;
    if described_handle["output"]["x-plan-only"] != true
        || described_handle["input"]["required"] != json!(["handle"])
        || described_handle["step_up"] != json!([])
    {
        return Err(format!("unexpected describe for {SET_HANDLE}: {described_handle}").into());
    }
    if !matches!(
        registry
            .describe(&**db.get().await?, &actor, SET_HANDLE)
            .await,
        Err(bilibi_agent_api::Error::ChannelNotAllowed)
    ) {
        return Err(format!("browser channel must not access {SET_HANDLE}").into());
    }
    for bad in [
        "",
        "@",
        "-bad",
        "_bad",
        "bad handle",
        "bad.handle",
        &"a".repeat(64),
    ] {
        let bad_plan = plans
            .preview(
                db,
                &auth_a,
                &[PlannedOperation {
                    key: SET_HANDLE.into(),
                    input: json!({ "handle": bad }),
                }],
            )
            .await?;
        if bad_plan["valid"] != false
            || bad_plan["results"][0]["error"]["fields"]["handle"]
                .as_array()
                .is_none_or(|arr| arr.is_empty())
        {
            return Err(format!("invalid handle {bad:?} should be refused: {bad_plan}").into());
        }
    }
    let dup_plan = plans
        .preview(
            db,
            &auth_a,
            &[PlannedOperation {
                key: SET_HANDLE.into(),
                input: json!({ "handle": initial_handle_b }),
            }],
        )
        .await?;
    if dup_plan["valid"] != false
        || dup_plan["results"][0]["error"]["fields"]["handle"]
            .as_array()
            .is_none_or(|arr| arr.is_empty())
    {
        return Err(format!("duplicate handle should be refused: {dup_plan}").into());
    }
    let tokens_before: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM core_agent_tokens WHERE connection_id=$1",
            &[&conn_a_id],
        )
        .await?
        .get(0);
    let perm_before: String = db
        .get()
        .await?
        .query_one(
            "SELECT permission_level FROM core_agent_connections WHERE id=$1",
            &[&conn_a_id],
        )
        .await?
        .get(0);
    let set_ops = [PlannedOperation {
        key: SET_HANDLE.into(),
        input: json!({ "handle": "@LiveNPC-FM" }),
    }];
    let set_plan = plans.preview(db, &auth_a, &set_ops).await?;
    if set_plan["valid"] != true
        || set_plan["results"][0]["preview"]["result"]["handle"] != "livenpc-fm"
    {
        return Err(format!("valid set_handle preview failed: {set_plan}").into());
    }
    let set_commit = plans
        .commit_with_review(
            db,
            &agent_scope_a,
            &auth_a,
            &set_ops,
            CommitReview::WithoutReview,
        )
        .await?;
    if set_commit["results"][0]["result"]["result"]["handle"] != "livenpc-fm" {
        return Err(format!("set_handle commit returned unexpected body: {set_commit}").into());
    }
    // Setting to the same handle again succeeds (no self-collision).
    let same_commit = plans
        .commit_with_review(
            db,
            &agent_scope_a,
            &auth_a,
            &[PlannedOperation {
                key: SET_HANDLE.into(),
                input: json!({ "handle": "livenpc-fm" }),
            }],
            CommitReview::WithoutReview,
        )
        .await?;
    if same_commit["results"][0]["result"]["result"]["handle"] != "livenpc-fm" {
        return Err(format!("idempotent set_handle failed: {same_commit}").into());
    }
    let tokens_after: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM core_agent_tokens WHERE connection_id=$1",
            &[&conn_a_id],
        )
        .await?
        .get(0);
    let perm_after: String = db
        .get()
        .await?
        .query_one(
            "SELECT permission_level FROM core_agent_connections WHERE id=$1",
            &[&conn_a_id],
        )
        .await?
        .get(0);
    let audit_row = db
        .get()
        .await?
        .query_opt(
            "SELECT old_values->>'handle', new_values->>'handle' \
             FROM base_audit_mutations \
             WHERE tenant_id=1 AND auditable_type='agent_connection' AND auditable_id=$1 \
               AND new_values->>'handle'='livenpc-fm' \
             ORDER BY id ASC LIMIT 1",
            &[&conn_a_id.to_string()],
        )
        .await?
        .ok_or("missing audit mutation row for set_handle")?;
    let audit_old: Option<String> = audit_row.get(0);
    let audit_new: Option<String> = audit_row.get(1);
    if tokens_before != tokens_after
        || perm_before != perm_after
        || audit_old.as_deref() != Some(initial_handle_a.as_str())
        || audit_new.as_deref() != Some("livenpc-fm")
    {
        return Err(format!(
            "set_handle audit or invariant check failed: tokens={tokens_before}->{tokens_after}, perm={perm_before}->{perm_after}, audit={audit_old:?}->{audit_new:?}"
        )
        .into());
    }
    let listed_after_handle = registry
        .read(db, &agent_scope_a, LIST_CONNECTIONS, &json!({}))
        .await?;
    let after_entries = listed_after_handle["result"]["entries"]
        .as_array()
        .ok_or(Error::Internal)?;
    let row_a_after = after_entries
        .iter()
        .find(|entry| entry["id"] == conn_a_id)
        .ok_or(Error::Internal)?;
    let row_b_after = after_entries
        .iter()
        .find(|entry| entry["id"] == conn_b_id)
        .ok_or(Error::Internal)?;
    if row_a_after["handle"] != "livenpc-fm" || row_b_after["handle"] != initial_handle_b {
        return Err(format!(
            "connection.list handle mismatch: a={}, b={}",
            row_a_after["handle"], row_b_after["handle"]
        )
        .into());
    }
    let mut page_handle_live = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "connections",
            scope: Some(&actor),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?;
    let page_after_handle = page_handle_live
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Refresh,
            db,
        })
        .await?
        .html;
    if !page_after_handle.contains(&format!("id=\"connection-handle-{conn_a_id}\""))
        || !page_after_handle.contains("livenpc-fm")
    {
        return Err("AI Connect page did not render updated handle livenpc-fm".into());
    }
    println!(
        "set_handle over agent API verified (describe, validation, uniqueness, audit, list, page)"
    );

    let self_switch = [PlannedOperation {
        key: SWITCH_OFF_CONNECTION.into(),
        input: json!({"id": conn_a_id}),
    }];
    let self_switch_plan = plans.preview(db, &auth_a, &self_switch).await?;
    if self_switch_plan["valid"] != false
        || self_switch_plan["results"][0]["error"]["fields"]["id"]
            .as_array()
            .is_none_or(|arr| arr.is_empty())
    {
        return Err(Error::Internal.into());
    }
    let foreign_switch = [PlannedOperation {
        key: SWITCH_OFF_CONNECTION.into(),
        input: json!({"id": foreign_id}),
    }];
    let foreign_switch_plan = plans.preview(db, &auth_a, &foreign_switch).await?;
    if foreign_switch_plan["valid"] != false
        || foreign_switch_plan["results"][0]["error"]["code"] != "not_found"
    {
        return Err(Error::Internal.into());
    }

    let switch_b = [PlannedOperation {
        key: SWITCH_OFF_CONNECTION.into(),
        input: json!({"id": conn_b_id}),
    }];
    let switch_plan = plans.preview(db, &auth_a, &switch_b).await?;
    if switch_plan["valid"] != true {
        return Err(Error::Internal.into());
    }
    let switch_committed = plans
        .commit_with_review(
            db,
            &agent_scope_a,
            &auth_a,
            &switch_b,
            CommitReview::ReviewedCard,
        )
        .await?;
    let sw_res = &switch_committed["results"][0]["result"]["result"];
    if sw_res["enabled"] != false || sw_res["status"] != "off" {
        return Err(Error::Internal.into());
    }
    let claims_b = grants.authenticate(db, &conn_b.access_token, None).await?;
    if !matches!(
        grants.seal(db, &claims_b, "after-switch-off", None).await,
        Err(OAuthError::InvalidToken)
    ) {
        return Err(Error::Internal.into());
    }
    let after_sw = registry
        .read(db, &agent_scope_a, LIST_CONNECTIONS, &json!({}))
        .await?;
    if after_sw["result"]["entries"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == conn_b_id))
        .is_none_or(|r| r["status"] != "off" || r["enabled"] != false)
    {
        return Err(Error::Internal.into());
    }
    println!("switch_off of other live connection via plan+commit verified");

    let self_revoke = [PlannedOperation {
        key: REVOKE_CONNECTION.into(),
        input: json!({"id": conn_a_id}),
    }];
    let self_revoke_plan = plans.preview(db, &auth_a, &self_revoke).await?;
    if self_revoke_plan["valid"] != false
        || self_revoke_plan["results"][0]["error"]["fields"]["id"]
            .as_array()
            .is_none_or(|arr| arr.is_empty())
    {
        return Err(Error::Internal.into());
    }
    let revoke_b = [PlannedOperation {
        key: REVOKE_CONNECTION.into(),
        input: json!({"id": conn_b_id}),
    }];
    let revoke_plan = plans.preview(db, &auth_a, &revoke_b).await?;
    if revoke_plan["valid"] != true {
        return Err(Error::Internal.into());
    }
    let revoke_committed = plans
        .commit_with_review(
            db,
            &agent_scope_a,
            &auth_a,
            &revoke_b,
            CommitReview::ReviewedCard,
        )
        .await?;
    let rev_res = &revoke_committed["results"][0]["result"]["result"];
    if rev_res["revoked"] != true
        || rev_res["status"] != "revoked"
        || rev_res["end_reason"] != "turned_off"
    {
        return Err(Error::Internal.into());
    }
    if !matches!(
        grants.authenticate(db, &conn_b.access_token, None).await,
        Err(OAuthError::ConnectionEnded {
            ref end_reason,
            ..
        }) if end_reason.as_deref() == Some("turned_off")
    ) {
        return Err(Error::Internal.into());
    }
    let repeat_revoke = plans.preview(db, &auth_a, &revoke_b).await?;
    if repeat_revoke["valid"] != false
        || repeat_revoke["results"][0]["error"]["code"] != "not_found"
    {
        return Err(Error::Internal.into());
    }
    let only_live = registry
        .read(
            db,
            &agent_scope_a,
            LIST_CONNECTIONS,
            &json!({"include_revoked": false}),
        )
        .await?;
    if only_live["result"]["entries"]
        .as_array()
        .is_none_or(|rows| rows.iter().any(|r| r["id"] == conn_b_id))
    {
        return Err(Error::Internal.into());
    }
    println!("revoke of switched-off connection via plan+commit verified");

    let (conn_c_id, _) = connect(db, &grants, &actor, "Page contracts MCP").await?;
    let mut ai_status_live = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "ai_status",
            scope: Some(&actor),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?;
    let switch_off_evt = json!({"type": "switch_off", "id": conn_c_id.to_string()});
    ai_status_live
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&switch_off_evt),
            db,
        })
        .await?;
    let mut conns_page_live = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "connections",
            scope: Some(&actor),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?;
    let switch_on_evt = json!({"type": "switch_on", "id": conn_c_id.to_string()});
    conns_page_live
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&switch_on_evt),
            db,
        })
        .await?;
    conns_page_live
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&switch_off_evt),
            db,
        })
        .await?;
    let revoke_open = json!({"type": "revoke", "id": conn_c_id.to_string()});
    let revoke_confirm = json!({"type": "confirm_revoke"});
    conns_page_live
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&revoke_open),
            db,
        })
        .await?;
    let revoked_view = conns_page_live
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&revoke_confirm),
            db,
        })
        .await?;
    if !revoked_view.html.contains("Connection revoked.") {
        return Err(Error::Internal.into());
    }
    println!(
        "browser PageContracts switch_off (ai_status & connections) and confirm_revoke verified"
    );

    let (replaced_id, replaced_tokens) = connect(db, &grants, &actor, "Replaced MCP").await?;
    // The person had lowered this connection before the app asks to connect again.
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='review' WHERE id=$1",
            &[&replaced_id],
        )
        .await?;
    let replacement_start = grants.start_device(db, CLIENT_ID, "Replaced MCP").await?;
    let mut replace_query = std::collections::HashMap::new();
    replace_query.insert("user_code".into(), replacement_start.user_code.clone());
    let mut device_live = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "device",
            scope: Some(&actor),
            path: &empty,
            query: &replace_query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?;
    let card = device_live
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Refresh,
            db,
        })
        .await?
        .html;
    for expected in [
        "An app is asking to connect as you.",
        "id=\"device-approver\"",
        "id=\"device-tenant\"",
        "Replaced MCP · Ask before saving · approved",
        "A replacement keeps the lowest permission it replaces: Ask before saving.",
    ] {
        if !card.contains(expected) {
            return Err(format!("the approval card does not show: {expected}").into());
        }
    }
    if card.contains("wants to connect") {
        return Err("the approval card puts the app's own name in its sentence".into());
    }
    let approve_replace = json!({"type": "approve", "replacement": "replace"});
    device_live
        .update(bilibi_ui::page::LiveRequest {
            scope: &actor,
            credential: "walkthrough-1-1",
            input: bilibi_ui::page::LiveInput::Event(&approve_replace),
            db,
        })
        .await?;
    let replaced_session: Option<String> = db
        .get()
        .await?
        .query_one(
            "SELECT enabled_session_id FROM core_agent_connections WHERE id=$1",
            &[&replaced_id],
        )
        .await?
        .get(0);
    let after_replace = registry
        .read(db, &agent_scope_a, LIST_CONNECTIONS, &json!({}))
        .await?;
    let replaced_entry = after_replace["result"]["entries"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == replaced_id))
        .ok_or(Error::Internal)?;
    if replaced_session.is_some()
        || replaced_entry["status"] != "revoked"
        || replaced_entry["live"] != false
        || replaced_entry["enabled"] != false
        || replaced_entry["end_reason"] != "replaced"
    {
        return Err(Error::Internal.into());
    }
    match grants
        .authenticate(db, &replaced_tokens.access_token, None)
        .await
    {
        Err(error) => {
            let Some((Some((id, code)), body)) = error.invalid_token_refusal() else {
                return Err(Error::Internal.into());
            };
            if id != replaced_id
                || code != "connection_ended:replaced"
                || body["end_reason"] != "replaced"
            {
                return Err(Error::Internal.into());
            }
        }
        Ok(_) => return Err(Error::Internal.into()),
    }
    println!("replaced connection clears enabled_session_id and lists enabled=false");
    let kept_level: String = db
        .get()
        .await?
        .query_one(
            "SELECT permission_level FROM core_agent_connections WHERE agent_id='Replaced MCP' AND revoked_at IS NULL",
            &[],
        )
        .await?
        .get(0);
    if kept_level != "review" {
        return Err(
            format!("the replacement started at {kept_level}, not the lowered level").into(),
        );
    }
    println!("the card names the account, the tenant and the kept permission; the replacement starts at: {kept_level}");

    println!("\n== cross-tenant portable AI Connect continuity ==");
    let sessions = services.get::<bilibi_base::session::Sessions>(bilibi_base::session::SERVICE)?;
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(9002,2,1,'Ada Manager') ON CONFLICT DO NOTHING;
             INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,5,'admin.user.delete') ON CONFLICT DO NOTHING;",
        )
        .await?;
    let origin_login = users
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let origin_browser = {
        let client = db.get().await?;
        sessions.activity(&**client, &origin_login.token).await?
    };
    let (legacy_id, _) = connect(db, &grants, &origin_browser, "Existing Belimbing app").await?;
    // Fixture for the nullable owner left by migration 017 on an older approval.
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET identity_id=NULL WHERE id=$1",
            &[&legacy_id],
        )
        .await?;
    let (xt_id, xt_tokens) = connect(db, &grants, &origin_browser, "Cross-tenant Claude").await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_connections SET permission_level='skip_review' WHERE id=$1",
            &[&xt_id],
        )
        .await?;
    let switched_login = match users
        .choose_tenant(
            db,
            &origin_login.token,
            &origin_login.csrf,
            2,
            &RequestInfo::default(),
        )
        .await?
    {
        bilibi_user::TenantEntry::Entered(login) => login,
        _ => return Err(Error::Internal.into()),
    };
    if switched_login.token == origin_login.token {
        return Err(Error::Internal.into());
    }
    let switched_browser = {
        let client = db.get().await?;
        sessions.activity(&**client, &switched_login.token).await?
    };
    if (switched_browser.tenant(), switched_browser.user()) != (2, 9002) {
        return Err(Error::Internal.into());
    }
    let previews = grants
        .connections_in_other_memberships(db, &switched_browser)
        .await?;
    if !previews
        .iter()
        .any(|row| row.id == legacy_id && row.label == "Existing Belimbing app")
        || previews.iter().any(|row| row.id == xt_id)
        || grants
            .list_connections(db, &switched_browser)
            .await?
            .iter()
            .any(|row| row.id == legacy_id)
        || grants
            .connections_in_other_memberships(db, &other)
            .await?
            .iter()
            .any(|row| row.id == legacy_id)
    {
        return Err(Error::Internal.into());
    }
    println!(
        "only the same portable staff identity sees its tenant-bound approval as read-only inventory"
    );
    let xt_in_tenant2 = grants
        .list_connections(db, &switched_browser)
        .await?
        .into_iter()
        .find(|row| row.id == xt_id)
        .ok_or(Error::Internal)?;
    if !xt_in_tenant2.enabled
        || xt_in_tenant2.permission != bilibi_tenancy::AgentPermission::Review
        || xt_in_tenant2.stored_permission != bilibi_tenancy::AgentPermission::SkipReview
        || xt_in_tenant2.working_in.is_some()
        || !xt_in_tenant2.working_available
    {
        return Err(Error::Internal.into());
    }
    let mut xt_status_page = pages
        .0
        .mount(bilibi_ui::page::PageRequest {
            db,
            operation: "ai_status",
            scope: Some(&switched_browser),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(Error::Internal)?;
    let xt_status_html = xt_status_page
        .update(bilibi_ui::page::LiveRequest {
            scope: &switched_browser,
            credential: &switched_login.token,
            input: bilibi_ui::page::LiveInput::Refresh,
            db,
        })
        .await?
        .html;
    if !xt_status_html.contains("Cross-tenant Claude")
        || !xt_status_html.contains("Ask before saving")
        || xt_status_html.contains("AI · Direct save")
    {
        return Err(Error::Internal.into());
    }
    let xt_claims = grants
        .authenticate(db, &xt_tokens.access_token, None)
        .await?;
    if xt_claims.identity != Some(1) || !grants.session_switch_on(db, &xt_claims).await? {
        return Err(Error::Internal.into());
    }
    let xt_agent_scope = grants.seal(db, &xt_claims, "xt-switched", None).await?;
    if (xt_agent_scope.tenant(), xt_agent_scope.user()) != (2, 9002)
        || xt_agent_scope.agent().map(|a| a.permission())
            != Some(bilibi_tenancy::AgentPermission::Review)
    {
        return Err(Error::Internal.into());
    }
    println!(
        "portable choose_tenant preserves enabled connection, moves working tenant, and preserves stored permission under the target cap: true"
    );

    let (t2_origin_id, t2_origin_tokens) =
        connect(db, &grants, &switched_browser, "Approved in Tenant 2").await?;
    let sso_session_id = bilibi_base::session::session_id("walkthrough-sso-2-9002");
    db.get()
        .await?
        .execute(
            "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority,authentication_tenant_id,authentication_provider_id,authentication_company_id) VALUES($1,2,9002,'sso-csrf',now()+interval '24 hours','tenant_sso',2,1,100) ON CONFLICT (id) DO NOTHING",
            &[&sso_session_id],
        )
        .await?;
    let sso_browser = {
        let client = db.get().await?;
        sessions
            .activity(&**client, "walkthrough-sso-2-9002")
            .await?
    };
    if !grants
        .connections_in_other_memberships(db, &sso_browser)
        .await?
        .is_empty()
    {
        return Err(Error::Internal.into());
    }
    if grants
        .list_connections(db, &sso_browser)
        .await?
        .iter()
        .any(|row| row.id == xt_id || row.id == t2_origin_id)
        || !matches!(
            grants.set_enabled(db, &sso_browser, xt_id, false).await,
            Err(OAuthError::Other(Error::NotFound)) | Err(OAuthError::NotFound)
        )
    {
        return Err(Error::Internal.into());
    }
    println!("tenant_sso session cannot see or control portable AI connections: true");

    let returned_token = "walkthrough-portable-return-1";
    let returned_session_id = bilibi_base::session::session_id(returned_token);
    db.get()
        .await?
        .execute(
            "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,1,'ret-csrf',now()+interval '24 hours','portable') ON CONFLICT (id) DO NOTHING",
            &[&returned_session_id],
        )
        .await?;
    users
        .retire_replaced_session(db, &switched_login.token, returned_token)
        .await?;
    let returned_claims = grants
        .authenticate(db, &t2_origin_tokens.access_token, None)
        .await?;
    if !grants.session_switch_on(db, &returned_claims).await? {
        return Err(Error::Internal.into());
    }
    let returned_scope = grants
        .seal(db, &returned_claims, "xt-returned", None)
        .await?;
    if (returned_scope.tenant(), returned_scope.user()) != (1, 1) {
        return Err(Error::Internal.into());
    }
    println!("retire_replaced_session rotates portable AI connections onto new session: true");

    users.remove_membership(db, &other, 9002).await?;
    if grants
        .authenticate(db, &t2_origin_tokens.access_token, None)
        .await
        .is_ok()
    {
        return Err(Error::Internal.into());
    }
    let still_live = grants.list_connections(db, &actor).await?;
    if !still_live
        .iter()
        .any(|row| row.id == xt_id && row.revoked_at.is_none())
        || still_live
            .iter()
            .any(|row| row.id == t2_origin_id && row.revoked_at.is_none())
    {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute("DELETE FROM sessions WHERE id=$1", &[&sso_session_id])
        .await?;
    db.get()
        .await?
        .execute("DELETE FROM users WHERE tenant_id=2 AND id=9002", &[])
        .await?;
    println!(
        "remove_membership in second tenant revokes AI connections homed there and keeps others: true"
    );

    check_deskless_contact_review(db, &services, &authentication, &grants, &registry, &plans)
        .await?;

    first_desk::check(db, &sessions, &grants, &plans, &users, (&params, &exchange)).await?;

    println!("\n== ended-connection and expired-token refusal reasons ==");
    // 1. Expired access token on a live connection returns AccessTokenExpired (not recorded as a refusal).
    let (exp_id, exp_tokens) = connect(db, &grants, &actor, "Expiry check agent").await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_tokens SET expires_at = now() - interval '1 minute' WHERE connection_id = $1 AND kind = 'access'",
            &[&exp_id],
        )
        .await?;
    match grants
        .authenticate(db, &exp_tokens.access_token, None)
        .await
    {
        Err(error) => {
            let Some((None, body)) = error.invalid_token_refusal() else {
                return Err(Error::Internal.into());
            };
            if body["reason"] != "access_token_expired" {
                return Err(Error::Internal.into());
            }
        }
        Ok(_) => return Err(Error::Internal.into()),
    }
    // Wrong resource on an expired token stays generic InvalidToken.
    if !matches!(
        grants
            .authenticate(
                db,
                &exp_tokens.access_token,
                Some("https://bilibi.localhost/mcp")
            )
            .await,
        Err(OAuthError::InvalidToken)
    ) {
        return Err(Error::Internal.into());
    }
    // 2. Owner-revoked connection returns ConnectionEnded with category revoked
    //    for an unexpired access token.
    let (rev_id, rev_tokens) = connect(db, &grants, &actor, "Revoke check agent").await?;
    grants.revoke(db, &actor, rev_id).await?;
    match grants
        .authenticate(db, &rev_tokens.access_token, None)
        .await
    {
        Err(error) => {
            let Some((Some((connection, code)), body)) = error.invalid_token_refusal() else {
                return Err(Error::Internal.into());
            };
            if connection != rev_id
                || code != "connection_ended:revoked"
                || body["end_reason"] != "revoked"
            {
                return Err(Error::Internal.into());
            }
        }
        Ok(_) => return Err(Error::Internal.into()),
    }
    // 2b. The newest access token is kept even when it had already expired
    //     before the connection ended, so an idle app still gets the reason.
    let (idle_id, idle_tokens) = connect(db, &grants, &actor, "Idle ended check agent").await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_tokens SET expires_at = now() - interval '1 minute' WHERE connection_id = $1 AND kind = 'access'",
            &[&idle_id],
        )
        .await?;
    grants.revoke(db, &actor, idle_id).await?;
    match grants
        .authenticate(db, &idle_tokens.access_token, None)
        .await
    {
        Err(error) => {
            let Some((Some((connection, code)), body)) = error.invalid_token_refusal() else {
                return Err(Error::Internal.into());
            };
            if connection != idle_id
                || code != "connection_ended:revoked"
                || body["end_reason"] != "revoked"
            {
                return Err(Error::Internal.into());
            }
        }
        Ok(_) => return Err(Error::Internal.into()),
    }
    // 3. Any number of refresh-token reuses inside the one-minute grace window
    //    succeed without revoking (three concurrent renewals of one saved
    //    grant, even 40 seconds later), and reuse after one minute revokes with
    //    refresh_token_reused.
    let (reuse_id, reuse_tokens) = connect(db, &grants, &actor, "Reuse check agent").await?;
    let reuse_rotated = grants
        .refresh(db, CLIENT_ID, &reuse_tokens.refresh_token, None)
        .await?;
    // Sequential reuses take the same row lock concurrent processes would.
    for _ in 0..3 {
        let again = grants
            .refresh(db, CLIENT_ID, &reuse_tokens.refresh_token, None)
            .await?;
        if again.refresh_token != reuse_rotated.refresh_token
            || again.access_token != reuse_rotated.access_token
        {
            return Err(Error::Internal.into());
        }
    }
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_tokens SET used_at = now() - interval '40 seconds' WHERE connection_id = $1 AND kind = 'refresh' AND used_at IS NOT NULL",
            &[&reuse_id],
        )
        .await?;
    let still_in_grace = grants
        .refresh(db, CLIENT_ID, &reuse_tokens.refresh_token, None)
        .await?;
    if still_in_grace.refresh_token != reuse_rotated.refresh_token
        || still_in_grace.access_token != reuse_rotated.access_token
    {
        return Err(Error::Internal.into());
    }
    let chains: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM core_agent_tokens WHERE connection_id=$1 AND kind='refresh'",
            &[&reuse_id],
        )
        .await?
        .get(0);
    if chains != 2 {
        return Err(Error::Internal.into());
    }
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_tokens SET used_at = now() - interval '2 minutes' WHERE connection_id = $1 AND kind = 'refresh' AND used_at IS NOT NULL",
            &[&reuse_id],
        )
        .await?;
    let _ = grants
        .refresh(db, CLIENT_ID, &reuse_tokens.refresh_token, None)
        .await;
    match grants
        .authenticate(db, &reuse_rotated.access_token, None)
        .await
    {
        Err(error) => {
            let Some((Some((connection, code)), body)) = error.invalid_token_refusal() else {
                return Err(Error::Internal.into());
            };
            if connection != reuse_id
                || code != "connection_ended:refresh_token_reused"
                || body["end_reason"] != "refresh_token_reused"
            {
                return Err(Error::Internal.into());
            }
        }
        Ok(_) => return Err(Error::Internal.into()),
    }
    // 4. Ended token at the wrong resource and unknown tokens (including valid-shape
    //    43-char base64url tokens) return generic InvalidToken without leaking a reason.
    if !matches!(
        grants
            .authenticate(
                db,
                &reuse_rotated.access_token,
                Some("https://wrong.example/mcp")
            )
            .await,
        Err(OAuthError::InvalidToken)
    ) {
        return Err(Error::Internal.into());
    }
    if !matches!(
        grants
            .authenticate(
                db,
                "unknown-token-value-that-has-enough-length-0123456789",
                None
            )
            .await,
        Err(OAuthError::InvalidToken)
    ) {
        return Err(Error::Internal.into());
    }
    if !matches!(
        grants
            .authenticate(db, "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", None)
            .await,
        Err(OAuthError::InvalidToken)
    ) {
        return Err(Error::Internal.into());
    }
    // 5. Latest refusal is recorded (deriving owner from the connection) and returned on list_connections.
    grants
        .record_refusal(db, reuse_id, "ai_switched_off")
        .await?;
    let listed = grants.list_connections(db, &actor).await?;
    let found_refusal = listed
        .iter()
        .find(|row| row.id == reuse_id)
        .and_then(|row| row.last_refusal.as_ref());
    if !matches!(found_refusal, Some(refusal) if refusal.code == "ai_switched_off" && refusal.tenant == Some(1))
    {
        return Err(Error::Internal.into());
    }
    // 6. A successful idle poll clears the connection's refusal, whichever
    //    tenant stored it.
    let (clear_id, clear_tokens) = connect(db, &grants, &actor, "Recovered check agent").await?;
    grants
        .record_refusal(db, clear_id, "ai_switched_off")
        .await?;
    let clear_claims = grants
        .authenticate(db, &clear_tokens.access_token, None)
        .await?;
    let clear_scope = grants.seal(db, &clear_claims, "xt-clear", None).await?;
    grants.clear_refusal(db, &clear_scope).await?;
    if grants
        .list_connections(db, &actor)
        .await?
        .iter()
        .find(|row| row.id == clear_id)
        .and_then(|row| row.last_refusal.as_ref())
        .is_some()
    {
        return Err(Error::Internal.into());
    }
    // 7. A tenant_unavailable refusal is cleared by the connection's next
    //    successful seal, even when the request is in another tenant.
    grants
        .record_refusal(db, clear_id, "tenant_unavailable")
        .await?;
    let _ = grants
        .seal(db, &clear_claims, "xt-clear-again", None)
        .await?;
    if grants
        .list_connections(db, &actor)
        .await?
        .iter()
        .find(|row| row.id == clear_id)
        .and_then(|row| row.last_refusal.as_ref())
        .is_some()
    {
        return Err(Error::Internal.into());
    }
    println!(
        "refusal reasons (expired, idle ended, revoked, three grace renewals then post-grace replay revocation, unknown, latest refusal by tenant, recovered refusal cleared): ok"
    );

    println!("\n== audit evidence ==");
    for row in db.get().await?
        .query(
            "SELECT event,actor_type,count(*) FROM base_audit_actions WHERE event LIKE 'agent_access.%' AND trace_id IS NOT NULL GROUP BY 1,2 ORDER BY 1,2",
            &[],
        )
        .await?
    {
        println!(
            "action {:<40} actor_type={:<6} rows={}",
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, i64>(2)
        );
    }
    for row in db.get().await?
        .query(
            "SELECT auditable_type,event,count(*) FROM base_audit_mutations WHERE auditable_type LIKE 'agent_%' GROUP BY 1,2 ORDER BY 1,2",
            &[],
        )
        .await?
    {
        println!(
            "mutation {:<26} {:<8} rows={}",
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, i64>(2)
        );
    }
    let leaked: bool = db.get().await?.query_one("SELECT coalesce(bool_or(new_values::text ~ '(device|user|token|code)_hash'), false) FROM base_audit_mutations WHERE auditable_type LIKE 'agent_%'", &[]).await?.get(0);
    println!("digest field names in audit values: {leaked}");

    println!(
        "\nwalkthrough complete; inspect core_agent_* and base_audit_* in this disposable database"
    );
    Ok(())
}
