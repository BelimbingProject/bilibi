//! Companies reach privacy requests (ADR 05, #595), on a disposable database,
//! through `base/privacy` as an operator runs them.
//!
//! Creates three companies through the Company facade: A, Ada's sole
//! proprietorship, with her email, tax ID, legal name and a custom "Contact
//! name"; B, a private limited company with her phone beside its own shared
//! email, tax ID, registration number, legal name, website and custom value;
//! E, a company whose email only contains hers, which the operator does not
//! confirm. Requests name person 1 with Ada's email and phone. Locate must
//! list A, B and E as candidates, each naming its legal form and which
//! identifier matched; an access request confirming A and B must export A
//! whole and only B's name, legal form and matching phone; an approved
//! erasure must then clear Ada's values from A and B and from their audit
//! history, erase A's name and code (a sole proprietorship is its owner's),
//! leave B every business value but her phone, keep the history of fields
//! that are not personal (status), and leave E and its history alone. Exits
//! non-zero when a check fails.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity};
use bilibi_authz::grants::Grants;
use bilibi_core::agent::{AgentAccess, AgentClaims, OAuthError};
use bilibi_company::{
    CompanyFieldValues, CompanyService, CreateOutcome, NewCompany, SERVICE as COMPANIES,
};
use bilibi_custom_fields::{CustomFields, NewField};
use bilibi_database::Db;
use bilibi_database::MutationBoundary;
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_personal_data::Identifier;
use bilibi_privacy::{ConfirmedRecord, NewRequest, Privacy, RequestKind, RequestView, SERVICE};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tokio_postgres::{Client, Transaction};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[expect(
    dead_code,
    reason = "the shared erasure support module serves several walkthroughs, and each uses a different part of it"
)]
#[path = "../../../base/privacy/examples/support/erasure.rs"]
mod erasure_approval;

struct ReviewAuthority<'a> {
    access: &'a AgentAccess,
    claims: &'a AgentClaims,
}

impl PlanAuthority for ReviewAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, self.claims, false, "Company privacy walkthrough", None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => bilibi_database::Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

const STORE: &str = "core/company.companies";
const EMAIL: &str = "ada@lovelace.test";
const PHONE: &str = "+60 12-345 6789";

fn ensure(ok: bool, message: &str) -> Result<()> {
    if ok {
        println!("  ok: {message}");
        Ok(())
    } else {
        Err(format!("contract violated: {message}").into())
    }
}

