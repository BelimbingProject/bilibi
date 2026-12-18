//! Walkthrough of #1514 Change 3 (sign-in and token doors):
//!
//! 1. Proved-account `user.sign_in.refused` rows for `company_archived`,
//!    `workspace_unavailable`, `company_sign_in_required` (pre-tx and in-tx),
//!    `credential_changed`, and `locked`.
//! 2. Staff and portal sign-out CSRF mismatch (`session.sign_out` refused)
//!    without storing any CSRF value.
//! 3. SCIM refusals (`user.scim.refused`) with class and located provider ID
//!    (`unauthorized`, `missing`, `filter`, `invalid`) and zero bearer values.
//! 4. Visitor session renewal (`visitor.session.renewed`) while invalid visitor
//!    token checks write zero audit rows.
//! 5. Unauthenticated / anonymous minute-counted guest aggregates (never one
//!    row per hit) for unknown address, oversized password, rejected pending
//!    tokens (`pending_rejected` — while expired commits `user.sign_in.expired`),
//!    throttled `admit_person` (`sign-in`, `recovery`, `sso_start`,
//!    `sso_callback`), and host SCIM 429/415/413/400 refusals.
//! 6. `list_actions` `result = "failure"` filter includes the new refusals.
//!
//! Environment: `BILIBI_DISPOSABLE_DOOR_AUDIT=yes`, `DATABASE_URL`, and
//! `BILIBI_SETTINGS_KEY` (64 hex chars for sealing SCIM credentials).
use bilibi_base::{
    audit::{list_actions, ActionQuery},
    settings::Settings,
    visitor::Visitors,
};
use bilibi_database::Error;
use bilibi_user::{CredentialError, IdentityConfiguration, ScimRequest, UserService};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncReadExt, io::AsyncWriteExt, net::TcpStream};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const SECRET_PASSWORD: &str = "walkthrough-secret-password-do-not-audit";
const SECRET_BEARER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WRONG_BEARER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SECRET_CSRF: &str = "forged-csrf-token-must-never-appear-in-audit";
const SECRET_EMAIL: &str = "stranger-must-not-appear@example.test";
const SECRET_PENDING: &str = "0123456789abcdef0123456789abcdef";

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_DISPOSABLE_DOOR_AUDIT").as_deref() != Ok("yes") {
        return Err(
            "Set BILIBI_DISPOSABLE_DOOR_AUDIT=yes on a disposable migrated database.".into(),
        );
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?.to_string();
    let origin = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &origin)?;
    let users = app.services.get::<UserService>("core/user.accounts")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let visitors = app
        .services
        .get::<Visitors>(bilibi_base::visitor::SERVICE)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let serve_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(serve_app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let check = bilibi_walkthrough_fixture::checking().await?;
    let mut run = Run { failures: 0 };

    // 1. Proved-account sign-in refusals (`user.sign_in.refused`).
    println!("== proved-account sign-in refusals");
    let pw = bilibi_walkthrough_fixture::PASSWORD;
    // 1a. Account already locked (`identity.rs`).
    let locked_from = max_audit_id(&check).await?;
    check
        .execute(
            "INSERT INTO user_credential_attempts(identity_id,kind,failures,locks,locked_until) \
             SELECT identity_id,'sign_in',0,1,now()+interval '5 minutes' FROM users WHERE tenant_id=1 AND id=3 \
             ON CONFLICT (identity_id,kind) DO UPDATE SET locked_until=EXCLUDED.locked_until",
            &[],
        )
        .await?;
    let res = users.login(db, "staff@example.test", pw).await;
    let mut locked_recorded = false;
    for _ in 0..40 {
        if has_action(
            &check,
            ActionCheck {
                after: locked_from,
                tenant: Some(1),
                actor_type: "user",
                actor_id: 3,
                event: "user.sign_in.refused",
                key: "reason",
                value: "locked",
            },
        )
        .await?
        {
            locked_recorded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    run.expect(
        "locked account returns Rejected and records user.sign_in.refused (locked) asynchronously",
        matches!(res, Err(CredentialError::Rejected)) && locked_recorded,
        format!("{:?}", res.as_ref().err()),
    );
    check
        .execute(
            "DELETE FROM user_credential_attempts WHERE identity_id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3)",
            &[],
        )
        .await?;

    // 1b. Company archived (`identity.rs`): customer account whose company is archived.
    let arch_from = max_audit_id(&check).await?;
    let manager_login = users.login(db, "manager@example.test", pw).await?;
    let manager_scope = app.security.guard(db, &manager_login.token).await?;
    let aff_row = check
        .query_one(
            "SELECT person_id,id FROM person_affiliations WHERE tenant_id=1 AND organisation_id=2 LIMIT 1",
            &[],
        )
        .await?;
    let cust_person = bilibi_base::party_ids::PersonId::new(aff_row.get(0))?;
    let cust_aff = bilibi_base::party_ids::AffiliationId::new(aff_row.get(1))?;
    let cust_user = {
        let boundary = app
            .services
            .get::<bilibi_database::MutationBoundary>("base/database.mutations")?;
        let mut client = bilibi_walkthrough_fixture::checking().await?;
        let mut tx = boundary
            .begin(
                &mut client,
                manager_scope.mutation_context("door_audit.customer.create"),
            )
            .await?;
        let id = users
            .create_customer_in(
                &mut tx,
                &bilibi_user::NewCustomer {
                    name: "Archived Buyer",
                    email: "buyer@example.test",
                    password: pw,
                    person: cust_person,
                    affiliation: Some(cust_aff),
                },
            )
            .await?;
        tx.commit().await?;
        id
    };
    check
        .execute(
            "UPDATE companies SET status='archived' WHERE tenant_id=1 AND id=2",
            &[],
        )
        .await?;
    let res = users.portal_login(db, 1, "buyer@example.test", pw).await;
    run.expect(
        "archived company returns CompanyArchived and records user.sign_in.refused (company_archived)",
        matches!(res, Err(CredentialError::CompanyArchived))
            && has_action(
                &check,
                ActionCheck {
                    after: arch_from,
                    tenant: Some(1),
                    actor_type: "user",
                    actor_id: cust_user,
                    event: "user.sign_in.refused",
                    key: "reason",
                    value: "company_archived",
                },
            )
            .await?,
        format!("{:?}", res.as_ref().err()),
    );
    check
        .execute(
            "UPDATE companies SET status='active' WHERE tenant_id=1 AND id=2",
            &[],
        )
        .await?;
    let portal_signout_from = max_audit_id(&check).await?;
    let cust_login = users.portal_login(db, 1, "buyer@example.test", pw).await?;
    let portal_res = users
        .portal_logout(db, &cust_login.token, SECRET_CSRF)
        .await;
    run.expect(
        "portal_logout CSRF mismatch returns Forbidden and records session.sign_out refused",
        matches!(portal_res, Err(Error::Forbidden))
            && has_action(
                &check,
                ActionCheck {
                    after: portal_signout_from,
                    tenant: Some(1),
                    actor_type: "user",
                    actor_id: cust_user,
                    event: "session.sign_out",
                    key: "reason",
                    value: "csrf_mismatch",
                },
            )
            .await?,
        format!("{portal_res:?}"),
    );

    // 1c. Workspace unavailable (`identity.rs`): SCIM-deactivated standing.
    let unavail_from = max_audit_id(&check).await?;
    let admin_login = users.login(db, "ai@agent.my", pw).await?;
    let admin_scope = app.security.guard(db, &admin_login.token).await?;
    let (provider_id, public_id) = users
        .save_identity_configuration(
            db,
            &admin_scope,
            1,
            None,
            IdentityConfiguration {
                label: "Door audit IdP".into(),
                protocol: json!({"issuer":"https://idp.example.test","client_id":"bilibi"}),
                groups_claim: "groups".into(),
                ..Default::default()
            },
            None,
        )
        .await?;
    check
        .execute(
            "INSERT INTO user_scim_users(tenant_id,provider_id,resource_id,user_id,person_id,affiliation_id,active,document) \
             VALUES(1,$1,'scim-frozen-1',7,(SELECT person_id FROM users WHERE tenant_id=1 AND id=7),(SELECT id FROM person_affiliations WHERE tenant_id=1 AND person_id=(SELECT person_id FROM users WHERE tenant_id=1 AND id=7) LIMIT 1),false,'{}'::jsonb)",
            &[&provider_id],
        )
        .await?;
    let res = users.login(db, "contractor@example.test", pw).await;
    run.expect(
        "frozen standing returns WorkspaceUnavailable and records user.sign_in.refused (workspace_unavailable)",
        matches!(res, Err(CredentialError::WorkspaceUnavailable))
            && has_action(
                &check,
                ActionCheck {
                    after: unavail_from,
                    tenant: Some(1),
                    actor_type: "user",
                    actor_id: 7,
                    event: "user.sign_in.refused",
                    key: "reason",
                    value: "workspace_unavailable",
                },
            )
            .await?,
        format!("{:?}", res.as_ref().err()),
    );
    check
        .execute(
            "DELETE FROM user_scim_users WHERE tenant_id=1 AND resource_id='scim-frozen-1'",
            &[],
        )
        .await?;

    // 1d. Company requires SSO (pre-tx in `identity.rs`).
    check
        .execute(
            "INSERT INTO user_desks(tenant_id,person_id,company_id) \
             SELECT 1,person_id,1 FROM users WHERE tenant_id=1 AND id=7 ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    check
        .execute(
            "UPDATE users SET last_desk_id=1 WHERE tenant_id=1 AND id=7",
            &[],
        )
        .await?;
    check
        .execute(
            "INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) \
             VALUES(1,$1,1,7,'https://idp.example.test','sub-contractor-7')",
            &[&provider_id],
        )
        .await?;
    let sso_from = max_audit_id(&check).await?;
    check
        .execute(
            "UPDATE user_identity_providers SET enabled=true,enforce_sso=true WHERE tenant_id=1 AND id=$1",
            &[&provider_id],
        )
        .await?;
    let res = users.login(db, "contractor@example.test", pw).await;
    run.expect(
        "required SSO returns CompanySignInRequired and records user.sign_in.refused (company_sign_in_required)",
        matches!(res, Err(CredentialError::CompanySignInRequired))
            && has_action(
                &check,
                ActionCheck {
                    after: sso_from,
                    tenant: Some(1),
                    actor_type: "user",
                    actor_id: 7,
                    event: "user.sign_in.refused",
                    key: "reason",
                    value: "company_sign_in_required",
                },
            )
            .await?,
        format!("{:?}", res.as_ref().err()),
    );
    check
        .execute(
            "UPDATE user_identity_providers SET enabled=false,enforce_sso=false WHERE tenant_id=1 AND id=$1",
            &[&provider_id],
        )
        .await?;

    // 1e. Password changed between check and admit (`sign_in.rs` FOR SHARE race).
    let changed_from = max_audit_id(&check).await?;
    let new_hash = bilibi_user::hash_password(SECRET_PASSWORD)?;
    let (res, race_ok) = {
        let mut lock_client = bilibi_walkthrough_fixture::checking().await?;
        let tx = lock_client.transaction().await?;
        tx.execute(
            "SELECT 1 FROM user_identities WHERE id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3) FOR UPDATE",
            &[],
        )
        .await?;
        let users_clone = users.clone();
        let pool_clone = pool.clone();
        let login_task = tokio::spawn(async move {
            let mut db = pool_clone.open();
            users_clone.login(&mut db, "staff@example.test", pw).await
        });
        // Give password_identity time to pass Argon2 and wait on FOR SHARE OF i.
        tokio::time::sleep(Duration::from_millis(600)).await;
        tx.execute(
            "UPDATE user_identities SET password_hash=$1 WHERE id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3)",
            &[&new_hash],
        )
        .await?;
        tx.commit().await?;
        let res = login_task.await?;
        (res, true)
    };
    run.expect(
        "password changed during admit records user.sign_in.refused (credential_changed)",
        race_ok
            && matches!(res, Err(CredentialError::Rejected))
            && has_action(
                &check,
                ActionCheck {
                    after: changed_from,
                    tenant: Some(1),
                    actor_type: "user",
                    actor_id: 3,
                    event: "user.sign_in.refused",
                    key: "reason",
                    value: "credential_changed",
                },
            )
            .await?,
        format!("{:?}", res.as_ref().err()),
    );
    // Restore staff password.
    let orig_hash = bilibi_user::hash_password(pw)?;
    check
        .execute(
            "UPDATE user_identities SET password_hash=$1 WHERE id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3)",
            &[&orig_hash],
        )
        .await?;

    // 1f. Company requires SSO turned on between check and admit (`sign_in.rs` in-tx).
    let in_tx_sso_from = max_audit_id(&check).await?;
    let res = {
        let mut lock_client = bilibi_walkthrough_fixture::checking().await?;
        let tx = lock_client.transaction().await?;
        tx.execute(
            "SELECT 1 FROM user_identities WHERE id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=7) FOR UPDATE",
            &[],
        )
        .await?;
        let users_clone = users.clone();
        let pool_clone = pool.clone();
        let login_task = tokio::spawn(async move {
            let mut db = pool_clone.open();
            users_clone
                .login(&mut db, "contractor@example.test", pw)
                .await
        });
        tokio::time::sleep(Duration::from_millis(600)).await;
        tx.execute(
            "UPDATE user_identity_providers SET enabled=true,enforce_sso=true WHERE tenant_id=1 AND id=$1",
            &[&provider_id],
        )
        .await?;
        tx.commit().await?;
        login_task.await?
    };
    run.expect(
        "in-tx SSO policy enforcement rolls back and records user.sign_in.refused (company_sign_in_required)",
        matches!(res, Err(CredentialError::CompanySignInRequired))
            && has_action(
                &check,
                ActionCheck {
                    after: in_tx_sso_from,
                    tenant: Some(1),
                    actor_type: "user",
                    actor_id: 7,
                    event: "user.sign_in.refused",
                    key: "reason",
                    value: "company_sign_in_required",
                },
            )
            .await?,
        format!("{:?}", res.as_ref().err()),
    );
    check
        .execute(
            "UPDATE user_identity_providers SET enabled=false,enforce_sso=false WHERE tenant_id=1 AND id=$1",
            &[&provider_id],
        )
        .await?;

    // 2. Staff sign-out CSRF mismatch (`session.sign_out` refused).
    println!("== sign-out CSRF mismatch");
    let signout_from = max_audit_id(&check).await?;
    let staff_login = users.login(db, "staff@example.test", pw).await?;
    let cookie = format!("__Host-bilibi_session={}", staff_login.token);
    let reply = post_with_cookie(
        &addr,
        &origin,
        "/logout",
        "198.51.100.10",
        &cookie,
        &format!("csrf={SECRET_CSRF}"),
    )
    .await;
    run.expect(
        "HTTP POST /logout CSRF mismatch returns 403 and records session.sign_out refused",
        reply.status == 403
            && has_action(
                &check,
                ActionCheck {
                    after: signout_from,
                    tenant: Some(1),
                    actor_type: "user",
                    actor_id: 3,
                    event: "session.sign_out",
                    key: "reason",
                    value: "csrf_mismatch",
                },
            )
            .await?,
        format!("status={}", reply.status),
    );
    let direct_logout_from = max_audit_id(&check).await?;
    let direct_res = users.logout(db, &staff_login.token, SECRET_CSRF).await;
    run.expect(
        "direct UserService::logout CSRF mismatch returns Forbidden and records session.sign_out refused",
        matches!(direct_res, Err(Error::Forbidden))
            && has_action(
                &check,
                ActionCheck {
                    after: direct_logout_from,
                    tenant: Some(1),
                    actor_type: "user",
                    actor_id: 3,
                    event: "session.sign_out",
                    key: "reason",
                    value: "csrf_mismatch",
                },
            )
            .await?,
        format!("{direct_res:?}"),
    );

    // 3. SCIM refusals (`user.scim.refused`).
    println!("== SCIM refusals");
    let sealed = settings.seal_owned(
        "core/user.scim.token",
        1,
        provider_id,
        &json!({"token": SECRET_BEARER}),
    )?;
    check
        .execute(
            "UPDATE user_identity_providers SET sealed_scim_token=$3 WHERE tenant_id=$1 AND id=$2",
            &[&1_i64, &provider_id, &sealed],
        )
        .await?;
    let empty_q = HashMap::new();
    // 3a. Known connection, wrong bearer.
    let scim_wrong_from = max_audit_id(&check).await?;
    let r = users
        .scim_request(
            db,
            ScimRequest {
                connection: &public_id,
                bearer: WRONG_BEARER,
                method: "GET",
                resource: "Users",
                id: None,
                query: &empty_q,
                body: Value::Null,
            },
        )
        .await;
    run.expect(
        "SCIM wrong bearer on known connection records user.scim.refused (unauthorized, with provider)",
        r.is_err()
            && has_scim_refusal(
                &check,
                scim_wrong_from,
                Some(1),
                "unauthorized",
                Some(provider_id),
            )
            .await?,
        format!("status={:?}", r.err().map(|e| e.status)),
    );
    // 3d. Proved provider: missing (404), invalidFilter (400), invalid POST (400).
    let scim_miss_from = max_audit_id(&check).await?;
    let r = users
        .scim_request(
            db,
            ScimRequest {
                connection: &public_id,
                bearer: SECRET_BEARER,
                method: "GET",
                resource: "Users",
                id: Some("does-not-exist"),
                query: &empty_q,
                body: Value::Null,
            },
        )
        .await;
    run.expect(
        "SCIM missing resource records user.scim.refused (missing, with provider)",
        r.is_err()
            && has_scim_refusal(
                &check,
                scim_miss_from,
                Some(1),
                "missing",
                Some(provider_id),
            )
            .await?,
        format!("status={:?}", r.err().map(|e| e.status)),
    );
    let scim_filter_from = max_audit_id(&check).await?;
    let bad_filter = HashMap::from([("filter".into(), "not a valid filter".into())]);
    let r = users
        .scim_request(
            db,
            ScimRequest {
                connection: &public_id,
                bearer: SECRET_BEARER,
                method: "GET",
                resource: "Users",
                id: None,
                query: &bad_filter,
                body: Value::Null,
            },
        )
        .await;
    run.expect(
        "SCIM bad filter records user.scim.refused (filter, with provider)",
        r.is_err()
            && has_scim_refusal(
                &check,
                scim_filter_from,
                Some(1),
                "filter",
                Some(provider_id),
            )
            .await?,
        format!("status={:?}", r.err().map(|e| e.status)),
    );
    let scim_invalid_from = max_audit_id(&check).await?;
    let r = users
        .scim_request(
            db,
            ScimRequest {
                connection: &public_id,
                bearer: SECRET_BEARER,
                method: "POST",
                resource: "Users",
                id: None,
                query: &empty_q,
                body: json!({"not": "a user"}),
            },
        )
        .await;
    run.expect(
        "SCIM invalid body records user.scim.refused (invalid, with provider)",
        r.is_err()
            && has_scim_refusal(
                &check,
                scim_invalid_from,
                Some(1),
                "invalid",
                Some(provider_id),
            )
            .await?,
        format!("status={:?}", r.err().map(|e| e.status)),
    );

    // 4. Visitor session renewed + invalid visitor token check writes nothing.
    println!("== visitor session renewal and check refusal");
    let visitor_from = max_audit_id(&check).await?;
    let site =
        bilibi_base::visitor::Site::new(1, "front-desk", vec!["https://site.example.test".into()])?;
    let admission = site.admit(Some("https://site.example.test"))?;
    let opened = {
        let client = db.get().await?;
        visitors
            .open(&**client, &admission, "chat", "visitor-subject-1")
            .await?
    };
    let vscope = {
        let client = db.get().await?;
        visitors
            .check(&**client, &opened.token, Some("https://site.example.test"))
            .await?
    };
    let _renewed = {
        let client = db.get().await?;
        visitors.renew(&**client, &vscope).await?
    };
    let renewed_count: i64 = check
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE id>$1 AND tenant_id=1 AND actor_type='guest' AND event='visitor.session.renewed' AND payload->>'session'=$2 AND payload->>'channel'='chat' AND payload->>'site'='front-desk'",
            &[&visitor_from, &opened.session],
        )
        .await?
        .get(0);
    let before_bad_check = max_audit_id(&check).await?;
    let bad_token = {
        let client = db.get().await?;
        visitors
            .check(
                &**client,
                "vst_invalid_token",
                Some("https://site.example.test"),
            )
            .await
    };
    let bad_origin = {
        let client = db.get().await?;
        visitors
            .check(&**client, &opened.token, Some("https://evil.example.test"))
            .await
    };
    let after_bad_check = max_audit_id(&check).await?;
    run.expect(
        "visitor.session.renewed is audited and refused visitor.check writes zero rows",
        renewed_count == 1
            && matches!(bad_token, Err(Error::Invalid | Error::Unauthorized))
            && matches!(bad_origin, Err(Error::Forbidden))
            && after_bad_check == before_bad_check,
        format!(
            "renewed={renewed_count}, bad_check_delta={}",
            after_bad_check - before_bad_check
        ),
    );

    // 5. Minute-counted guest aggregates (never one row per hit).
    println!("== unauthenticated / throttled minute-counted guest aggregates");
    // Set small per-sender limits so throttling triggers in a few requests.
    check
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
             VALUES ('user.sign_in.per_sender_per_minute',0,'global',0,'2',false), \
                    ('user.recovery.per_sender_per_minute',0,'global',0,'2',false), \
                    ('agent_access.oauth_requests_per_minute',0,'global',0,'6',false) \
             ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
            &[],
        )
        .await?;
    aligned().await;
    db.release();
    let agg_from = max_audit_id(&check).await?;

    // 5a. Unknown address (3) + oversized password (2) directly.
    for _ in 0..3 {
        let _ = users.login(db, SECRET_EMAIL, "wrong-password").await;
    }
    let long_pw = "x".repeat(bilibi_user::password::MAX_LENGTH + 1);
    for _ in 0..2 {
        let _ = users.login(db, "staff@example.test", &long_pw).await;
    }

    // 5b. Pending sign-in rejected (wrong length ×2, unknown 32-char ×2, password replaced ×1)
    //     + expired pending sign-in (commits user.sign_in.expired, NOT pending_rejected).
    for _ in 0..2 {
        let _ = users.pending_sign_in(db, "too-short").await;
    }
    for _ in 0..2 {
        let _ = users.pending_sign_in(db, SECRET_PENDING).await;
    }
    // Create one real pending row with mismatched credential_hash (simulating password replaced),
    // one external pending row whose external session is no longer live, and one expired pending row.
    let replaced_token = "11111111111111111111111111111111";
    let dead_ext_token = "33333333333333333333333333333333";
    let expired_token = "22222222222222222222222222222222";
    let replaced_hash = sha2_bytes(replaced_token);
    let dead_ext_hash = sha2_bytes(dead_ext_token);
    let expired_hash = sha2_bytes(expired_token);
    let wrong_cred_hash = sha2_bytes("old-password-hash");
    let contractor_pw_hash: String = check
        .query_one(
            "SELECT i.password_hash FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=1 AND u.id=7",
            &[],
        )
        .await?
        .get(0);
    let contractor_cred_hash = sha2_bytes(&contractor_pw_hash);
    check
        .execute(
            "INSERT INTO user_sign_ins(tenant_id,user_id,identity_id,token_hash,csrf,credential_hash,state,expires_at,audience,authentication_authority,authentication_tenant_id,authentication_provider_id,authentication_company_id,identity_provider_id,external_session_id) \
             VALUES (1,3,(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3),$1,'csrf1',$2,'pending',now()+interval '5 minutes','staff','portable',NULL,NULL,NULL,NULL,NULL), \
                    (1,7,(SELECT identity_id FROM users WHERE tenant_id=1 AND id=7),$3,'csrf3',$4,'pending',now()+interval '5 minutes','staff','tenant_sso',1,$5,1,$5,999999), \
                    (1,3,(SELECT identity_id FROM users WHERE tenant_id=1 AND id=3),$6,'csrf2',$2,'pending',now()-interval '1 minute','staff','portable',NULL,NULL,NULL,NULL,NULL)",
            &[
                &replaced_hash,
                &wrong_cred_hash,
                &dead_ext_hash,
                &contractor_cred_hash,
                &provider_id,
                &expired_hash,
            ],
        )
        .await?;
    let replaced_res = users.pending_sign_in(db, replaced_token).await;
    let dead_ext_res = users.pending_sign_in(db, dead_ext_token).await;
    let expired_res = users.pending_sign_in(db, expired_token).await;
    let expired_committed: i64 = check
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE id>$1 AND tenant_id=1 AND event='user.sign_in.expired'",
            &[&agg_from],
        )
        .await?
        .get(0);
    run.expect(
        "expired pending sign-in commits user.sign_in.expired; password-replaced and ended external session return Unauthorized",
        matches!(replaced_res, Err(Error::Unauthorized))
            && matches!(dead_ext_res, Err(Error::Unauthorized))
            && matches!(expired_res, Err(Error::Unauthorized))
            && expired_committed == 1,
        format!("expired_committed={expired_committed}"),
    );

    // 5c. HTTP throttled sign-in (2 allowed -> unknown_address +2, then 2 throttled)
    //     and throttled recovery (2 allowed, then 2 throttled).
    for _ in 0..4 {
        let _ = post_form(
            &addr,
            &origin,
            "/login",
            "198.51.100.20",
            &format!("login%5Bemail%5D={SECRET_EMAIL}&login%5Bpassword%5D=bad"),
        )
        .await;
    }
    for _ in 0..4 {
        let _ = post_form(
            &addr,
            &origin,
            "/forgot-password",
            "198.51.100.21",
            &format!("forgot%5Bemail%5D={SECRET_EMAIL}"),
        )
        .await;
    }

    // 5d. Unlocated SCIM requests (bad length + unknown connection) and host SCIM
    //     unauthenticated refusals: 415 ×2, 400 ×2, 413 ×1, 400 ×1, 429 ×2 (limit 6/min).
    let bad_len = users
        .scim_request(
            db,
            ScimRequest {
                connection: "short",
                bearer: "short",
                method: "GET",
                resource: "Users",
                id: None,
                query: &empty_q,
                body: Value::Null,
            },
        )
        .await;
    let unknown_conn = users
        .scim_request(
            db,
            ScimRequest {
                connection: "ffffffffffffffffffffffffffffffff",
                bearer: WRONG_BEARER,
                method: "GET",
                resource: "Users",
                id: None,
                query: &empty_q,
                body: Value::Null,
            },
        )
        .await;
    run.expect(
        "unlocated SCIM requests return 401 and fold into the per-minute guest aggregate",
        bad_len.as_ref().err().map(|e| e.status) == Some(401)
            && unknown_conn.as_ref().err().map(|e| e.status) == Some(401),
        format!(
            "bad_len={:?}, unknown_conn={:?}",
            bad_len.err().map(|e| e.status),
            unknown_conn.err().map(|e| e.status)
        ),
    );
    let scim_path = format!("/scim/v2/{public_id}/Users");
    let mut host_statuses = Vec::new();
    for _ in 0..2 {
        host_statuses.push(
            raw_post(&addr, &scim_path, "198.51.100.30", "text/plain", b"{}")
                .await
                .status,
        );
    }
    for _ in 0..2 {
        host_statuses.push(
            raw_post(
                &addr,
                &scim_path,
                "198.51.100.30",
                "application/scim+json",
                b"{invalid json",
            )
            .await
            .status,
        );
    }
    let big_body = vec![b'a'; (2 * 1024 * 1024) + 16];
    host_statuses.push(
        raw_post(
            &addr,
            &scim_path,
            "198.51.100.30",
            "application/scim+json",
            &big_body,
        )
        .await
        .status,
    );
    // 6th allowed request (bad json -> 400), then 7th and 8th hit 429.
    for _ in 0..3 {
        host_statuses.push(
            raw_post(
                &addr,
                &scim_path,
                "198.51.100.30",
                "application/scim+json",
                b"{bad",
            )
            .await
            .status,
        );
    }
    run.expect(
        "SCIM host returned 415, 400, 413 and 429 before touching Core User",
        host_statuses == vec![415, 415, 400, 400, 413, 400, 429, 429],
        format!("{host_statuses:?}"),
    );

    // Before the minute closes, zero unauthenticated aggregate or tenantless SCIM rows should exist.
    let immediate_unauth: i64 = check
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE id>$1 AND tenant_id IS NULL AND event IN ('user.sign_in.refused','user.scim.refused')",
            &[&agg_from],
        )
        .await?
        .get(0);
    run.expect(
        "unauthenticated bursts write zero rows before the minute window closes",
        immediate_unauth == 0,
        format!("immediate_unauth={immediate_unauth}"),
    );

    println!("== waiting for minute boundary to flush guest aggregates");
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    tokio::time::sleep(Duration::from_secs(60 - now % 60 + 3)).await;

    let rows = check
        .query(
            "SELECT event,payload FROM base_audit_actions WHERE id>$1 AND actor_type='guest' AND tenant_id IS NULL AND event IN ('user.sign_in.refused','user.scim.refused')",
            &[&agg_from],
        )
        .await?;
    let mut sign_in_counts: BTreeMap<(String, String), i64> = BTreeMap::new();
    let mut scim_counts: BTreeMap<(i64, String), i64> = BTreeMap::new();
    for row in &rows {
        let event: String = row.get(0);
        let payload: Value = row.get(1);
        let count = payload["count"].as_i64().unwrap_or(0);
        if event == "user.sign_in.refused" {
            let k = (
                payload["kind"].as_str().unwrap_or("").to_owned(),
                payload["reason"].as_str().unwrap_or("").to_owned(),
            );
            *sign_in_counts.entry(k).or_default() += count;
        } else if event == "user.scim.refused" {
            let k = (
                payload["status"].as_i64().unwrap_or(0),
                payload["reason"].as_str().unwrap_or("").to_owned(),
            );
            *scim_counts.entry(k).or_default() += count;
        }
    }
    let expected_sign_in = BTreeMap::from([
        (("sign-in".into(), "unknown_address".into()), 5_i64), // 3 direct + 2 HTTP before throttle
        (("sign-in".into(), "password_too_long".into()), 2_i64),
        (("sign-in".into(), "pending_rejected".into()), 6_i64), // 2 short + 2 unknown + 1 replaced + 1 dead external session
        (("sign-in".into(), "throttled".into()), 2_i64),
        (("recovery".into(), "throttled".into()), 2_i64),
    ]);
    let expected_scim = BTreeMap::from([
        ((400_i64, "invalid_json".into()), 3_i64),
        ((401_i64, "unauthorized".into()), 2_i64),
        ((413_i64, "body_too_large".into()), 1_i64),
        ((415_i64, "unsupported_media_type".into()), 2_i64),
        ((429_i64, "throttled".into()), 2_i64),
    ]);
    run.expect(
        "sign-in guest aggregates match exact burst counts",
        sign_in_counts == expected_sign_in,
        format!("got={sign_in_counts:?}, expected={expected_sign_in:?}"),
    );
    run.expect(
        "SCIM host guest aggregates match exact burst counts",
        scim_counts == expected_scim,
        format!("got={scim_counts:?}, expected={expected_scim:?}"),
    );

    // Zero secrets anywhere in audit payloads.
    for (label, secret) in [
        ("password", SECRET_PASSWORD),
        ("real SCIM bearer", SECRET_BEARER),
        ("wrong SCIM bearer", WRONG_BEARER),
        ("forged CSRF", SECRET_CSRF),
        ("real CSRF", staff_login.csrf.as_str()),
        ("unknown email", SECRET_EMAIL),
        ("pending token", SECRET_PENDING),
        ("replaced pending token", replaced_token),
        ("visitor token", opened.token.as_str()),
    ] {
        let leaked: i64 = check
            .query_one(
                "SELECT count(*) FROM base_audit_actions WHERE payload::text LIKE $1",
                &[&format!("%{secret}%")],
            )
            .await?
            .get(0);
        run.expect(
            &format!("no {label} appears in base_audit_actions"),
            leaked == 0,
            format!("leaked={leaked}"),
        );
    }

    // 6. Audit `failure` filter includes the new tenant refusals.
    let query = ActionQuery {
        result: "failure".into(),
        page_size: 100,
        ..ActionQuery::default()
    };
    let client = db.get_mut().await?;
    let page = list_actions(&mut *client, &admin_scope, &query).await?;
    let events: Vec<&str> = page.entries.iter().map(|e| e.event.as_str()).collect();
    run.expect(
        "Audit Actions failure filter includes user.sign_in.refused, session.sign_out (refused) and user.scim.refused",
        events.contains(&"user.sign_in.refused")
            && events.contains(&"session.sign_out")
            && events.contains(&"user.scim.refused"),
        format!("matched {} entries", events.len()),
    );

    if run.failures > 0 {
        return Err(format!("{} check(s) failed", run.failures).into());
    }
    println!("all checks passed");
    Ok(())
}

