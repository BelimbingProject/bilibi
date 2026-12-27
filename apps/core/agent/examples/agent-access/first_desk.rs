//! One's own first desk through AI Connect (`core.user.desk.set`): the same
//! rule as the browser. Every AI connection of the account keeps working, and
//! so does an approval its app has yet to redeem, when the desk also creates
//! its Person, and nobody gets a desk their permissions do not allow.

use super::{connect, sign_in_session, Checked};
use bilibi_agent::{AgentAccess, AgentClaims, AuthorizeParams, CodeExchange, OAuthError};
use bilibi_agent_api::plans::{
    CredentialHold, PlanAuthority, PlanIdentity, PlannedOperation, Plans,
};
use bilibi_database::{Db, Error};
use bilibi_session::Sessions;
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::Transaction;

const USER: i64 = 9601;
const SIGNED_OUT: i64 = 9602;

/// The connection as the host's doors prove and lock it.
struct Connection<'a> {
    grants: &'a AgentAccess,
    claims: &'a AgentClaims,
}
impl PlanAuthority for Connection<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .grants
                .prove(tx, self.claims, true, "first-desk", None)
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
    fn credential_hold(&self, _: &PlanIdentity) -> Option<CredentialHold> {
        Some(CredentialHold::Delegated {
            id: self.claims.connection,
            tenant: self.claims.tenant,
            user: self.claims.user,
        })
    }
}

async fn run(db: &Db, sql: &str) -> Checked<()> {
    db.get().await?.batch_execute(sql).await?;
    Ok(())
}

/// The account's Person and how many desks the account has.
async fn standing(db: &Db, user: i64) -> Checked<(Option<i64>, i64)> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT u.person_id,(SELECT count(*) FROM user_desks d WHERE d.tenant_id=u.tenant_id AND d.user_id=u.id) FROM users u WHERE u.id=$1",
            &[&user],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

/// A desk manager by direct grants, with no Person and no desk, who may not
/// edit accounts yet; signed in.
async fn desk_manager(db: &Db, sessions: &Sessions, user: i64, email: &str) -> Checked<Scope> {
    run(
        db,
        &format!(
            "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT {user},kind,'{email}',password_hash,1 FROM user_identities WHERE id=(SELECT identity_id FROM users WHERE id=1);
             INSERT INTO users(id,tenant_id,identity_id,name) OVERRIDING SYSTEM VALUE VALUES({user},1,{user},'First Desk {user}');
             INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) SELECT 1,{user},key,true FROM unnest(ARRAY['admin.user.view','admin.user.desk.manage','admin.company.tenant-wide.manage','admin.company.view']) AS key;"
        ),
    )
    .await?;
    sign_in_session(&**db.get().await?, 1, user).await?;
    let client = db.get().await?;
    Ok(sessions
        .check(&**client, &format!("walkthrough-1-{user}"))
        .await?)
}

/// Whether a connection still works, and the Person it is bound to.
async fn live(db: &Db, id: i64) -> Checked<(bool, Option<i64>)> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT revoked_at IS NULL,person_id FROM core_agent_connections WHERE id=$1",
            &[&id],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