/// The authenticator code for `key` (base32) at `offset` 30-second steps.
fn code(key: &str, offset: i64) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for c in key.chars().filter(|c| c.is_ascii_alphanumeric()) {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(c.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = buffer << 5 | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.push((buffer >> bits) as u8);
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let step = (now / 30 + offset) as u64;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[at] & 0x7f,
        digest[at + 1],
        digest[at + 2],
        digest[at + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
}
async fn enroll(db: &mut Db, app: &bilibi_web::App, scope: &Scope) -> Result<String> {
    let enrollment = app
        .user
        .begin_two_factor(db, scope, bilibi_walkthrough_fixture::PASSWORD)
        .await
        .map_err(|e| format!("begin two-factor: {e:?}"))?;
    app.user
        .confirm_two_factor(db, scope, &code(&enrollment.key, -1))
        .await
        .map_err(|e| format!("confirm two-factor: {e:?}"))?;
    Ok(enrollment.key)
}
async fn settle(privacy: &Privacy, client: &Client, scope: &Scope, id: i64) -> Result<RequestView> {
    for _ in 0..120 {
        let request = privacy.request(client, scope, id).await?;
        if request.status != "running" {
            return Ok(request);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(privacy.request(client, scope, id).await?)
}
/// Rows of `companies` and of their audit trail, among `ids`, holding `needle`.
async fn holding(client: &Client, ids: &[i64], needle: &str) -> Result<i64> {
    Ok(client.query_one(
        "SELECT (SELECT count(*) FROM companies c WHERE c.tenant_id=1 AND c.id=ANY($2) AND c::text ILIKE $1)
              + (SELECT count(*) FROM base_audit_mutations m WHERE m.tenant_id=1 AND m.auditable_type='company' AND m.auditable_id=ANY($2::bigint[]::text[])
                 AND (coalesce(m.old_values::text,'') || coalesce(m.new_values::text,'')) ILIKE $1)",
        &[&format!("%{needle}%"), &ids],
    ).await?.get(0))
}
fn confirm(ids: &[i64]) -> Vec<ConfirmedRecord> {
    ids.iter()
        .map(|id| ConfirmedRecord {
            store: STORE.into(),
            kind: "company".into(),
            id: id.to_string(),
        })
        .collect()
}
fn request(kind: RequestKind) -> Result<NewRequest> {
    Ok(NewRequest {
        kind,
        person: PersonId::new(1)?,
        identifiers: vec![
            Identifier::Email(EMAIL.into()),
            Identifier::Phone(PHONE.into()),
        ],
        company: OrganisationId::new(1)?,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_PRIVACY_DEMO").as_deref() != Ok("yes") {
        return Err("explicit disposable DB opt-in required".into());
    }
    let root = std::env::var("BILIBI_PRIVACY_DEMO_ROOT")?;
    std::fs::create_dir_all(&root)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    if std::env::args().nth(1).as_deref() == Some("seed") {
        // The seeds open a unit of their own: this one's connection goes back first.
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }
    // Background work and the export's file need real desks (ADR 19).
    db.get().await?.batch_execute("INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human') ON CONFLICT DO NOTHING; \
        UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
        INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,6,1) ON CONFLICT DO NOTHING; \
        SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35578")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        Ok(app.security.guard(db, &login.token).await?)
    }
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let admin = login(db, &app, "admin@example.test").await?;
    let second = login(db, &app, "ai@agent.my").await?;
    let privacy = app.services.get::<Privacy>(SERVICE)?;
    let companies = app.services.get::<CompanyService>(COMPANIES)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let fields = app
        .services
        .get::<CustomFields>(bilibi_custom_fields::SERVICE)?;
    let second_key = enroll(db, &app, &second).await?;
    erasure_approval::publish_rules(db, &app, &admin, 1).await?;
    {
        let mut tx = boundary
            .begin(
                &mut client,
                admin.mutation_context("walkthrough.company.configure"),
            )
            .await?;
        let chromium =
            std::env::var("BILIBI_PRIVACY_DEMO_CHROMIUM").unwrap_or_else(|_| "chromium".into());
        for (key, value) in [
            ("artifacts.storage_root", json!(root)),
            ("pdf.chromium.binary", json!(chromium)),
        ] {
            settings
                .put(&mut tx, &admin, Target::Global, key, value.clone())
                .await
                .map_err(|e| format!("{key}={value}: {e:?}"))?;
        }
        let defined = fields
            .define(
                &mut tx,
                &admin,
                &NewField {
                    record_type: "company".into(),
                    key: "contact_name".into(),
                    label: "Contact name".into(),
                    kind: "text".into(),
                    ..NewField::default()
                },
            )
            .await?;
        if let Err(errors) = defined {
            return Err(format!("define contact_name: {errors:?}").into());
        }
        tx.commit().await?;
    }
    let executor = bilibi_base::queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_base::queue::Config::default(),
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let workers = tokio::spawn(executor.run(stopped));

    println!("== three companies: A (Ada's sole proprietorship), B (a business with her phone), E (an email that only contains hers)");
    let legal_form = |code: &'static str| {
        let client = &client;
        async move {
            Ok::<i64, Box<dyn std::error::Error>>(
                client
                    .query_one(
                        "SELECT id FROM company_legal_entity_types WHERE code=$1",
                        &[&code],
                    )
                    .await?
                    .get(0),
            )
        }
    };
    let sole = legal_form("sole_proprietorship").await?;
    let private_limited = legal_form("private_limited").await?;
    let mut created = Vec::new();
    for (name, new, custom) in [
        (
            "Ada Lovelace Consulting",
            NewCompany {
                legal_name: Some("Ada Lovelace".into()),
                legal_entity_type_id: Some(sole),
                tax_id: Some("TX-ADA-1815".into()),
                email: Some(EMAIL.into()),
                ..NewCompany::default()
            },
            Some("Ada Lovelace"),
        ),
        (
            "Analytical Engines Sdn Bhd",
            NewCompany {
                legal_name: Some("Analytical Engines Sdn. Bhd.".into()),
                legal_entity_type_id: Some(private_limited),
                tax_id: Some("TX-ENG-1842".into()),
                registration_number: Some("202601234567".into()),
                website: Some("https://engines.test".into()),
                email: Some("accounts@engines.test".into()),
                phone: Some(PHONE.into()),
                ..NewCompany::default()
            },
            Some("Accounts desk"),
        ),
        (
            "Lovelace Look-alike Trading",
            NewCompany {
                email: Some("ada@lovelace.test.my".into()),
                ..NewCompany::default()
            },
            Some("Someone else"),
        ),
    ] {
        let mut values = CompanyFieldValues::new();
        if let Some(contact) = custom {
            values.insert("custom".into(), json!({ "contact_name": contact }));
        }
        let new = NewCompany {
            name: name.into(),
            ..new
        };
        match companies
            .create_company_with_fields(db, &admin, &new, &values)
            .await?
        {
            CreateOutcome::Created(company) => created.push(company.id),
            CreateOutcome::Refused(errors) => return Err(format!("{name}: {errors:?}").into()),
        }
    }
    let [a, b, e] = <[i64; 3]>::try_from(created).map_err(|_| "three companies")?;
    ensure(
        holding(&client, &[a], "Ada Lovelace").await? > 0
            && holding(&client, &[a], "TX-ADA-1815").await? > 0,
        "A's values and their audit copies hold Ada's details before any request",
    )?;
    let review_hash = vec![0xabu8; 32];
    let instance_meta =
        json!({"label":"Dev","origin":"http://localhost:35578","role":"development"});
    let review_a_saved = "0000000000000000000000000000000a";
    let review_b_saved = "0000000000000000000000000000000b";
    let review_a_pending = "0000000000000000000000000000000c";
    let review_a_uncertain_excluded = "0000000000000000000000000000000d";
    let review_b_refused_excluded = "0000000000000000000000000000000e";
    let review_a_uncertain_server_committed = "0000000000000000000000000000000f";
    let review_a_saved_no_results = "00000000000000000000000000000010";
    let review_a_with_role = "00000000000000000000000000000011";
    let a_input = json!({
        "name": "Ada Lovelace Consulting",
        "legal_name": "Ada Lovelace",
        "email": EMAIL,
        "tax_id": "TX-ADA-1815",
        "metadata": {"owner": "Ada Lovelace"},
        "scope_activities": {"primary": "Ada Lovelace"}
    });
    let a_outcome = json!({
        "summary": "Saved Ada Lovelace Consulting",
        "final_operations": [{"key": "core.company.create", "input": a_input}],
        "results": [{"record": {"id": a, "name": "Ada Lovelace Consulting", "legal_name": "Ada Lovelace", "email": EMAIL, "metadata": {"owner": "Ada Lovelace"}}}]
    });
    client.execute(
        "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,status,outcome,ended_at,committed_batches,record_refs)
         VALUES($1,1,$4,1,$2,'{}'::jsonb,'[]'::jsonb,'saved',$3,now(),'[]'::jsonb,$5)",
        &[&review_a_saved, &review_hash, &a_outcome, &admin.user(), &json!([{"step":0,"kind":"company","id":a}])],
    ).await?;
    let b_input = json!({
        "name": "Analytical Engines Sdn Bhd",
        "email": "accounts@engines.test",
        "phone": PHONE,
        "metadata": {"desk": "Accounts desk"}
    });
    let b_outcome = json!({
        "final_operations": [{"key": "core.company.create", "input": b_input}],
        "results": [{"record": {"id": b, "name": "Analytical Engines Sdn Bhd", "email": "accounts@engines.test", "phone": PHONE, "metadata": {"desk": "Accounts desk"}}}]
    });
    client.execute(
        "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,status,outcome,ended_at,committed_batches,record_refs)
         VALUES($1,1,$4,1,$2,'{}'::jsonb,'[]'::jsonb,'saved',$3,now(),'[]'::jsonb,$5)",
        &[&review_b_saved, &review_hash, &b_outcome, &admin.user(), &json!([{"step":0,"kind":"company","id":b}])],
    ).await?;
    let a_card = json!({
        "key": "core.company.create",
        "instance": instance_meta,
        "entries": [a_input],
        "operations": [{"key": "core.company.create", "input": a_input}]
    });
    let a_orig = json!([{"key": "core.company.create", "input": a_input}]);
    let a_batches = json!([{"rows": [0], "operations": [{"key": "core.company.create", "input": a_input}], "results": [{"record": {"id": a}}]}]);
    client.execute(
        "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,status,outcome,ended_at,committed_batches,record_refs)
         VALUES($1,1,$4,1,$2,$3,$5,'open',NULL,NULL,$6,$7)",
        &[&review_a_pending, &review_hash, &a_card, &admin.user(), &a_orig, &a_batches, &json!([{"step":0,"kind":"company","id":a}])],
    ).await?;
    let a_uncertain_outcome = json!({
        "summary": "1 of 2 entries saved",
        "final_operations": [
            {"key": "core.company.create", "input": a_input},
            {"key": "core.company.create", "input": {"name": "Uncertain Co"}}
        ],
        "results": [
            {"record": {"id": a, "name": "Ada Lovelace Consulting", "legal_name": "Ada Lovelace", "email": EMAIL, "metadata": {"owner": "Ada Lovelace"}}},
            null
        ],
        "reason": "The host did not confirm the commit outcome."
    });
    client.execute(
        "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,status,outcome,ended_at,committed_batches,record_refs)
         VALUES($1,1,$4,1,$2,'{}'::jsonb,'[]'::jsonb,'uncertain',$3,now(),'[]'::jsonb,$5)",
        &[&review_a_uncertain_excluded, &review_hash, &a_uncertain_outcome, &admin.user(), &json!([{"step":1,"kind":"company","id":a}])],
    ).await?;
    let b_update_input = json!({
        "company_id": b,
        "version": 1,
        "fields": {
            "email": "accounts@engines.test",
            "phone": PHONE
        }
    });
    let e_update_input = json!({
        "company_id": e,
        "version": 1,
        "fields": {
            "email": "ada@lovelace.test.my"
        }
    });
    let b_refused_card = json!({
        "key": "core.company.update",
        "instance": instance_meta,
        "entries": [{"company_id": e, "fields": {"email": "excluded@engines.test"}}, b_update_input, e_update_input]
    });
    let b_refused_orig = json!([
        {"key": "core.company.update", "input": {"company_id": e, "fields": {"email": "excluded@engines.test"}}},
        {"key": "core.company.update", "input": b_update_input},
        {"key": "core.company.update", "input": e_update_input}
    ]);
    let b_refused_batches = json!([{
        "rows": [1],
        "operations": [{"key": "core.company.update", "input": b_update_input}],
        "results": [{"record": {"id": b, "name": "Analytical Engines Sdn Bhd", "email": "accounts@engines.test", "phone": PHONE}}]
    }]);
    let b_refused_outcome = json!({
        "final_operations": [
            {"key": "core.company.update", "input": b_update_input},
            {"key": "core.company.update", "input": e_update_input}
        ],
        "results": [
            {"record": {"id": b, "name": "Analytical Engines Sdn Bhd", "email": "accounts@engines.test", "phone": PHONE}},
            null
        ],
        "reason": "Validation failed",
        "refusal": {"error": "invalid_input"}
    });
    client.execute(
        "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,status,outcome,ended_at,committed_batches,record_refs)
         VALUES($1,1,$4,1,$2,$3,$5,'refused',$6,NULL,$7,$8)",
        &[&review_b_refused_excluded, &review_hash, &b_refused_card, &admin.user(), &b_refused_orig, &b_refused_outcome, &b_refused_batches, &json!([{"step":1,"kind":"company","id":b}])],
    ).await?;
    // A relationship role whose id happens to equal A's: its result carries
    // only that bare id, which names the role, not a Company.
    let role_input =
        json!({"role_id": a, "version": 1, "name": "Vendor", "inverse_name": "Customer"});
    let a_role_outcome = json!({
        "final_operations": [
            {"key": "core.company.create", "input": a_input},
            {"key": "core.company.relationship_role.update", "input": role_input}
        ],
        "results": [
            {"record": {"id": a, "name": "Ada Lovelace Consulting", "legal_name": "Ada Lovelace", "email": EMAIL}},
            {"id": a, "code": "vendor", "name": "Vendor", "inverse_name": "Customer", "version": 2}
        ]
    });
    client.execute(
        "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,status,outcome,ended_at,committed_batches,record_refs)
         VALUES($1,1,$4,1,$2,'{}'::jsonb,'[]'::jsonb,'saved',$3,now(),'[]'::jsonb,$5)",
        &[&review_a_with_role, &review_hash, &a_role_outcome, &admin.user(), &json!([{"step":0,"kind":"company","id":a}])],
    ).await?;
    let agent_access = app
        .services
        .get::<bilibi_core::agent::AgentAccess>("core/agent.grants")?;
    let device = agent_access
        .start_device(
            db,
            bilibi_core::agent::CLIENT_ID,
            "Company privacy walkthrough",
        )
        .await?;
    agent_access
        .decide(
            db,
            &admin,
            &device.user_code,
            bilibi_core::agent::Decision::Approve,
        )
        .await?;
    let connection = agent_access
        .list_connections(db, &admin)
        .await?
        .into_iter()
        .next()
        .ok_or("device approval created no agent connection")?;
    let claims = agent_access
        .review_claims(db, &admin, connection.id, admin.tenant(), admin.user())
        .await?;
    let agent_scope = agent_access
        .seal(db, &claims, "Company privacy walkthrough", None)
        .await?;
    let agent_session = agent_scope
        .agent()
        .and_then(|agent| agent.browser_session_fingerprint())
        .ok_or("missing agent browser session fingerprint")?
        .to_vec();
    let reviews = app
        .services
        .get::<bilibi_agent_api::Reviews>("base/agent_api.reviews")?;
    let a_op = json!({"key": "core.company.create", "input": a_input});
    let excluded_op = json!({"key": "core.company.create", "input": {"name": "Excluded Co"}});
    let a_excluded_card = json!({
        "key": "core.company.create",
        "instance": instance_meta,
        "entries": [excluded_op["input"], a_input]
    });
    let a_excluded_orig = json!([excluded_op, a_op]);
    let a_step1_batches = json!([{
        "rows": [1],
        "operations": [a_op],
        "results": [{"record": {"id": a, "name": "Ada Lovelace Consulting", "legal_name": "Ada Lovelace", "email": EMAIL, "metadata": {"owner": "Ada Lovelace"}}}]
    }]);
    let a_step1_refs = json!([{"step": 1, "kind": "company", "id": a}]);
    for id in [
        review_a_uncertain_server_committed,
        review_a_saved_no_results,
    ] {
        client.execute(
            "INSERT INTO base_agent_api_reviews(id,tenant_id,user_id,connection_id,browser_session_hash,card,original_operations,status,outcome,ended_at,committed_batches,record_refs)
             VALUES($1,1,$4,$8,$2,$3,$5,'open',NULL,NULL,$6,$7)",
            &[&id, &agent_session, &a_excluded_card, &admin.user(), &a_excluded_orig, &a_step1_batches, &a_step1_refs, &connection.id],
        ).await?;
    }
    let authority = ReviewAuthority {
        access: &agent_access,
        claims: &claims,
    };
    reviews
        .finish_agent(
            db,
            &agent_scope,
            &authority,
            review_a_uncertain_server_committed,
            "uncertain",
            json!({
                "total": 2, "excluded": 1, "final_rows": [1]
            }),
        )
        .await?;
    reviews
        .finish_agent(
            db,
            &agent_scope,
            &authority,
            review_a_saved_no_results,
            "saved",
            json!({
                "total": 2, "excluded": 1, "final_rows": [1]
            }),
        )
        .await?;

    println!("== access request: person 1, {EMAIL}, {PHONE}");
    let access = privacy
        .receive(&mut client, &admin, request(RequestKind::Access)?)
        .await?;
    let mut candidates = None;
    let mut summaries = std::collections::HashMap::new();
    for (store, _, found) in privacy.locate(db, &admin, access.id).await? {
        if store == STORE {
            for candidate in &found.candidates {
                println!("  candidate {}: {}", candidate.id, candidate.summary);
                summaries.insert(candidate.id.clone(), candidate.summary.clone());
            }
            let mut ids: Vec<String> = found.candidates.iter().map(|c| c.id.clone()).collect();
            ids.sort();
            println!(
                "  located: {:?}, candidates {ids:?}",
                found
                    .kinds
                    .iter()
                    .map(|k| (k.by_person, k.by_identifier))
                    .collect::<Vec<_>>()
            );
            candidates = Some(ids);
        }
    }
    let mut expected = vec![a.to_string(), b.to_string(), e.to_string()];
    expected.sort();
    ensure(
        candidates.as_ref() == Some(&expected),
        "locate lists A, B and E as candidates found by email or phone",
    )?;
    let summary = |id: i64| summaries.get(&id.to_string()).cloned().unwrap_or_default();
    ensure(
        summary(a).contains("Sole Proprietorship")
            && summary(a).contains("matched email")
            && summary(b).contains("Private Limited Company")
            && summary(b).contains("matched phone")
            && summaries
                .values()
                .all(|s| !s.contains(EMAIL) && !s.contains("6789")),
        "each candidate names its legal form and which identifier matched, with no values",
    )?;
    let access = privacy
        .verify(
            &mut client,
            &admin,
            access.id,
            access.version,
            "Passport checked at counter",
            &confirm(&[a, b]),
        )
        .await?;
    let access = privacy
        .approve(&mut client, &admin, access.id, access.version)
        .await?;
    let access = settle(&privacy, &client, &admin, access.id).await?;
    ensure(access.status == "completed", "the access request completed")?;
    let (_, bytes, _) = privacy
        .request_document(db, &admin, access.id, None)
        .await?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let bundle: Value = {
        use std::io::Read;
        let mut text = String::new();
        zip.by_name("export.json")?.read_to_string(&mut text)?;
        serde_json::from_str(&text)?
    };
    let records = bundle["stores"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["store"] == STORE)
        .map(|s| s["records"].clone())
        .ok_or("export has no companies store")?;
    let exported: Vec<i64> = records["companies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_i64())
        .collect();
    println!("  exported companies: {exported:?}");
    ensure(
        exported == vec![a, b],
        "the confirmed A and B are exported, E is not",
    )?;
    ensure(
        records["companies"][0]["custom_fields"]["contact_name"] == "Ada Lovelace"
            && records["companies"][0]["tax_id"] == "TX-ADA-1815",
        "A is exported with its tax ID and custom fields",
    )?;
    let exported_b = &records["companies"][1];
    println!("  exported B: {exported_b}");
    ensure(
        exported_b["phone"] == PHONE
            && exported_b["legal_entity_type"] == "private_limited"
            && exported_b["email"].is_null()
            && !exported_b.to_string().contains("TX-ENG-1842")
            && !exported_b.to_string().contains("Accounts desk"),
        "B, a business, is exported with only her matching phone, not its own email, tax ID or custom fields",
    )?;

    println!("== erasure request: person 1, A and B confirmed");
    let erasure = privacy
        .receive(&mut client, &admin, request(RequestKind::Erasure)?)
        .await?;
    let erasure = privacy
        .verify(
            &mut client,
            &admin,
            erasure.id,
            erasure.version,
            "Signed request, ID checked",
            &confirm(&[a, b]),
        )
        .await?;
    let decided = erasure_approval::decide(
        db,
        &app,
        &privacy,
        &admin,
        &second.clone().presenting_step_up(&code(&second_key, 0)),
        &erasure,
        true,
    )
    .await?;
    let erased = settle(&privacy, &client, &admin, decided.id).await?;
    for store in erased.stores.iter().filter(|s| s.store == STORE) {
        println!(
            "  store {} result={}",
            store.store,
            serde_json::to_string(&store.result)?
        );
    }
    ensure(erased.status == "completed", "the erasure completed")?;
    for needle in [EMAIL, "Ada Lovelace", "TX-ADA-1815", "123456789", "12-345"] {
        ensure(
            holding(&client, &[a, b], needle).await? == 0,
            &format!("no row or audit value of A or B holds {needle:?}"),
        )?;
    }
    let row = |id: i64| {
        let client = &client;
        async move {
            let row = client
                .query_one(
                    "SELECT name,code,email FROM companies WHERE tenant_id=1 AND id=$1",
                    &[&id],
                )
                .await?;
            Ok::<(String, String, String), Box<dyn std::error::Error>>((
                row.get(0),
                row.get(1),
                row.get(2),
            ))
        }
    };
    let (name, code_a, _) = row(a).await?;
    ensure(
        name == "[erased]" && code_a == format!("erased_{a}"),
        "the sole proprietorship's name and code are erased",
    )?;
    ensure(
        row(b).await?.0 == "Analytical Engines Sdn Bhd",
        "B keeps its business name",
    )?;
    let kept: Value = client
        .query_one(
            "SELECT to_jsonb(c) FROM companies c WHERE tenant_id=1 AND id=$1",
            &[&b],
        )
        .await?
        .get(0);
    println!(
        "  B after erasure: email={} phone={} tax_id={} legal_name={} registration_number={} website={} custom_fields={}",
        kept["email"], kept["phone"], kept["tax_id"], kept["legal_name"], kept["registration_number"], kept["website"], kept["custom_fields"]
    );
    ensure(
        kept["email"] == "accounts@engines.test"
            && kept["phone"] == ""
            && kept["tax_id"] == "TX-ENG-1842"
            && kept["legal_name"] == "Analytical Engines Sdn. Bhd."
            && kept["registration_number"] == "202601234567"
            && kept["website"] == "https://engines.test"
            && kept["custom_fields"]["contact_name"] == "Accounts desk",
        "B keeps its own email, tax ID, legal name, registration number, website and custom fields; only her phone is cleared",
    )?;
    let status_history: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='company' AND auditable_id=$1::bigint::text AND new_values->>'status'='active'",
            &[&b],
        )
        .await?
        .get(0);
    ensure(
        status_history > 0,
        "B's audit history keeps its status, a field that is not personal",
    )?;
    ensure(
        row(e).await?.2 == "ada@lovelace.test.my"
            && holding(&client, &[e], "Someone else").await? > 0,
        "the unconfirmed E and its history are untouched",
    )?;
    for id in [
        review_a_saved,
        review_a_pending,
        review_a_uncertain_server_committed,
        review_a_saved_no_results,
    ] {
        let rev = client
            .query_one(
                "SELECT status,ended_at IS NOT NULL,erased_at IS NOT NULL,card,original_operations,committed_batches,coalesce(outcome::text,'') FROM base_agent_api_reviews WHERE tenant_id=1 AND id=$1",
                &[&id],
            )
            .await?;
        let (status, ended, erased, card, orig, batches, out_text): (
            String,
            bool,
            bool,
            Value,
            Value,
            Value,
            String,
        ) = (
            rev.get(0),
            rev.get(1),
            rev.get(2),
            rev.get(3),
            rev.get(4),
            rev.get(5),
            rev.get(6),
        );
        ensure(
            ended
                && erased
                && status != "open"
                && card == json!({})
                && orig == json!([])
                && batches == json!([]),
            &format!("sole proprietorship review {id} is finished, cleared and marked erased"),
        )?;
        let blob = format!("{card}{orig}{batches}{out_text}");
        for needle in [EMAIL, "Ada Lovelace", "TX-ADA-1815"] {
            ensure(
                !blob.contains(needle),
                &format!("sole proprietorship review {id} no longer holds {needle:?}"),
            )?;
        }
    }
    let rev_uncertain_row = client
        .query_one(
            "SELECT status,ended_at IS NOT NULL,erased_at IS NULL,card,original_operations,committed_batches,outcome FROM base_agent_api_reviews WHERE tenant_id=1 AND id=$1",
            &[&review_a_uncertain_excluded],
        )
        .await?;
    let (u_status, u_ended, u_not_erased, u_card, u_orig, u_batches, rev_uncertain): (
        String,
        bool,
        bool,
        Value,
        Value,
        Value,
        Value,
    ) = (
        rev_uncertain_row.get(0),
        rev_uncertain_row.get(1),
        rev_uncertain_row.get(2),
        rev_uncertain_row.get(3),
        rev_uncertain_row.get(4),
        rev_uncertain_row.get(5),
        rev_uncertain_row.get(6),
    );
    let u_blob = format!("{u_card}{u_orig}{u_batches}{rev_uncertain}");
    ensure(
        u_status == "uncertain"
            && u_ended
            && u_not_erased
            && u_card == json!({})
            && u_orig == json!([])
            && u_batches == json!([])
            && rev_uncertain["summary"] == "[erased]"
            && rev_uncertain["final_operations"][0]["input"]["name"] == "[erased]"
            && rev_uncertain["results"][0]["record"]["name"] == "[erased]"
            && rev_uncertain["final_operations"][1]["input"]["name"] == "Uncertain Co"
            && [EMAIL, "Ada Lovelace", "TX-ADA-1815"]
                .iter()
                .all(|needle| !u_blob.contains(needle)),
        "uncertain sole-proprietorship review with un-erased entry scrubs A while keeping erased_at NULL and later uncertain entry intact",
    )?;
    for id in [
        review_a_uncertain_server_committed,
        review_a_saved_no_results,
    ] {
        let finished = client
            .query_one(
                "SELECT status,outcome FROM base_agent_api_reviews WHERE tenant_id=1 AND id=$1",
                &[&id],
            )
            .await?;
        ensure(
            finished.get::<_, String>(0) == "edited_and_saved"
                && finished.get::<_, Value>(1) == json!({}),
            &format!("review {id} confirms the included row without retaining its values"),
        )?;
    }
    let role_row = client
        .query_one(
            "SELECT erased_at IS NULL,outcome FROM base_agent_api_reviews WHERE tenant_id=1 AND id=$1",
            &[&review_a_with_role],
        )
        .await?;
    let (role_not_erased, role_outcome): (bool, Value) = (role_row.get(0), role_row.get(1));
    ensure(
        role_not_erased
            && role_outcome["final_operations"][0]["input"]["name"] == "[erased]"
            && role_outcome["results"][0]["record"]["name"] == "[erased]"
            && role_outcome["final_operations"][1]["input"]["name"] == "Vendor"
            && role_outcome["results"][1]["name"] == "Vendor"
            && role_outcome["results"][1]["code"] == "vendor"
            && !role_outcome.to_string().contains("Ada Lovelace"),
        "a relationship-role step whose id equals A's keeps its fields, and the review keeps erased_at NULL while A is scrubbed",
    )?;
    let rev_b = client
        .query_one(
            "SELECT outcome::text FROM base_agent_api_reviews WHERE tenant_id=1 AND id=$1",
            &[&review_b_saved],
        )
        .await?;
    let out_b: String = rev_b.get(0);
    ensure(
        out_b.contains("Analytical Engines Sdn Bhd")
            && out_b.contains("accounts@engines.test")
            && out_b.contains("Accounts desk")
            && !out_b.contains("6789"),
        "business review receipt B keeps non-personal metadata and business email while erasing her phone",
    )?;
    let rev_b_refused = client
        .query_one(
            "SELECT card,original_operations,committed_batches,outcome FROM base_agent_api_reviews WHERE tenant_id=1 AND id=$1",
            &[&review_b_refused_excluded],
        )
        .await?;
    let (ref_card, ref_orig, ref_batches, ref_outcome): (Value, Value, Value, Value) = (
        rev_b_refused.get(0),
        rev_b_refused.get(1),
        rev_b_refused.get(2),
        rev_b_refused.get(3),
    );
    ensure(
        ref_card["entries"][1]["fields"]["phone"] == "[erased]"
            && ref_orig[1]["input"]["fields"]["phone"] == "[erased]"
            && ref_batches[0]["operations"][0]["input"]["fields"]["phone"] == "[erased]"
            && ref_batches[0]["results"][0]["record"]["phone"] == "[erased]"
            && ref_outcome["final_operations"][0]["input"]["fields"]["phone"] == "[erased]"
            && ref_outcome["results"][0]["record"]["phone"] == "[erased]"
            && ref_outcome["final_operations"][0]["input"]["fields"]["email"]
                == "accounts@engines.test"
            && ref_outcome["final_operations"][1]["input"]["fields"]["email"]
                == "ada@lovelace.test.my",
        "refused business review with excluded leading row scrubs B's phone across draft, batch and dense outcome without touching email or other companies",
    )?;

    stop.send(true)?;
    let _ = workers.await;
    println!("company privacy walkthrough passed");
    Ok(())
}