fn sha2_bytes(input: &str) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    Sha256::digest(input.as_bytes()).to_vec()
}

async fn max_audit_id(
    client: &tokio_postgres::Client,
) -> std::result::Result<i64, tokio_postgres::Error> {
    Ok(client
        .query_one("SELECT coalesce(max(id),0) FROM base_audit_actions", &[])
        .await?
        .get(0))
}

struct ActionCheck<'a> {
    after: i64,
    tenant: Option<i64>,
    actor_type: &'a str,
    actor_id: i64,
    event: &'a str,
    key: &'a str,
    value: &'a str,
}

async fn has_action(
    client: &tokio_postgres::Client,
    want: ActionCheck<'_>,
) -> std::result::Result<bool, tokio_postgres::Error> {
    let found: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE id>$1 AND tenant_id IS NOT DISTINCT FROM $2 AND actor_type=$3 AND actor_id=$4 AND event=$5 AND payload->>$6=$7",
            &[
                &want.after,
                &want.tenant,
                &want.actor_type,
                &want.actor_id,
                &want.event,
                &want.key,
                &want.value,
            ],
        )
        .await?
        .get(0);
    Ok(found >= 1)
}

async fn has_scim_refusal(
    client: &tokio_postgres::Client,
    after: i64,
    tenant: Option<i64>,
    class: &str,
    provider: Option<i64>,
) -> std::result::Result<bool, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT payload FROM base_audit_actions WHERE id>$1 AND tenant_id IS NOT DISTINCT FROM $2 AND actor_type='system' AND event='user.scim.refused' AND payload->>'class'=$3",
            &[&after, &tenant, &class],
        )
        .await?;
    Ok(rows.iter().any(|row| {
        let payload: Value = row.get(0);
        payload.get("provider").and_then(Value::as_i64) == provider
    }))
}