pub(super) async fn check(
    db: &mut Db,
    sessions: &Sessions,
    grants: &AgentAccess,
    plans: &Plans,
    users: &bilibi_user::UserService,
    (params, exchange): (&AuthorizeParams, &CodeExchange),
) -> Checked<()> {
    println!("\n== one's own first desk through AI Connect ==");
    let actor = desk_manager(db, sessions, USER, "first-desk@example.test").await?;
    let (asking, tokens) = connect(db, grants, &actor, "First desk agent").await?;
    let (other, _) = connect(db, grants, &actor, "Other first desk agent").await?;
    let claims = grants.authenticate(db, &tokens.access_token, None).await?;
    let authority = Connection {
        grants,
        claims: &claims,
    };
    let desk = |company: i64, user: i64| PlannedOperation {
        key: "core.user.desk.set".into(),
        input: json!({"company_id": company, "user_id": user, "assigned": true}),
    };
    let seal = async |db: &mut Db| -> Checked<Scope> {
        Ok(grants.seal(db, &claims, "first-desk", None).await?)
    };

    // Another tenant's company, and a plan shared with another step.
    let scope = seal(db).await?;
    let foreign = plans
        .commit(db, &scope, &authority, &[desk(100, USER)])
        .await;
    let shared = plans
        .commit(
            db,
            &scope,
            &authority,
            &[
                desk(1, USER),
                PlannedOperation {
                    key: "core.user.desk.set".into(),
                    input: json!({"company_id": 2, "user_id": 1, "assigned": true}),
                },
            ],
        )
        .await;
    if foreign.is_ok() || shared.is_ok() || standing(db, USER).await? != (None, 0) {
        return Err(format!("foreign: {foreign:?}; shared: {shared:?}").into());
    }
    println!("Refused at another tenant's company and beside another step: {shared:?}");

    let resource = exchange.resource.as_str();
    let code = grants.authorize(db, &actor, params, resource).await?;
    let done = plans
        .commit(db, &scope, &authority, &[desk(1, USER)])
        .await?;
    let (person, desks) = standing(db, USER).await?;
    let after = seal(db).await?;
    if person.is_some()
        || desks != 1
        || after.current_company().map(|c| c.get()) != Some(1)
        || live(db, asking).await? != (true, None)
        || live(db, other).await? != (true, None)
    {
        return Err("both connections must stay with the new desk and no Person".into());
    }
    let redeemed = grants
        .exchange_code(
            db,
            &CodeExchange {
                code,
                ..exchange.clone()
            },
            resource,
        )
        .await
        .map_err(|error| format!("an approval from before the desk was lost: {error}"))?;
    let approved = grants
        .authenticate(db, &redeemed.access_token, Some(resource))
        .await?;
    if live(db, approved.connection).await? != (true, None) {
        return Err("an approval from before the desk must connect cleanly".into());
    }
    let token = grants
        .refresh(db, super::CLIENT_ID, &tokens.refresh_token, None)
        .await;
    let _ = token.map_err(|error| format!("the kept connection cannot refresh: {error}"))?;
    let named: Value = done["results"][0]["result"]["result"]["user_id"].clone();
    println!("First desk saved for user {named}; both connections and an open approval stay");

    // Deleting and re-adding the desk keeps the connection.
    run(db, &format!("DELETE FROM user_desks WHERE user_id={USER}")).await?;
    let scope = seal(db).await?;
    plans
        .commit(db, &scope, &authority, &[desk(1, USER)])
        .await?;
    if standing(db, USER).await? != (None, 1) || !live(db, asking).await?.0 {
        return Err("re-adding a first desk must keep the connection".into());
    }
    println!("First desk saved again cleanly");

    // Turning off one's own All desks ends the other connections and keeps
    // the sign-in that asked: the AI connection here, the browser after it.
    let all = |on: bool| PlannedOperation {
        key: "core.user.desk.all.set".into(),
        input: json!({"user_id": USER, "all_desks": on}),
    };
    let scope = seal(db).await?;
    plans.commit(db, &scope, &authority, &[all(true)]).await?;
    if !live(db, asking).await?.0 || !live(db, other).await?.0 {
        return Err("turning on All desks must keep every connection".into());
    }
    let scope = seal(db).await?;
    plans.commit(db, &scope, &authority, &[all(false)]).await?;
    seal(db).await?;
    if !live(db, asking).await?.0
        || live(db, other).await?.0
        || live(db, approved.connection).await?.0
    {
        return Err("only the asking connection must outlive its own All desks".into());
    }
    println!("All desks turned off by a connection: it stays, the others end");
    run(
        db,
        &format!("UPDATE users SET all_desks=true WHERE id={USER}"),
    )
    .await?;
    let browser = sessions
        .check(&**db.get().await?, &format!("walkthrough-1-{USER}"))
        .await?;
    users.set_all_desks(db, &browser, USER, false).await?;
    sessions
        .check(&**db.get().await?, &format!("walkthrough-1-{USER}"))
        .await?;
    if live(db, asking).await?.0 {
        return Err("turning off All desks in the browser must end every connection".into());
    }
    println!("All desks turned off in the browser: it stays, every connection ends");

    let actor = desk_manager(db, sessions, SIGNED_OUT, "signed-out-desk@example.test").await?;
    let (asking, tokens) = connect(db, grants, &actor, "Signed out desk agent").await?;
    let (other, _) = connect(db, grants, &actor, "Other signed out desk agent").await?;
    run(
        db,
        &format!("DELETE FROM sessions WHERE tenant_id=1 AND user_id={SIGNED_OUT};"),
    )
    .await?;
    let claims = grants.authenticate(db, &tokens.access_token, None).await?;
    let authority = Connection {
        grants,
        claims: &claims,
    };
    let scope = grants.seal(db, &claims, "first-desk", None).await?;
    plans
        .commit(db, &scope, &authority, &[desk(1, SIGNED_OUT)])
        .await?;
    let (person, desks) = standing(db, SIGNED_OUT).await?;
    if person.is_some()
        || desks != 1
        || live(db, asking).await? != (true, None)
        || live(db, other).await? != (true, None)
    {
        return Err("a first desk after sign-out must keep both connections".into());
    }
    grants
        .refresh(db, super::CLIENT_ID, &tokens.refresh_token, None)
        .await
        .map_err(|error| format!("the signed-out connection cannot refresh: {error}"))?;
    println!("First desk saved after the enabling browser session ended");
    Ok(())
}