async fn aligned() {
    let second = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() % 60);
    if second > 40 {
        tokio::time::sleep(Duration::from_secs(61 - second)).await;
    }
}

struct Reply {
    status: u16,
}

async fn post_form(addr: &str, origin: &str, path: &str, sender: &str, form: &str) -> Reply {
    send_http(
        addr,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nConnection: close\r\nX-Forwarded-For: {sender}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n",
            form.len()
        ),
        form.as_bytes(),
    )
    .await
}

async fn post_with_cookie(
    addr: &str,
    origin: &str,
    path: &str,
    sender: &str,
    cookie: &str,
    form: &str,
) -> Reply {
    send_http(
        addr,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nCookie: {cookie}\r\nConnection: close\r\nX-Forwarded-For: {sender}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n",
            form.len()
        ),
        form.as_bytes(),
    )
    .await
}

async fn raw_post(addr: &str, path: &str, sender: &str, content_type: &str, body: &[u8]) -> Reply {
    send_http(
        addr,
        &format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nX-Forwarded-For: {sender}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        ),
        body,
    )
    .await
}

async fn send_http(addr: &str, head: &str, body: &[u8]) -> Reply {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw).await;
    let text = String::from_utf8_lossy(&raw);
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Reply { status }
}

struct Run {
    failures: u32,
}
impl Run {
    fn expect(&mut self, label: &str, ok: bool, saw: impl std::fmt::Display) {
        if ok {
            println!("ok    {label}: {saw}");
        } else {
            self.failures += 1;
            println!("FAIL  {label}: {saw}");
        }
    }
}