/// The same manager works at both desks. Check the saved row independently
/// of the preview, including the card's recheck after an edit.
pub(super) async fn reviewed_company(
    db: &mut Db,
    sessions: &Sessions,
    grants: &AgentAccess,
    plans: &Plans,
    services: &bilibi_module_registry::Services,
) -> Checked<()> {
    use bilibi_agent_api::{mcp, plans::CommitReview, Registry, Reviews};
    let actor = sessions
        .check(&**db.get().await?, "walkthrough-1-6")
        .await?;
    let (_, tokens) = connect(db, grants, &actor, "Desk review").await?;
    let claims = grants.authenticate(db, &tokens.access_token, None).await?;
    let authority = Connection {
        grants,
        claims: &claims,
    };
    let registry = services.get::<Registry>("base/agent_api.registry")?;
    let step_up = services.get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    let reviews = services.get::<Reviews>("base/agent_api.reviews")?;
    let tool = async |db: &mut Db, scope: &Scope, name: &str, args: Value| -> Checked<Value> {
        let session = mcp::Session {
            scope,
            authority: &authority,
            step_up: &step_up,
            reviews: &reviews,
            chat: None,
        };
        let reply = mcp::card_call(db, &registry, plans, session, name, args).await?;
        if reply["isError"] == true {
            return Err(format!(
                "desk review {name} failed: {}",
                reply["structuredContent"]["error"]
            )
            .into());
        }
        Ok(reply["structuredContent"].clone())
    };
    for (explicit, card) in [(false, false), (true, false), (false, true)] {
        let before = grants.seal(db, &claims, "desk-review", None).await?;
        let mut input = json!({"user_id":7,"assigned":true});
        if explicit {
            input["company_id"] = json!(1);
        }
        let operations = [PlannedOperation {
            key: "core.user.desk.set".into(),
            input,
        }];
        let review = if card {
            tool(
                db,
                &before,
                "review_entries",
                json!({"key":operations[0].key,"entries":[operations[0].input]}),
            )
            .await?
        } else {
            plans.preview_for_door(db, &authority, &operations).await?
        };
        if !card && (review["valid"] != true || review["work_company_id"] != 1) {
            return Err(format!(
                "expected a valid desk review in company 1: {}",
                review["results"]
            )
            .into());
        }
        let switch = |to| {
            [PlannedOperation {
                key: "core.agent.company.switch".into(),
                input: json!({"company_id":to}),
            }]
        };
        plans.commit(db, &before, &authority, &switch(2)).await?;
        let after = grants.seal(db, &claims, "desk-review", None).await?;
        if after.current_company().map(|c| c.get()) != Some(2) {
            return Err("company switch failed".into());
        }
        let (checked, saved) = if card {
            let args = json!({"operations":operations,"review_id":review["review_id"]});
            let checked = tool(db, &after, "plan", args.clone()).await?;
            let saved = tool(db, &after, "commit", args).await?;
            (checked, saved)
        } else {
            let key = review["request_key"].as_str().ok_or("missing plan key")?;
            let checked = plans
                .recheck(db, &after, &authority, &operations, key)
                .await?;
            let saved = plans
                .commit_with_review_for_door(
                    db,
                    &after,
                    &authority,
                    &operations,
                    CommitReview::Standard,
                    key,
                )
                .await
                .map_err(|err| err.into_error())?;
            (checked, saved)
        };
        if checked["work_company_id"] != 1
            || checked["valid"] != true
            || saved["results"][0]["result"]["result"]["company_id"] != 1
        {
            return Err("expected the checked and saved desk in company 1".into());
        }
        let removed = db
            .get()
            .await?
            .execute(
                "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=7 AND company_id=1",
                &[],
            )
            .await?;
        if removed != 1 {
            return Err("missing saved desk".into());
        }
        plans.commit(db, &after, &authority, &switch(1)).await?;
    }
    println!("Desk reviews kept the chosen company for implicit, explicit and card writes");
    let switch = |to| {
        [PlannedOperation {
            key: "core.agent.company.switch".into(),
            input: json!({"company_id":to}),
        }]
    };
    let before = grants.seal(db, &claims, "desk-review", None).await?;
    plans.commit(db, &before, &authority, &switch(2)).await?;
    let provider: i64 = db
        .get()
        .await?
        .query_one("INSERT INTO user_identity_providers(tenant_id,company_id,public_id,configured_by,method,enabled) VALUES(1,2,'desk-review-sso',6,'oidc',true) RETURNING id", &[])
        .await?
        .get(0);
    db.get()
        .await?
        .execute("INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) VALUES(1,$1,2,6,'https://id.example.test','desk-review')", &[&provider])
        .await?;
    let require = async |db: &mut Db, on: bool| -> Checked<()> {
        run(
            db,
            &format!("UPDATE user_identity_providers SET enforce_sso={on} WHERE id={provider}"),
        )
        .await
    };
    let desks = async |db: &mut Db, company: i64| -> Checked<i64> {
        Ok(db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM user_desks WHERE tenant_id=1 AND user_id=7 AND company_id=$1",
                &[&company],
            )
            .await?
            .get(0))
    };
    // A desk write works at the reviewed desk, or at the company it names when
    // that desk was withheld. Whichever it is must pass sign-in at save.
    for (named, at_review, at_save) in [
        (1, true, true),
        (1, true, false),
        (1, false, true),
        (2, false, true),
    ] {
        for card in [false, true] {
            require(db, at_review).await?;
            let scope = grants.seal(db, &claims, "desk-review", None).await?;
            if scope.withheld_company().is_some() != at_review {
                return Err("unexpected sign-in standing at review".into());
            }
            let assigned = named == 1 || desks(db, named).await? == 0;
            let operations = [PlannedOperation {
                key: "core.user.desk.set".into(),
                input: json!({"company_id":named,"user_id":7,"assigned":assigned}),
            }];
            let review = if card {
                tool(
                    db,
                    &scope,
                    "review_entries",
                    json!({"key":operations[0].key,"entries":[operations[0].input]}),
                )
                .await?
            } else {
                plans.preview_for_door(db, &authority, &operations).await?
            };
            let before = desks(db, named).await?;
            require(db, at_save).await?;
            let scope = grants.seal(db, &claims, "desk-review", None).await?;
            let saved: Checked<Value> = if card {
                let args = json!({"operations":operations,"review_id":review["review_id"]});
                tool(db, &scope, "commit", args).await
            } else {
                let key = review["request_key"].as_str().ok_or("missing plan key")?;
                plans
                    .commit_with_review_for_door(
                        db,
                        &scope,
                        &authority,
                        &operations,
                        CommitReview::Standard,
                        key,
                    )
                    .await
                    .map_err(|err| err.into_error().into())
            };
            let protected = at_save && (named == 2 || !at_review);
            if saved.is_ok() == protected || (desks(db, named).await? == before) != protected {
                return Err(format!(
                    "company {named}, sign-in {at_review} then {at_save}, card {card}: {saved:?}"
                )
                .into());
            }
            if named == 1 {
                run(
                    db,
                    "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=7 AND company_id=1",
                )
                .await?;
            }
        }
    }
    run(
        db,
        &format!("DELETE FROM user_external_identities WHERE provider_id={provider}; DELETE FROM user_identity_providers WHERE id={provider}"),
    )
    .await?;
    println!(
        "Reviews saved where the workplace admits the sign-in, and refused where it requires another"
    );
    Ok(())
}
