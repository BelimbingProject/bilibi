//! End-to-end disposable-database walkthrough for `core/knowledge` (ADR 52):
//! 1-write ungoverned publishing with inline attachments, synchronous passage
//! Q&A (`ask`, `customer.ask`, `suggest_for_text`), section-selective reads and
//! `replace_section` live patching, citation verification, optional company
//! approval via `base/workflow`, cross-module `base/records` links, portal
//! `external` isolation (keeping `partner` staff-only), scheduled expiry and
//! 90-day gap retention sweeps, PII-scrubbed unanswered questions, and
//! personal-data locate/export/erase with legal holds via `base/privacy`.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry as OperationRegistry,
};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, SystemAuthentication,
    SystemPrincipalDefinition, SystemScope, VocabularyContribution, VOCABULARY,
};
use bilibi_bulk_data::BulkData;
use bilibi_database::{Change, Db, MutationBoundary};
use bilibi_knowledge::{
    Citation, CustomerQuery, GapInput, Knowledge, PortalHelpHook, PortalVisibilityHook, Reference,
    APPROVE, AUTHOR, CUSTOMER_ASK, GAP_RECORD, MANAGE, PORTAL_ENABLED, PORTAL_HELP_HOOKS,
    PORTAL_HOOKS, PORTAL_VIEW, PUBLISH, SERVICE, VIEW,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_privacy::{
    HoldTarget, NewRequest, Privacy, RequestKind, ERASURE_CASE, ERASURE_DECIDE,
    SERVICE as PRIVACY_SERVICE,
};
use bilibi_queue::{Config as QueueConfig, Executor};
use bilibi_schedule::{scheduler::Config as SchedulerConfig, Schedule, Scheduler};
use bilibi_settings::{Settings, Target as SettingTarget};
use bilibi_tenancy::{Authentication, PortalScope, Scope};
use bilibi_workflow::{
    ActionRequest, ApprovalMode, ApprovalPolicy, ApprovalPolicyChange, ApprovalSeat,
    ApprovalSelector, ApprovalStage, Engine as WorkflowEngine,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const BOT_PRINCIPAL: &str = "walkthrough-help-bot";

inventory::submit! {
    Contribution::new(
        bilibi_knowledge::LINK_WRITE_GUARDS, "person",
        Provenance { module: "core/knowledge", source: file!(), line: line!() },
        &bilibi_knowledge::LinkWriteGuard {
            check: |client, scope, record| Box::pin(async move {
                Ok(client.query_opt(
                    "SELECT 1 FROM walkthrough_link_writers WHERE tenant_id=$1 AND person_id::text=$2 AND user_id=$3",
                    &[&scope.tenant(), &record.id, &scope.user()],
                ).await?.is_some())
            }),
        },
    )
}

inventory::submit! {
    Contribution::new(
        PORTAL_HOOKS, "core/knowledge.walkthrough.visibility",
        Provenance { module: "core/knowledge", source: file!(), line: line!() },
        &PortalVisibilityHook {
            check: |client, portal| Box::pin(async move {
                bilibi_authz::holds_proof(client, portal.scope(), PORTAL_VIEW).await
            }),
        },
    )
}

inventory::submit! {
    Contribution::new(
        PORTAL_HELP_HOOKS, "core/knowledge.walkthrough.invalid-language",
        Provenance { module: "core/knowledge", source: file!(), line: line!() },
        &PortalHelpHook::PreferredLanguage(|_, _| Box::pin(async {
            Ok(vec!["en-US".into(), "en".into(), "de".into()])
        })),
    )
}

inventory::submit! {
    Contribution::new(
        PORTAL_HELP_HOOKS, "core/knowledge.walkthrough.language",
        Provenance { module: "core/knowledge", source: file!(), line: line!() },
        &PortalHelpHook::PreferredLanguage(|client, portal| Box::pin(async move {
            if bilibi_authz::holds_proof(client, portal.scope(), PORTAL_VIEW).await? {
                Ok(vec!["de-AT".into(), "de".into()])
            } else {
                Ok(Vec::new())
            }
        })),
    )
}

inventory::submit! {
    Contribution::new(
        PORTAL_HELP_HOOKS, "core/knowledge.walkthrough.search",
        Provenance { module: "core/knowledge", source: file!(), line: line!() },
        &PortalHelpHook::Search(|sql, tenant, person, _| Box::pin(async move {
            let row = sql.query_one(
                "INSERT INTO walkthrough_help_activity (tenant_id, person_id)
                 VALUES ($1, $2) RETURNING id",
                &[&tenant, &person],
            ).await?;
            Ok(vec![Change {
                kind: "walkthrough.help_search".into(),
                id: row.get(0),
                old: Value::Null,
                new: json!({"id": row.get::<_, i64>(0)}),
            }])
        })),
    )
}

inventory::submit! {
    Contribution::new(
        PORTAL_HELP_HOOKS, "core/knowledge.walkthrough.open",
        Provenance { module: "core/knowledge", source: file!(), line: line!() },
        &PortalHelpHook::ArticleOpen(|sql, portal, article, revision| Box::pin(async move {
            let row = sql.query_one(
                "INSERT INTO walkthrough_help_activity (tenant_id, person_id, article_id, revision_id)
                 VALUES ($1, $2, $3, $4) RETURNING id",
                &[&portal.scope().tenant(), &portal.person().get(), &article, &revision],
            ).await?;
            let id: i64 = row.get(0);
            Ok(vec![Change {
                kind: "walkthrough.help_open".into(),
                id,
                old: Value::Null,
                new: json!({"id": id}),
            }])
        })),
    )
}

inventory::submit! {
    Contribution::new(
        VOCABULARY,
        "core/knowledge.walkthrough",
        Provenance {
            module: "core/knowledge",
            source: file!(),
            line: line!(),
        },
        &VocabularyContribution {
            domains: &[],
            verbs: &[],
            capabilities: &[] as &[CapabilityDefinition],
            roles: &[
                RoleDefinition::extension(
                    "manager",
                    &[
                        VIEW,
                        AUTHOR,
                        PUBLISH,
                        APPROVE,
                        MANAGE,
                        bilibi_records::VIEW,
                        bilibi_search::SEARCH,
                        "companies.view",
                    ],
                ),
                RoleDefinition::extension(
                    "clerk",
                    &[VIEW, AUTHOR, PUBLISH, bilibi_records::VIEW],
                ),
            ],
            system_principals: &[SystemPrincipalDefinition {
                name: BOT_PRINCIPAL,
                capabilities: &[CUSTOMER_ASK],
            }],
        },
    )
}

type BoxError = Box<dyn std::error::Error>;

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}

impl PlanAuthority for Browser<'_> {
    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> bilibi_tenancy::ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self.app.security.sessions.hold(tx, self.token).await?,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

fn ensure(cond: bool, msg: impl Into<String>) -> Result<(), BoxError> {
    if cond {
        Ok(())
    } else {
        Err(msg.into().into())
    }
}

async fn search_count(db: &Db, portal: &PortalScope) -> bilibi_database::Result<i64> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM walkthrough_help_activity WHERE tenant_id=$1 AND person_id=$2 AND article_id IS NULL",
            &[&portal.scope().tenant(), &portal.person().get()],
        )
        .await?;
    Ok(row.get(0))
}

async fn login(
    db: &mut Db,
    app: &bilibi_web::App,
    email: &str,
) -> Result<(Scope, String), BoxError> {
    let signed = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let scope = app.security.guard(db, &signed.token).await?;
    Ok((scope, signed.token))
}

async fn write(
    db: &mut Db,
    plans: &Plans,
    app: &bilibi_web::App,
    token: &str,
    scope: &Scope,
    key: &str,
    input: Value,
) -> Result<Value, BoxError> {
    let out = plans
        .submit(
            db,
            scope,
            &Browser { app, token },
            &PlannedOperation {
                key: key.into(),
                input,
            },
        )
        .await
        .map_err(|e| format!("write {key}: {e:?}"))?;
    Ok(out["result"].clone())
}

async fn read(
    db: &mut Db,
    registry: &OperationRegistry,
    scope: &Scope,
    key: &str,
    input: Value,
) -> Result<Value, BoxError> {
    let out = registry
        .read(db, scope, key, &input)
        .await
        .map_err(|e| format!("read {key}: {e:?}"))?;
    Ok(out["result"].clone())
}

fn totp_code(key: &str, offset: i64) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for c in key.chars().filter(|c| c.is_ascii_alphanumeric()) {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(c.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = (buffer << 5) | value;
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

async fn enroll_totp(
    db: &mut Db,
    app: &bilibi_web::App,
    scope: &Scope,
) -> Result<String, BoxError> {
    let enrollment = app
        .user
        .begin_two_factor(db, scope, bilibi_walkthrough_fixture::PASSWORD)
        .await
        .map_err(|e| format!("begin two-factor: {e:?}"))?;
    app.user
        .confirm_two_factor(db, scope, &totp_code(&enrollment.key, -1))
        .await
        .map_err(|e| format!("confirm two-factor: {e:?}"))?;
    Ok(enrollment.key)
}

fn prepare_private_dir() -> Result<String, BoxError> {
    let raw = std::env::var("BILIBI_KNOWLEDGE_WALKTHROUGH_ROOT")
        .map_err(|_| "Set BILIBI_KNOWLEDGE_WALKTHROUGH_ROOT to a disposable directory.")?;
    let path = PathBuf::from(&raw);
    fs::create_dir_all(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    let canonical = fs::canonicalize(&path)?;
    fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700))?;
    Ok(canonical.to_string_lossy().into_owned())
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    if std::env::var("BILIBI_KNOWLEDGE_WALKTHROUGH").as_deref() != Ok("disposable") {
        return Err("Set BILIBI_KNOWLEDGE_WALKTHROUGH=disposable on a disposable database.".into());
    }
    let media_root = prepare_private_dir()?;
    bilibi_base::link();
    bilibi_core::link();

    let step = std::env::args().nth(1);
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;

    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;

    if step.as_deref() == Some("seed") {
        db.release();
        bilibi_web::seed::production(&pool).await?;
        return Ok(());
    }

    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES \
             (4,1,'alex_admin','Alex Admin','human'), \
             (5,1,'sam_staff','Sam Staff','human') ON CONFLICT DO NOTHING; \
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
             UPDATE users SET person_id=5 WHERE tenant_id=1 AND id=3; \
             INSERT INTO user_desks(tenant_id,user_id,company_id) \
             VALUES(1,1,1),(1,4,1),(1,6,1),(1,3,1) ON CONFLICT DO NOTHING; \
             SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons)); \
             CREATE TABLE walkthrough_link_writers (tenant_id bigint, person_id bigint, user_id bigint); \
             CREATE TABLE walkthrough_help_activity (id bigint GENERATED ALWAYS AS IDENTITY, \
                 tenant_id bigint NOT NULL, person_id bigint NOT NULL, article_id bigint, revision_id bigint);",
        )
        .await?;

    let app = bilibi_web::App::new(&pool, "https://core-knowledge.localhost")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let knowledge = app.services.get::<Knowledge>(SERVICE)?;
    let registry = app
        .services
        .get::<OperationRegistry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let workflow = app
        .services
        .get::<WorkflowEngine>(bilibi_workflow::SERVICE)?;
    let bulk_data = app.services.get::<BulkData>(bilibi_bulk_data::SERVICE)?;
    let privacy = app.services.get::<Privacy>(PRIVACY_SERVICE)?;
    let schedule = app.services.get::<Schedule>("base/schedule.store")?;

    let (admin, admin_tok) = login(db, &app, "admin@example.test").await?;
    let (second, _second_tok) = login(db, &app, "ai@agent.my").await?;
    let (manager, mgr_tok) = login(db, &app, "manager@example.test").await?;
    let (other_tenant_mgr, _other_tok) = login(db, &app, "manager@other.example.test").await?;

    {
        let chromium = std::env::var("BILIBI_KNOWLEDGE_WALKTHROUGH_CHROMIUM")
            .unwrap_or_else(|_| "chromium".into());
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("walkthrough.configure_storage"),
            )
            .await?;
        for (key, value) in [
            ("media.disks", json!({"local": media_root})),
            ("media.attachment_disk", json!("local")),
            ("artifacts.storage_root", json!(media_root)),
            ("pdf.chromium.binary", json!(chromium)),
        ] {
            settings
                .put(&mut tx, &admin, SettingTarget::Global, key, value)
                .await?;
        }
        tx.commit().await?;
    }

    // Create a dedicated person in tenant 1 for cross-module record linking & personal-data proofs.
    let linked_person_id: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO persons(tenant_id, code, name, kind) \
             VALUES ($1, 'portal_reader_person', 'Portal Reader Person', 'human') RETURNING id",
            &[&manager.tenant()],
        )
        .await?
        .get(0);

    db.get()
        .await?
        .execute(
            "INSERT INTO walkthrough_link_writers(tenant_id,person_id,user_id) VALUES ($1,$2,$3)",
            &[&manager.tenant(), &linked_person_id, &manager.user()],
        )
        .await?;

    // Verify Bulk Data registered `core/knowledge.articles`.
    let import_types = bulk_data.types(&**db.get().await?, &manager).await?;
    ensure(
        import_types
            .iter()
            .any(|t| t.key == "core/knowledge.articles"),
        "core/knowledge.articles must be discoverable in base/bulk_data imports",
    )?;

    // 1. Create a category and 4 articles across the audience ladder in 1-write ungoverned calls.
    let cat_res = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.category.save",
        json!({"name": "Security & Access", "position": 1}),
    )
    .await?;
    let category_id = cat_res["id"].as_i64().ok_or("category id")?;

    // 1a. Internal HR policy (`for_support: false`): visible to staff `ask`, skipped by `suggest_for_text`.
    let hr_res = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Parental leave policy",
            "summary": "Eligible full-time staff receive 16 weeks of paid parental leave.",
            "questions": ["How many weeks of parental leave do staff get?"],
            "body_markdown": "## Eligibility\n\nFull-time employees qualify after 90 days.\n\n## Entitlement\n\nPaid parental leave runs for 16 consecutive weeks.",
            "audience": "internal",
            "for_support": false,
            "publish": true
        }),
    )
    .await?;
    ensure(
        hr_res["status"] == "published",
        "ungoverned HR article publishes in 1 write",
    )?;

    // 1b. Internal support playbook (`for_support: true`) with fenced CLI block & inline attachment.
    let checklist_bytes = b"1. Verify caller identity\n2. Issue temporary recovery token\n";
    let playbook_body = "## Verify caller\n\nConfirm two recent invoice numbers before resetting access.\n\n## Reset two-factor code\n\nRun the recovery command without splitting the fenced block:\n\n```sh\nbilibi-admin mfa-reset --account user@acme.test --audit-ticket 42\n```\n\nAsk the caller to enrol a fresh authenticator immediately.";
    let playbook_res = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Two-factor recovery playbook",
            "summary": "Verify caller identity and run the recovery command to reset a lost authenticator.",
            "questions": ["How do we reset a lost authenticator app?"],
            "body_markdown": playbook_body,
            "audience": "internal",
            "for_support": true,
            "category_id": category_id,
            "tags": ["security", "mfa"],
            "publish": true,
            "files": [{
                "file_name": "reset-checklist.txt",
                "content": STANDARD.encode(checklist_bytes)
            }]
        }),
    )
    .await?;
    let playbook_id = playbook_res["article_id"]
        .as_i64()
        .ok_or("playbook article_id")?;
    let playbook_rev1_id = playbook_res["revision_id"]
        .as_i64()
        .ok_or("playbook revision_id")?;
    ensure(
        playbook_res["status"] == "published",
        "playbook published in 1 write",
    )?;
    ensure(
        playbook_res["for_support"] == true,
        "playbook carries for_support mark",
    )?;

    // 1c. Partner guide (`audience: "partner"`): visible to staff, never widened to customer portal or bot.
    let partner_res = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Authorized reseller wholesale tiers",
            "summary": "Wholesale discount tiers and quarterly rebate terms for contracted resellers.",
            "body_markdown": "## Discount tiers\n\nGold resellers receive a 28 percent wholesale margin on annual orders.",
            "audience": "partner",
            "category_id": category_id,
            "publish": true
        }),
    )
    .await?;
    let partner_article_id = partner_res["article_id"]
        .as_i64()
        .ok_or("partner article_id")?;
    ensure(
        partner_res["status"] == "published",
        "partner article published",
    )?;

    // 1d. External help article (`audience: "external"`) with inline portal file.
    let external_guide_bytes = b"Open Portal -> My account -> Change my password.\n";
    let ext_res = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Resetting your portal password",
            "summary": "Use the password reset link on the sign-in page to choose a new password.",
            "questions": ["I forgot my portal password, how do I sign in?", "Can I recover my passphrase?"],
            "body_markdown": "## Request a reset email\n\nSelect Forgot password on the portal sign-in card and check your inbox.\n\n## Choose a new password\n\nEnter at least 12 characters and confirm.",
            "audience": "external",
            "category_id": category_id,
            "tags": ["portal", "password", "credentials"],
            "publish": true,
            "files": [{
                "file_name": "staff-notes.txt",
                "content": STANDARD.encode(b"Staff instructions")
            }]
        }),
    )
    .await?;
    let external_id = ext_res["article_id"]
        .as_i64()
        .ok_or("external article_id")?;

    // Simulate an import, then fork and republish with a second attachment.
    let staff_file: String = db.get().await?.query_one(
        "UPDATE core_knowledge_files SET staff_only=true WHERE tenant_id=$1 AND revision_id=$2 RETURNING public_id",
        &[&manager.tenant(), &ext_res["revision_id"].as_i64().ok_or("external revision")?],
    ).await?.get(0);
    let republished = write(
        db, &plans, &app, &mgr_tok, &manager, "core.knowledge.article.save",
        json!({
            "article_id": external_id, "revision_id": ext_res["revision_id"],
            "version": ext_res["version"], "publish": true,
            "files": [{"file_name": "portal-guide.txt", "content": STANDARD.encode(external_guide_bytes)}]
        }),
    ).await?;
    let latest = republished["revision_id"]
        .as_i64()
        .ok_or("republished revision")?;
    knowledge
        .read_file(db, &manager, latest, &staff_file)
        .await?;
    ensure(
        republished["number"] == 2,
        "staff can read the imported file after a fork and attachment edit",
    )?;

    // Prove multi-step `$ref` plan chaining (`{"$ref": "1.id"}`) when no inline files are staged.
    let mgr_browser = Browser {
        app: &app,
        token: &mgr_tok,
    };
    let chain_ops = [
        PlannedOperation {
            key: "core.knowledge.article.create".into(),
            input: json!({
                "title": "Warehouse receiving checklist",
                "summary": "Inspect pallet seals and count cartons before signing the delivery note.",
                "body_markdown": "## Inspect seals\n\nRecord broken pallet seals before unloading.",
                "audience": "internal",
                "publish": true
            }),
        },
        PlannedOperation {
            key: "core.knowledge.article.link".into(),
            input: json!({
                "article_id": {"$ref": "1.id"},
                "record": {"kind": "person", "id": linked_person_id.to_string()}
            }),
        },
    ];
    let chain_preview = plans.preview(db, &mgr_browser, &chain_ops).await?;
    ensure(
        chain_preview["valid"] == true,
        format!(
            "multi-step $ref preview failed: {}",
            chain_preview["results"]
        ),
    )?;
    let chained = plans.commit(db, &manager, &mgr_browser, &chain_ops).await?;
    let warehouse_id = chained["results"][0]["result"]["result"]["id"]
        .as_i64()
        .ok_or("chained article id")?;

    // 2. Synchronous 0 ms `core.knowledge.ask`, `suggest_for_text`, multilingual & `customer.ask`.
    let ask_out = read(
        db,
        &registry,
        &manager,
        "core.knowledge.ask",
        json!({
            "text": "How do we reset a lost authenticator app?",
            "audience": "internal"
        }),
    )
    .await?;
    ensure(
        ask_out["answer"] == "grounded",
        "ask returns grounded answer immediately",
    )?;
    let passages = ask_out["passages"].as_array().ok_or("passages array")?;
    ensure(
        !passages.is_empty(),
        "grounded answer includes ranked passages",
    )?;
    let reset_passage = passages
        .iter()
        .find(|p| p["slug"] == "reset-two-factor-code")
        .unwrap_or(&passages[0]);
    let rev1_citation_key = reset_passage["citation_key"]
        .as_str()
        .ok_or("citation_key")?
        .to_owned();
    ensure(
        rev1_citation_key.starts_with(&format!("knowledge:{playbook_id}@{playbook_rev1_id}#")),
        "citation key uses knowledge:<article>@<revision>#<slug>",
    )?;

    // Confirm fenced code block stayed whole inside its passage.
    let code_ask = read(
        db,
        &registry,
        &manager,
        "core.knowledge.ask",
        json!({"text": "mfa-reset recovery command", "audience": "internal", "for_support": true}),
    )
    .await?;
    let code_body = code_ask["passages"][0]["body"].as_str().unwrap_or_default();
    ensure(
        code_body.contains("```sh\nbilibi-admin mfa-reset") && code_body.contains("\n```"),
        "fenced CLI block stayed intact in passage",
    )?;

    // Confirm `suggest_for_text` finds `for_support = true` playbooks & `external` articles, NOT HR policies!
    let suggested_mfa = knowledge
        .suggest_for_text(db, &manager, "lost authenticator recovery", 5)
        .await?;
    ensure(
        suggested_mfa.iter().any(|r| r.article_id == playbook_id),
        "suggest_for_text finds internal support playbook (for_support = true)",
    )?;
    let suggested_hr = knowledge
        .suggest_for_text(db, &manager, "16 weeks paid parental leave", 5)
        .await?;
    ensure(
        suggested_hr.is_empty(),
        "suggest_for_text excludes internal HR policy without for_support mark",
    )?;

    // First saved language becomes the default. A later language does not, and
    // saving the current default with is_base false leaves it as the default.
    let first_lang_preview = plans
        .preview(
            db,
            &mgr_browser,
            &[PlannedOperation {
                key: "core.knowledge.language.save".into(),
                input: json!({"code": "de", "name": "Deutsch"}),
            }],
        )
        .await?;
    let first_lang = &first_lang_preview["results"][0]["preview"]["result"];
    ensure(
        first_lang["is_base"] == true
            && first_lang["note"]
                .as_str()
                .is_some_and(|note| note.contains("this language is the default")),
        format!("first language preview must report is_base true: {first_lang_preview}"),
    )?;
    let first_lang_saved = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.language.save",
        json!({"code": "de", "name": "Deutsch"}),
    )
    .await?;
    ensure(
        first_lang_saved["is_base"] == true,
        "saving the first language with is_base omitted stores it as the default",
    )?;
    let later_lang_preview = plans
        .preview(
            db,
            &mgr_browser,
            &[PlannedOperation {
                key: "core.knowledge.language.save".into(),
                input: json!({"code": "ms", "name": "Bahasa Melayu", "is_base": false}),
            }],
        )
        .await?;
    let later_lang = &later_lang_preview["results"][0]["preview"]["result"];
    ensure(
        later_lang["is_base"] == false && later_lang["note"].is_null(),
        format!(
            "a language saved while a default exists stays off the default: {later_lang_preview}"
        ),
    )?;
    let keep_default_preview = plans
        .preview(
            db,
            &mgr_browser,
            &[PlannedOperation {
                key: "core.knowledge.language.save".into(),
                input: json!({"code": "de", "name": "Deutsch", "is_base": false}),
            }],
        )
        .await?;
    let keep_default = &keep_default_preview["results"][0]["preview"]["result"];
    ensure(
        keep_default["is_base"] == true && keep_default["note"].is_null(),
        format!("updating the current default keeps is_base true: {keep_default_preview}"),
    )?;
    let kept_default = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.language.save",
        json!({"code": "de", "name": "Deutsch", "is_base": false}),
    )
    .await?;
    ensure(
        kept_default["is_base"] == true,
        "saving the current default with is_base false leaves it as the default",
    )?;
    let languages = read(
        db,
        &registry,
        &manager,
        "core.knowledge.language.list",
        json!({}),
    )
    .await?;
    ensure(
        languages["languages"].as_array().is_some_and(|rows| {
            rows.len() == 1 && rows[0]["code"] == "de" && rows[0]["is_base"] == true
        }),
        format!("language list keeps the first language as the default: {languages}"),
    )?;

    // Multilingual stemming (German) and language fallback (`ms` -> `en`).
    for (code, name) in [
        ("en", "English"),
        ("de", "Deutsch"),
        ("de-AT", "Deutsch (Österreich)"),
        ("ms", "Bahasa Melayu"),
    ] {
        write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.language.save",
            json!({"code": code, "name": name}),
        )
        .await?;
    }
    let default_language = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.language.save",
        json!({"code": "en", "is_base": true}),
    )
    .await?;
    ensure(
        default_language["name"] == "English" && default_language["is_base"] == true,
        "making an existing language the default keeps its configured name",
    )?;
    write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Lieferung in Österreich",
            "summary": "So verfolgen Sie Ihre Lieferung.",
            "body_markdown": "Öffnen Sie die Versandbestätigung und wählen Sie die Sendungsnummer.",
            "audience": "external",
            "language": "de-AT",
            "publish": true
        }),
    )
    .await?;
    write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Rechnungen und Zahlungsziele",
            "summary": "Alle Rechnungen sind innerhalb von dreissig Tagen zahlbar.",
            "body_markdown": "## Zahlungsfrist\n\nKunden begleichen offene Rechnungen per Bankueberweisung.",
            "audience": "external",
            "language": "de",
            "publish": true
        }),
    )
    .await?;
    let de_ask = read(
        db,
        &registry,
        &manager,
        "core.knowledge.ask",
        json!({"text": "Rechnung Zahlungsfrist", "audience": "external", "language": "de"}),
    )
    .await?;
    ensure(
        de_ask["answer"] == "grounded",
        "German stemmer matches Rechnungen from Rechnung",
    )?;

    let fallback_ask = read(
        db,
        &registry,
        &manager,
        "core.knowledge.ask",
        json!({
            "text": "portal password reset link",
            "audience": "external",
            "language": "ms",
            "fallback": true
        }),
    )
    .await?;
    ensure(
        fallback_ask["answer"] == "grounded" && fallback_ask["fallback_language"] == "en",
        "language fallback answers from base language en when ms has no match",
    )?;

    // Domain bot `core.knowledge.customer.ask`: system principal sees ONLY `external`, never `internal` or `partner`; staff is refused.
    let staff_bot_attempt = registry
        .read(
            db,
            &manager,
            "core.knowledge.customer.ask",
            &json!({"text": "portal password reset"}),
        )
        .await;
    ensure(
        staff_bot_attempt.is_err(),
        "staff user must be refused on core.knowledge.customer.ask",
    )?;

    let bot_scope = {
        let client = db.get().await?;
        let sys = SystemScope::rehydrate(&**client, manager.tenant(), Some(BOT_PRINCIPAL)).await?;
        auth.for_system(&**client, &sys).await?
    };
    let bot_ext = read(
        db,
        &registry,
        &bot_scope,
        "core.knowledge.customer.ask",
        json!({"text": "forgot portal password reset email"}),
    )
    .await?;
    ensure(
        bot_ext["answer"] == "grounded"
            && bot_ext["passages"][0]["url"]
                == format!(
                    "/portal/help/articles/{}",
                    bot_ext["passages"][0]["article_id"]
                ),
        "bot principal reads external help",
    )?;

    for forbidden_query in [
        "16 weeks paid parental leave",
        "mfa-reset recovery command",
        "Gold resellers 28 percent wholesale margin",
    ] {
        let bot_leak = read(
            db,
            &registry,
            &bot_scope,
            "core.knowledge.customer.ask",
            json!({"text": forbidden_query}),
        )
        .await?;
        ensure(
            bot_leak["answer"] == "no_answer",
            format!(
                "customer.ask must never leak internal or partner content for '{forbidden_query}'"
            ),
        )?;
    }
    let bot_general_refused = registry
        .read(
            db,
            &bot_scope,
            "core.knowledge.ask",
            &json!({"text": "portal password"}),
        )
        .await;
    ensure(
        bot_general_refused.is_err(),
        "bot principal without core.knowledge.view is refused on staff core.knowledge.ask",
    )?;

    // 3. `article.get` (`outline_only` & `sections`), `file.read`, `replace_section` patch, and `citations.check`.
    let outline_get = read(
        db,
        &registry,
        &manager,
        "core.knowledge.article.get",
        json!({"article_id": playbook_id, "outline_only": true}),
    )
    .await?;
    ensure(
        outline_get["body_markdown"] == ""
            && outline_get["outline"]
                .as_array()
                .is_some_and(|o| o.len() == 2),
        "outline_only omits body_markdown and returns 2 headings",
    )?;
    let attached_public_id = outline_get["files"][0]["public_id"]
        .as_str()
        .ok_or("attachment public_id")?
        .to_owned();

    let sec_get = read(
        db,
        &registry,
        &manager,
        "core.knowledge.article.get",
        json!({"article_id": playbook_id, "sections": ["reset-two-factor-code"]}),
    )
    .await?;
    ensure(
        sec_get["body_markdown"] == ""
            && sec_get["sections"][0]["markdown"]
                .as_str()
                .is_some_and(|m| {
                    m.contains("bilibi-admin mfa-reset")
                        && !m.contains("Confirm two recent invoice")
                }),
        "sections slice returns only requested heading section",
    )?;

    let read_file_out = read(
        db,
        &registry,
        &manager,
        "core.knowledge.file.read",
        json!({"revision_id": playbook_rev1_id, "public_id": attached_public_id}),
    )
    .await?;
    ensure(
        read_file_out["encoding"] == "utf-8"
            && read_file_out["content"].as_str() == Some(std::str::from_utf8(checklist_bytes)?),
        "core.knowledge.file.read returns clean UTF-8 attachment inline",
    )?;
    let cross_tenant_file = registry
        .read(
            db,
            &other_tenant_mgr,
            "core.knowledge.file.read",
            &json!({"revision_id": playbook_rev1_id, "public_id": attached_public_id}),
        )
        .await;
    ensure(
        cross_tenant_file.is_err(),
        "cross-tenant file.read is refused",
    )?;

    // Patch 1 section of the live published playbook via `replace_section` + `publish: true`.
    let current_ver = outline_get["version"].as_i64().ok_or("playbook version")?;
    let patched = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.save",
        json!({
            "article_id": playbook_id,
            "revision_id":playbook_rev1_id,
            "version": current_ver,
            "replace_section": {
                "slug": "reset-two-factor-code",
                "markdown": "## Reset two-factor code\n\nUse the updated hardware-key recovery command:\n\n```sh\nbilibi-admin mfa-reset --hardware-key --account user@acme.test\n```"
            },
            "publish": true
        }),
    )
    .await?;
    let playbook_rev2_id = patched["revision_id"].as_i64().ok_or("rev2 id")?;
    ensure(
        patched["number"] == 2 && patched["status"] == "published",
        "save with replace_section + publish:true auto-forks and publishes revision 2",
    )?;

    let stale_save=write(db,&plans,&app,&mgr_tok,&manager,"core.knowledge.article.save",
        json!({"article_id":playbook_id,"revision_id":playbook_rev1_id,"version":current_ver,"body_markdown":"Old edit","publish":true})).await;
    ensure(
        stale_save.is_err()
            && knowledge
                .revision(db, &manager, playbook_id, None)
                .await?
                .id
                == playbook_rev2_id,
        "the first publication wins even when the next revision has the same version",
    )?;
    let rev2_slug_cite =
        format!("knowledge:{playbook_id}@{playbook_rev2_id}#reset-two-factor-code");
    let rev2_legacy_span = Citation {
        article_id: playbook_id,
        revision_id: playbook_rev2_id,
        revision_number: 2,
        position: 0,
        slug: String::new(),
        start: 0,
        end: 10,
    }
    .key();
    let cite_check = read(
        db,
        &registry,
        &manager,
        "core.knowledge.citations.check",
        json!({
            "citations": [rev1_citation_key, rev2_slug_cite, rev2_legacy_span],
            "audience": "internal"
        }),
    )
    .await?;
    let cites = cite_check["citations"]
        .as_array()
        .ok_or("checked citations")?;
    ensure(
        cites[0]["status"] == "superseded" && cites[0]["superseded_by_number"] == 2,
        "revision 1 citation reports superseded by revision 2",
    )?;
    ensure(
        cites[1]["status"] == "current",
        "revision 2 slug citation reports current",
    )?;
    ensure(
        cites[2]["status"] == "current",
        "legacy #start-end citation reports current",
    )?;

    let long_body = format!(
        "{}\n\nStore the opaline compass in the east cabinet.",
        "Storage details. ".repeat(155)
    );
    let guide = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({"title":"Inventory reference","body_markdown":long_body,"publish":true}),
    )
    .await?;
    let answer = read(
        db,
        &registry,
        &manager,
        "core.knowledge.ask",
        json!({"text":"opaline compass","audience":"internal","floor":20}),
    )
    .await?;
    let hit = answer["passages"]
        .as_array()
        .and_then(|xs| {
            xs.iter().find(|p| {
                p["article_id"] == guide["article_id"]
                    && p["body"]
                        .as_str()
                        .is_some_and(|s| s.contains("opaline compass"))
            })
        })
        .ok_or("late introduction hit")?;
    ensure(
        hit["citation_key"]
            .as_str()
            .is_some_and(|key| key.contains("#introduction:")),
        "intro spans cannot collide with numeric headings",
    )?;
    let cited = json!({"citations":[hit["citation_key"]]});
    let check = read(
        db,
        &registry,
        &manager,
        "core.knowledge.citations.check",
        cited.clone(),
    )
    .await?;
    ensure(
        check["citations"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("opaline compass")),
        "a long introduction retains the cited passage",
    )?;
    let expired = write(db,&plans,&app,&mgr_tok,&manager,"core.knowledge.article.transition",
        json!({"article_id":guide["article_id"],"revision_id":guide["revision_id"],"version":guide["version"],"to":"unpublish"})).await?;
    let reopened = write(db,&plans,&app,&mgr_tok,&manager,"core.knowledge.article.transition",
        json!({"article_id":guide["article_id"],"revision_id":expired["revision_id"],"version":expired["version"],"to":"draft"})).await?;
    ensure(
        reopened["revision_id"] != guide["revision_id"] && reopened["status"] == "draft",
        "reopening preserves the original revision",
    )?;
    write(db,&plans,&app,&mgr_tok,&manager,"core.knowledge.article.save",
        json!({"article_id":guide["article_id"],"revision_id":reopened["revision_id"],"version":reopened["version"],"body_markdown":"Use the west cabinet.","publish":true})).await?;
    let old = read(
        db,
        &registry,
        &manager,
        "core.knowledge.citations.check",
        cited,
    )
    .await?;
    ensure(
        old["citations"][0]["status"] == "superseded"
            && old["citations"][0]["text"] == check["citations"][0]["text"],
        "publication leaves old cited words intact",
    )?;

    // Prove duplicate-heading slug disambiguation, digit/Unicode slugs, unmatched slug withdrawal,
    // future publish_at preview ("approved"), and unpublishing a live article while a newer draft exists.
    let slug_edge = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Annual tariff & overtime reference",
            "summary": "Reference bands across fiscal years.",
            "body_markdown": "Use the latest tariff bands.\n\n## Reset\n\nFirst band.\n\n## Reset 2\n\nSecond band.\n\n## Reset\n\nThird band.\n\n## 2024-2025\n\nFiscal year schedule.\n\n## Überstunden\n\nEvening overtime allowance.",
            "audience": "internal",
            "publish": true
        }),
    )
    .await?;
    let edge_art_id = slug_edge["article_id"].as_i64().ok_or("edge article_id")?;
    let edge_rev1_id = slug_edge["revision_id"].as_i64().ok_or("edge rev1_id")?;
    let edge_ver1 = slug_edge["version"].as_i64().ok_or("edge ver1")?;
    let edge_outline = read(
        db,
        &registry,
        &manager,
        "core.knowledge.article.get",
        json!({"article_id": edge_art_id, "outline_only": true}),
    )
    .await?;
    let edge_slugs: Vec<&str> = edge_outline["outline"]
        .as_array()
        .ok_or("edge outline")?
        .iter()
        .filter_map(|s| s["slug"].as_str())
        .collect();
    ensure(
        edge_slugs == ["reset", "reset-2", "reset-3", "2024-2025", "überstunden"],
        format!("heading slugs disambiguated cleanly: {edge_slugs:?}"),
    )?;
    let edge_cites = read(
        db,
        &registry,
        &manager,
        "core.knowledge.citations.check",
        json!({
            "citations": [
                format!("knowledge:{edge_art_id}@{edge_rev1_id}#2024-2025"),
                format!("knowledge:{edge_art_id}@{edge_rev1_id}#überstunden"),
                format!("knowledge:{edge_art_id}@{edge_rev1_id}#missing-section"),
                format!("knowledge:{edge_art_id}@{edge_rev1_id}#introduction")
            ],
            "audience": "internal"
        }),
    )
    .await?;
    ensure(
        edge_cites["citations"][0]["status"] == "current"
            && edge_cites["citations"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("Fiscal year schedule")),
        "digit heading slug #2024-2025 resolves heading ahead of character span",
    )?;
    ensure(
        edge_cites["citations"][1]["status"] == "current"
            && edge_cites["citations"][1]["text"]
                .as_str()
                .is_some_and(|t| t.contains("Evening overtime")),
        "Unicode heading slug #überstunden round-trips through citations.check",
    )?;
    ensure(
        edge_cites["citations"][2]["status"] == "withdrawn",
        "unmatched heading slug #missing-section reports withdrawn rather than summary",
    )?;

    let future_iso = (jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24)).to_string();
    let future_preview = plans
        .preview(
            db,
            &mgr_browser,
            &[PlannedOperation {
                key: "core.knowledge.article.create".into(),
                input: json!({
                    "title": "Scheduled announcement",
                    "body_markdown": "Embargoed until tomorrow.",
                    "audience": "internal",
                    "publish_at": future_iso,
                    "publish": true
                }),
            }],
        )
        .await?;
    ensure(
        future_preview["valid"] == true
            && future_preview["results"][0]["preview"]["result"]["target_status"] == "approved",
        format!("future publish_at preview reports target_status=approved: {future_preview}"),
    )?;

    // Fork a draft rev 2 on top of live rev 1, then unpublish -> live rev 1 expires cleanly!
    let edge_draft = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.save",
        json!({
            "article_id": edge_art_id,
            "revision_id":edge_rev1_id,
            "version": edge_ver1,
            "summary": "Work-in-progress next year draft.",
            "publish": false
        }),
    )
    .await?;
    let unpub = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.transition",
        json!({
            "article_id": edge_art_id,
            "version": edge_ver1, "revision_id": edge_rev1_id,
            "to": "unpublish"
        }),
    )
    .await?;
    ensure(
        unpub["status"] == "draft" && unpub["published_revision_id"].is_null(),
        format!("unpublish clears published_revision_id while keeping active draft: {unpub}"),
    )?;
    let expired_rev1 = knowledge
        .revision(db, &manager, edge_art_id, Some(1))
        .await?;
    ensure(
        expired_rev1.status == "expired",
        "unpublish transitioned live published revision 1 to expired",
    )?;

    // 4. Optional company approval: publish a rule, route without hand-picked approver_id, auto-publish on approve, then withdraw.
    println!("== 4. optional company approval");
    let primary_company: i64 = {
        let client = db.get().await?;
        app.services
            .get::<bilibi_tenancy::PartyProofs>("base/tenancy.parties")?
            .primary_organisation(&**client, &manager)
            .await?
            .ok_or("primary company")?
            .get()
    };
    let policy_json = serde_json::to_string(&ApprovalPolicy {
        stages: vec![ApprovalStage {
            key: "review".into(),
            label: "Editorial review".into(),
            mode: ApprovalMode::Any,
            seats: vec![ApprovalSeat {
                key: "reviewer".into(),
                label: "Policy approver".into(),
                capability: APPROVE.into(),
                selector: ApprovalSelector::Capability,
                delegation: false,
                reminder_hours: None,
                escalation_hours: None,
                escalation: None,
            }],
        }],
        rules: vec![],
        distinct_stages: false,
        approval_reason: false,
        allow_preparer: true,
    })?;
    write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.review.rules",
        json!({
            "company": primary_company,
            "expected": 0,
            "reason": "Require review before publishing policy updates",
            "policy": policy_json
        }),
    )
    .await?;

    let governed = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Expense reimbursement policy",
            "summary": "Submit meal and travel receipts within 30 days of travel.",
            "body_markdown": "## Meal allowance\n\nDaily meal receipts up to 60 MYR qualify.",
            "audience": "internal",
            "publish_on_approve": true,
            "publish": true
        }),
    )
    .await?;
    let governed_article_id = governed["article_id"]
        .as_i64()
        .ok_or("governed article_id")?;
    let governed_rev_id = governed["revision_id"].as_i64().ok_or("governed rev_id")?;
    ensure(
        governed["status"] == "in_review",
        "active company approval rule routes publish:true to in_review without approver_id",
    )?;

    let (review_round_id, request_id): (i64, i64) = {
        let client = db.get().await?;
        let r = client
            .query_one(
                "SELECT id, request_id FROM core_knowledge_reviews \
                 WHERE tenant_id=$1 AND revision_id=$2 AND status='awaiting'",
                &[&manager.tenant(), &governed_rev_id],
            )
            .await?;
        (r.get(0), r.get(1))
    };
    let detail = workflow.approval_detail(db, &manager, request_id).await?;
    let approval = workflow
        .approval_history(db, &manager, request_id, 0, 1)
        .await?;
    ensure(
        approval.owner_url
            == format!("/knowledge/articles/{governed_article_id}?revision={governed_rev_id}"),
        "the approval points at the submitted revision",
    )?;
    let review_pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("core/knowledge.pages")?;
    let review_page = review_pages
        .0
        .render(PageRequest {
            db,
            scope: Some(&manager),
            operation: "article",
            path: &HashMap::from([("id".into(), governed_article_id.to_string())]),
            query: &HashMap::from([("revision".into(), governed_rev_id.to_string())]),
            body: &[],
            framed: false,
        })
        .await?;
    ensure(
        review_page.html.contains("Daily meal receipts"),
        "reviewers can open the text from Approvals",
    )?;
    let mut vote = ActionRequest::new(
        "core.knowledge.review.decide",
        "knowledge-walkthrough:decide:1",
        detail.subject_version,
    );
    vote.payload = json!({
        "request": request_id,
        "stage": "review",
        "seat": "reviewer",
        "version": detail.request.version,
        "routing_version": detail.request.routing_version,
        "approve": true,
        "reason": "Checked against finance policy",
        "input": {}
    });
    let decided = workflow
        .execute_action(db, &manager, "core.knowledge.review", review_round_id, vote)
        .await?;
    ensure(decided.outcome == "approved", "approval decision succeeded")?;

    let after_approve = knowledge
        .revision(db, &manager, governed_article_id, None)
        .await?;
    ensure(
        after_approve.status == "published",
        "publish_on_approve automatically published and indexed on final approval",
    )?;
    let expense_ask = read(
        db,
        &registry,
        &manager,
        "core.knowledge.ask",
        json!({"text": "meal receipts within 30 days", "audience": "internal"}),
    )
    .await?;
    ensure(
        expense_ask["answer"] == "grounded",
        "auto-published article is immediately indexed",
    )?;

    // Withdraw the company rule and verify direct 1-write publishing works again.
    let (actual_policy_id, _) = workflow
        .approval_policy(db, &manager, "core.knowledge.approval", primary_company)
        .await?;
    write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.review.rules",
        json!({
            "company": primary_company,
            "expected": actual_policy_id,
            "withdraw": true,
            "reason": "Return to direct publishing"
        }),
    )
    .await?;

    // An author chose review before the rule was withdrawn. None of the
    // three entry points may silently turn that choice into publication.
    let pending = json!({"article_id":edge_art_id, "revision_id":edge_draft["revision_id"],"version":edge_draft["version"]});
    for (operation, mut input) in [
        (
            "core.knowledge.article.create",
            json!({"title":"Pending changes","audience":"external","submit_for_review":true}),
        ),
        ("core.knowledge.article.save", pending.clone()),
        ("core.knowledge.article.transition", pending.clone()),
    ] {
        if operation.ends_with(".transition") {
            input["to"] = json!("in_review");
        }
        if operation.ends_with(".save") {
            input["submit_for_review"] = json!(true);
            input["summary"] = json!("Needs review");
        }
        ensure(
            write(db, &plans, &app, &mgr_tok, &manager, operation, input)
                .await
                .is_err(),
            "review must require a current rule",
        )?;
    }
    let mut scheduled_input = pending;
    scheduled_input["publish"] = json!(true);
    scheduled_input["publish_at"] = json!(future_iso);
    let scheduled = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.save",
        scheduled_input,
    )
    .await?;
    ensure(
        scheduled["status"] == "approved",
        "a future revision stays scheduled",
    )?;
    let duplicate = write(db,&plans,&app,&mgr_tok,&manager,"core.knowledge.article.transition",
        json!({"article_id":edge_art_id,"to":"unpublish","revision_id":scheduled["revision_id"],"version":scheduled["version"]})).await;
    ensure(
        duplicate.is_err()
            && knowledge
                .revision(db, &manager, edge_art_id, None)
                .await?
                .status
                == "approved",
        "unpublish never cancels the scheduled replacement",
    )?;

    // 5. Related-record links, stranded-draft manager recovery & PortalScope isolation.
    println!("== 5. record links, stranded draft & portal external isolation");
    let linked_articles = knowledge
        .articles_for_record(
            db,
            &manager,
            &Reference::new("person", linked_person_id.to_string()),
        )
        .await?;
    ensure(
        linked_articles.iter().any(|r| r.article_id == warehouse_id),
        "articles_for_record finds article linked in $ref multi-step plan",
    )?;

    let linked_person = json!({"kind": "person", "id": linked_person_id.to_string()});
    let original_link = knowledge
        .links_for_article(db, &manager, warehouse_id)
        .await?
        .into_iter()
        .find(|link| link.record.kind == "person" && link.record.id == linked_person_id.to_string())
        .ok_or("warehouse person link")?;
    {
        use bilibi_database::Error::Forbidden;
        use bilibi_knowledge::{CreateArticleInput, Draft, UnlinkTarget};
        let mut tx = boundary
            .begin(
                db.get_mut().await?,
                manager.mutation_context("walkthrough.link_guard"),
            )
            .await?;
        let record = &original_link.record;
        let target = UnlinkTarget::LinkId(original_link.id);
        knowledge
            .preview_unlink_record(tx.sql(), &manager, warehouse_id, &target)
            .await?;
        // Revoke write access inside this transaction while preserving read access.
        tx.sql()
            .execute(
                "DELETE FROM walkthrough_link_writers WHERE tenant_id=$1 AND person_id=$2",
                &[&manager.tenant(), &linked_person_id],
            )
            .await?;
        let create = CreateArticleInput {
            draft: Draft {
                title: "Restricted link".into(),
                body_markdown: "Instructions".into(),
                ..Default::default()
            },
            links: vec![record.clone()],
            ..Default::default()
        };
        ensure(
            matches!(
                knowledge
                    .preview_create_article(tx.sql(), &manager, &create)
                    .await,
                Err(Forbidden)
            ) && matches!(
                knowledge
                    .preview_link_record(tx.sql(), &manager, external_id, record)
                    .await,
                Err(Forbidden)
            ) && matches!(
                knowledge
                    .link_record(&mut tx, &manager, external_id, record)
                    .await,
                Err(Forbidden)
            ) && matches!(
                knowledge
                    .preview_unlink_record(
                        tx.sql(),
                        &manager,
                        warehouse_id,
                        &UnlinkTarget::Record(record.clone())
                    )
                    .await,
                Err(Forbidden)
            ) && matches!(
                knowledge
                    .unlink_record(&mut tx, &manager, warehouse_id, &target)
                    .await,
                Err(Forbidden)
            ),
            "record guard denies inline links, link and unlink on transaction-local revocation",
        )?;
        let create_from_record = CreateArticleInput {
            source: Some(record.clone()),
            links: Vec::new(),
            ..create
        };
        ensure(
            matches!(
                knowledge
                    .preview_create_article(tx.sql(), &manager, &create_from_record)
                    .await,
                Err(Forbidden)
            ) && matches!(
                knowledge
                    .draft_from(
                        &mut tx,
                        &manager,
                        record.clone(),
                        "Receiving instructions",
                        "Instructions",
                    )
                    .await,
                Err(Forbidden)
            ),
            "record guard denies source-only creation in preview and commit",
        )?;

        let survivor_id: i64 = tx
            .sql()
            .query_one(
                "INSERT INTO persons(tenant_id, code, name, kind) \
                 VALUES ($1, 'receiving_contact', 'Receiving Contact', 'human') RETURNING id",
                &[&manager.tenant()],
            )
            .await?
            .get(0);
        let survivor = Reference::new("person", survivor_id.to_string());
        let records = app
            .services
            .get::<bilibi_base::records::Records>(bilibi_base::records::SERVICE)?;
        records
            .redirect(&mut tx, &manager, &record.kind, &record.id, &survivor.id)
            .await?;
        tx.sql()
            .execute(
                "INSERT INTO walkthrough_link_writers(tenant_id,person_id,user_id) VALUES ($1,$2,$3)",
                &[&manager.tenant(), &survivor_id, &manager.user()],
            )
            .await?;
        let created = knowledge
            .draft_from(
                &mut tx,
                &manager,
                record.clone(),
                "Receiving instructions",
                "Instructions",
            )
            .await?;
        ensure(
            created.source.as_ref() == Some(&survivor),
            "creating from a merged source stores its writable survivor",
        )?;
        let survivor_link = knowledge
            .link_record(&mut tx, &manager, warehouse_id, &survivor)
            .await?;
        let stored_target = UnlinkTarget::Record(record.clone());
        let preview = knowledge
            .preview_unlink_record(tx.sql(), &manager, warehouse_id, &stored_target)
            .await?;
        let removed = knowledge
            .unlink_record(&mut tx, &manager, warehouse_id, &target)
            .await?;
        ensure(
            preview.id == original_link.id
                && removed == *record
                && matches!(
                    knowledge
                        .preview_unlink_record(tx.sql(), &manager, warehouse_id, &stored_target)
                        .await,
                    Err(bilibi_database::Error::NotFound)
                )
                && knowledge
                    .preview_unlink_record(
                        tx.sql(),
                        &manager,
                        warehouse_id,
                        &UnlinkTarget::LinkId(survivor_link.id),
                    )
                    .await?
                    .record
                    == survivor,
            "unlink checks the writable survivor and removes only the predecessor link",
        )?;
        tx.rollback().await?;
    }
    write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.unlink",
        json!({"article_id": warehouse_id, "record": linked_person}),
    )
    .await?;
    let replacement = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.link",
        json!({"article_id": warehouse_id, "record": linked_person}),
    )
    .await?;
    let stale_unlink = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.unlink",
        json!({"article_id": warehouse_id, "link_id": original_link.id}),
    )
    .await;
    let current_links = knowledge
        .links_for_article(db, &manager, warehouse_id)
        .await?;
    ensure(
        stale_unlink.is_err()
            && current_links
                .iter()
                .any(|link| replacement["id"].as_i64() == Some(link.id)),
        "a stale unlink leaves the replacement link to the same person in place",
    )?;

    let product = write(
        db,
        &plans,
        &app,
        &admin_tok,
        &admin,
        "core.product.create",
        json!({"name": "Walkthrough packing tape", "kind": "goods", "base_unit": "roll"}),
    )
    .await?;
    let product_id = product["id"].as_i64().ok_or("product ID")?;
    let product_ref = json!({"kind": "product", "id": product_id.to_string()});
    use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};

    let staff_pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("core/knowledge.pages")?;
    let warehouse_path = std::collections::HashMap::from([("id".into(), warehouse_id.to_string())]);
    let mut warehouse_page = staff_pages
        .0
        .mount(PageRequest {
            db,
            scope: Some(&admin),
            operation: "article",
            path: &warehouse_path,
            query: &Default::default(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("warehouse page state")?;
    let search = json!({
        "type": "search_records",
        "related[record_search]": "packing tape",
    });
    let result = warehouse_page
        .update(LiveRequest {
            db,
            scope: &admin,
            credential: &admin_tok,
            input: LiveInput::Event(&search),
        })
        .await?;
    let product_option = format!("product:{product_id}");
    ensure(
        result.html.contains("Walkthrough packing tape") && result.html.contains(&product_option),
        "the active product appears as a related-record picker option",
    )?;

    let product_link = write(
        db,
        &plans,
        &app,
        &admin_tok,
        &admin,
        "core.knowledge.article.link",
        json!({"article_id": warehouse_id, "record": product_ref}),
    )
    .await?;
    write(
        db,
        &plans,
        &app,
        &admin_tok,
        &admin,
        "core.product.update",
        json!({"id": product_id, "version": product["version"], "patch": {"status": "retired"}}),
    )
    .await?;
    let unlinked = write(
        db,
        &plans,
        &app,
        &admin_tok,
        &admin,
        "core.knowledge.article.unlink",
        json!({"article_id": warehouse_id, "link_id": product_link["id"]}),
    )
    .await?;
    ensure(
        unlinked["unlinked"] == product_ref
            && knowledge
                .links_for_article(db, &admin, warehouse_id)
                .await?
                .iter()
                .all(|link| Some(link.id) != product_link["id"].as_i64()),
        "a stored link to a readable retired product can be removed by its ID",
    )?;

    let refreshed = warehouse_page
        .update(LiveRequest {
            db,
            scope: &admin,
            credential: &admin_tok,
            input: LiveInput::Refresh,
        })
        .await?;
    ensure(
        !refreshed.html.contains("Walkthrough packing tape")
            && !refreshed.html.contains(&product_option),
        "refresh drops the cached picker label and ID after product retirement",
    )?;

    // Two staff colleagues without `core.knowledge.manage` (`staff@example.test` and `contractor@example.test`).
    let (author_a, author_a_tok) = login(db, &app, "staff@example.test").await?;
    let (author_b, author_b_tok) = login(db, &app, "contractor@example.test").await?;
    let stranded = write(
        db,
        &plans,
        &app,
        &author_a_tok,
        &author_a,
        "core.knowledge.article.create",
        json!({
            "title": "Stranded draft from departed author",
            "body_markdown": "Draft left unfinished.",
            "audience": "internal",
            "publish": false
        }),
    )
    .await?;
    let stranded_id = stranded["article_id"].as_i64().ok_or("stranded id")?;
    let stranded_ver = stranded["version"].as_i64().ok_or("stranded ver")?;
    let peer_delete = write(
        db,
        &plans,
        &app,
        &author_b_tok,
        &author_b,
        "core.knowledge.article.delete",
        json!({"article_id": stranded_id,"revision_id":stranded["revision_id"], "version": stranded_ver}),
    )
    .await;
    ensure(
        peer_delete.is_err(),
        "peer author without core.knowledge.manage cannot delete another author's draft",
    )?;
    write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.delete",
        json!({"article_id": stranded_id,"revision_id":stranded["revision_id"], "version": stranded_ver}),
    )
    .await?;

    // Portal customer isolation: sees ONLY `external`, never `internal` or `partner`, and honours `knowledge.portal_enabled`.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                manager.mutation_context("walkthrough.seed_customer"),
            )
            .await?;
        let person = PersonId::new(linked_person_id).map_err(|_| "person id")?;
        let uid = app
            .user
            .create_customer_in(
                &mut tx,
                &bilibi_core::user::NewCustomer {
                    name: "Portal Reader",
                    email: "portal-reader@example.test",
                    password: bilibi_walkthrough_fixture::PASSWORD,
                    person,
                    affiliation: None,
                },
            )
            .await
            .map_err(|e| format!("create_customer_in: {e:?}"))?;
        let sealed = PortalScope::seal(
            auth.authenticate(tx.sql(), manager.tenant(), uid, String::new())
                .await?,
        )?;
        grants
            .assign_portal_role_in(&mut tx, &sealed, bilibi_portal::PORTAL_ROLE)
            .await?;
        tx.commit().await?;
    }
    let portal_login = app
        .user
        .portal_login(
            db,
            manager.tenant(),
            "portal-reader@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await
        .map_err(|e| format!("portal_login: {e:?}"))?;
    let portal_customer = app.security.guard_portal(db, &portal_login.token).await?;
    ensure(
        {
            let client = db.get().await?;
            bilibi_authz::holds_proof(&**client, portal_customer.scope(), PORTAL_VIEW).await?
        },
        "portal_customer role holds portal.knowledge.view",
    )?;

    let ext_article = knowledge
        .portal_article(db, &portal_customer, external_id)
        .await?;
    knowledge
        .portal_rate(
            db,
            &portal_customer,
            external_id,
            Some(ext_article.revision_id),
            Some(true),
        )
        .await?;
    let portal_found = knowledge
        .portal_search(db, &portal_customer, &CustomerQuery::default())
        .await?;
    ensure(
        portal_found
            .articles
            .iter()
            .any(|a| a.article_id == external_id)
            && !portal_found
                .articles
                .iter()
                .any(|a| a.article_id == playbook_id || a.article_id == partner_article_id),
        "portal_search exposes external articles only, never internal or partner",
    )?;
    ensure(
        portal_found
            .articles
            .iter()
            .take(2)
            .map(|a| a.language.as_str())
            .eq(["de-AT", "de"])
            && portal_found.articles.iter().any(|a| a.language == "en"),
        "the invalid preference is skipped and German ranks ahead of upvoted English",
    )?;
    let english = knowledge
        .portal_search(
            db,
            &portal_customer,
            &CustomerQuery {
                language: Some("en".into()),
                ..CustomerQuery::default()
            },
        )
        .await?;
    ensure(
        !english.articles.is_empty() && english.articles.iter().all(|a| a.language == "en"),
        "an explicit language wins",
    )?;
    for (term, visible) in [
        ("passphrase", false),
        ("credentials", false),
        ("inbox", true),
        ("choose a new password", true),
        ("inbox -credentials", true),
    ] {
        let hits = knowledge
            .portal_search(
                db,
                &portal_customer,
                &CustomerQuery {
                    text: term.to_owned(),
                    ..CustomerQuery::default()
                },
            )
            .await?;
        ensure(
            hits.articles.iter().any(|a| a.article_id == external_id) == visible,
            format!("Help matches only customer article text for {term}"),
        )?;
    }
    ensure(
        knowledge
            .portal_article(db, &portal_customer, partner_article_id)
            .await
            .is_err(),
        "partner article stays staff-only and refuses PortalScope reader",
    )?;
    let media = app
        .services
        .get::<bilibi_media::Media>("base/media.store")?;
    ensure(
        ext_article.files.len() == 1
            && ext_article.files[0].name == "portal-guide.txt"
            && portal_found
                .articles
                .iter()
                .any(|a| a.article_id == external_id && a.files == ext_article.files)
            && matches!(
                knowledge
                    .open_portal_file(db, &portal_customer, external_id, &staff_file)
                    .await,
                Err(bilibi_database::Error::NotFound)
            )
            && media
                .inspect_readable_attachment(
                    &**db.get().await?,
                    portal_customer.scope(),
                    &staff_file,
                )
                .await
                .is_err(),
        "portal article, search, direct download and Media exclude staff-only files",
    )?;
    let _portal_stream = knowledge
        .open_portal_file(
            db,
            &portal_customer,
            external_id,
            &ext_article.files[0].public_id,
        )
        .await?;
    knowledge
        .portal_record_view(db, &portal_customer, external_id, ext_article.revision_id)
        .await?;

    knowledge
        .portal_record_view(db, &portal_customer, external_id, ext_article.revision_id)
        .await?;
    knowledge
        .portal_record_view(db, &portal_customer, external_id, -1)
        .await?;
    ensure(
        search_count(db, &portal_customer).await? == 0
            && knowledge
                .rating(db, &manager, external_id)
                .await?
                .view_count
                == 1,
        "direct searches record no activity and repeat or stale visits add no daily views",
    )?;

    // Turn `knowledge.portal_enabled` off and verify portal reads answer NotFound, then restore it.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                manager.mutation_context("walkthrough.portal_toggle"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &manager,
                SettingTarget::Tenant,
                PORTAL_ENABLED,
                json!(false),
            )
            .await?;
        tx.commit().await?;
    }
    ensure(
        knowledge
            .portal_article(db, &portal_customer, external_id)
            .await
            .is_err(),
        "turning knowledge.portal_enabled off hides portal help",
    )?;
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                manager.mutation_context("walkthrough.portal_reenable"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &manager,
                SettingTarget::Tenant,
                PORTAL_ENABLED,
                json!(true),
            )
            .await?;
        tx.commit().await?;
    }

    // 5b. Staff web pages, global `/` search, `PageContracts` file uploads, and signed-in portal help.
    println!("== 5b. web pages, global search, PageContracts file uploads, and portal help");
    {
        use bilibi_agent_api::{
            page::{Call as PageCall, PageContracts},
            ContractFileRef,
        };
        use bilibi_ui::{
            download::DownloadService,
            page::{LiveInput, LiveRequest, PageRequest, PageService},
        };

        let global_search = app
            .services
            .get::<bilibi_search::Search>(bilibi_search::SERVICE)?;
        let search_found = global_search.suggest(db, &manager, "recovery").await?;
        let expected_href = format!("/knowledge/articles/{playbook_id}");
        ensure(
            search_found
                .hits
                .iter()
                .any(|h| h.kind.id == "core_knowledge_articles" && h.href == expected_href),
            "global `/` search finds published knowledge articles with /knowledge/articles/{id} link",
        )?;

        let page_contracts = app
            .services
            .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
        let staged_bytes = b"Browser-uploaded attachment via PageContracts\n";
        let page_call = PageCall {
            scope: &manager,
            credential: &mgr_tok,
            service: "core/knowledge.pages",
            event: "create_article",
            contract: "core.knowledge.article.create",
        };
        let page_created = page_contracts
            .submit_with_files(
                db,
                &page_call,
                json!({
                    "title": "Invoice payment options",
                    "summary": "Pay invoices by bank transfer or card from your customer account.",
                    "body_markdown": "## Payment methods\n\nPay online or by bank transfer.",
                    "audience": "external",
                    "publish": true
                }),
                &[ContractFileRef {
                    filename: "payment-details.txt",
                    bytes: staged_bytes,
                }],
            )
            .await?;
        let page_art_id = page_created["result"]["article_id"]
            .as_i64()
            .ok_or("page_created article_id")?;

        let staff_pages = app
            .services
            .get::<PageService<Scope, bilibi_database::Error>>("core/knowledge.pages")?;
        let empty = HashMap::new();
        let intro_url = edge_cites["citations"][3]["url"]
            .as_str()
            .ok_or("introduction citation URL")?;
        let intro_url = url::Url::parse(&format!("http://localhost{intro_url}"))?;
        let citation_path = ["article", "revision", "start", "end"]
            .into_iter()
            .zip(intro_url.path().split('/').skip(3))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        let intro_query = intro_url.query_pairs().into_owned().collect();
        let mut citation_page = staff_pages
            .0
            .mount(PageRequest {
                db,
                scope: Some(&manager),
                operation: "citation",
                path: &citation_path,
                query: &intro_query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("citation page state")?;
        for (input, expected_query, passage) in [
            (
                LiveInput::Refresh,
                &intro_query,
                "Use the latest tariff bands.",
            ),
            (
                LiveInput::Params(&empty),
                &empty,
                "Reference bands across fiscal years.",
            ),
            (
                LiveInput::Params(&intro_query),
                &intro_query,
                "Use the latest tariff bands.",
            ),
        ] {
            let body = citation_page
                .update(LiveRequest {
                    db,
                    scope: &manager,
                    credential: &mgr_tok,
                    input,
                })
                .await?;
            ensure(
                &body.query == expected_query && body.html.contains(passage),
                format!("citation live address preserves the passage {passage}"),
            )?;
        }

        let tab_question = "How do I redirect a returned parcel?";
        let template_name = "Return parcel instructions";
        write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.gap.record",
            json!({"question": tab_question, "audience": "internal"}),
        )
        .await?;
        let template = write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.template.save",
            json!({"name": template_name, "body_markdown": "## Return steps"}),
        )
        .await?;
        let template_id = template["id"].as_i64().ok_or("template ID")?.to_string();
        let mut articles = staff_pages
            .0
            .mount(PageRequest {
                db,
                scope: Some(&manager),
                operation: "list",
                path: &empty,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("articles page state")?;
        let mut article_path = None;
        for event in [
            json!({"type": "open_create"}),
            json!({"type": "draft_article_change", "article[template_id]": template_id}),
            json!({
                "type": "create_article",
                "article[template_id]": template_id,
                "article[title]": "Return steps without template text",
                "article[body_markdown]": "",
                "article[mode]": "draft"
            }),
        ] {
            let body = articles
                .update(LiveRequest {
                    db,
                    scope: &manager,
                    credential: &mgr_tok,
                    input: LiveInput::Event(&event),
                })
                .await?;
            article_path = body.redirect;
        }
        let draft_id = article_path
            .as_deref()
            .and_then(|path| path.strip_prefix("/knowledge/articles/"))
            .ok_or("created draft address")?
            .parse::<i64>()?;
        let draft = knowledge.revision(db, &manager, draft_id, None).await?;
        ensure(
            draft.draft.body_markdown.is_empty(),
            "the saved draft keeps the cleared body",
        )?;

        let question = "How do I request a refund?\nWhat if the parcel is open?";
        write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.article.save",
            json!({
                "article_id": draft_id,
                "revision_id": draft.id,
                "version": draft.version,
                "questions": [question],
                "tags": ["billing, refunds"]
            }),
        )
        .await?;
        let draft_path = HashMap::from([("id".to_owned(), draft_id.to_string())]);
        let mut editor = staff_pages
            .0
            .mount(PageRequest {
                db,
                scope: Some(&manager),
                operation: "article",
                path: &draft_path,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("article editor state")?;
        editor
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Refresh,
            })
            .await?;
        let quoted_question = r#""How do I request a refund?\nWhat if the parcel is open?""#;
        for (entry, expected) in [
            (quoted_question.to_owned(), vec![question]),
            (
                format!("{quoted_question}\nWhere can I check the status?"),
                vec![question, "Where can I check the status?"],
            ),
        ] {
            let shown = knowledge.revision(db, &manager, draft_id, None).await?;
            for event in [
                json!({"type": "open_edit_body", "key": format!("{}:{}", shown.id, shown.version)}),
                json!({
                    "type": "save_article",
                    "content[body_markdown]": "Keep the receipt.",
                    "content[questions]": entry
                }),
            ] {
                let reply = editor
                    .update(LiveRequest {
                        db,
                        scope: &manager,
                        credential: &mgr_tok,
                        input: LiveInput::Event(&event),
                    })
                    .await?;
                if event["type"] == "open_edit_body" {
                    ensure(
                        reply.html.contains(r"refund?\nWhat if"),
                        "the editor prefills the multiline question on one input line",
                    )?;
                }
            }
            let saved = knowledge.revision(db, &manager, draft_id, None).await?;
            ensure(
                saved.body_markdown == "Keep the receipt." && saved.questions == expected,
                "browser body and question edits keep an API-authored multiline question intact",
            )?;
        }
        let latest = knowledge.revision(db, &manager, draft_id, None).await?;
        let open_tags =
            json!({"type": "edit_tags", "key": format!("{}:{}", latest.id, latest.version)});
        let limit: Vec<Value> = (0..20)
            .map(|n| json!({"type": "tag_create", "query": format!("extra {n}")}))
            .collect();
        for (events, shows, why) in [
            (
                vec![
                    open_tags.clone(),
                    json!({"type": "tag_search", "query": "MF"}),
                ],
                r#"data-label="mfa""#,
                "tag search finds a tag of another article, whatever its capitals",
            ),
            (
                vec![json!({"type": "save_tags"})],
                "Add “MF” or clear it, then save.",
                "text still in the box is not dropped by Save",
            ),
            (
                vec![json!({"type": "tag_create", "query": "x".repeat(51)})],
                "Keep each tag within 50 characters.",
                "a tag that is too long is refused beside the field",
            ),
            (
                limit,
                "Add at most 20 tags to an article.",
                "the twenty-first tag is refused beside the field",
            ),
            (
                vec![
                    json!({"type": "cancel_tags"}),
                    open_tags,
                    json!({"type": "tag_create", "query": " Parcel "}),
                    json!({"type": "tag_create", "query": "PARCEL"}),
                    json!({"type": "tag_pick", "value": "mfa"}),
                    json!({"type": "tag_remove", "value": "mfa"}),
                    json!({"type": "save_tags"}),
                ],
                "billing, refunds · parcel",
                "the saved tags show on the article",
            ),
        ] {
            let mut html = String::new();
            for event in events {
                html = editor
                    .update(LiveRequest {
                        db,
                        scope: &manager,
                        credential: &mgr_tok,
                        input: LiveInput::Event(&event),
                    })
                    .await?
                    .html;
            }
            ensure(html.contains(shows), why)?;
        }
        ensure(
            knowledge.revision(db, &manager, draft_id, None).await?.tags
                == ["billing, refunds", "parcel"],
            "adding a browser tag keeps the API-authored tag with a comma intact",
        )?;
        let open = knowledge.revision(db, &manager, draft_id, None).await?;
        for event in [
            json!({"type": "edit_tags", "key": format!("{}:{}", open.id, open.version)}),
            json!({"type": "tag_create", "query": "late"}),
        ] {
            editor
                .update(LiveRequest {
                    db,
                    scope: &manager,
                    credential: &mgr_tok,
                    input: LiveInput::Event(&event),
                })
                .await?;
        }
        write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.article.save",
            json!({
                "article_id": draft_id,
                "revision_id": open.id,
                "version": open.version,
                "tags": ["billing, refunds", "policy"]
            }),
        )
        .await?;
        let refused = editor
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Event(&json!({"type": "save_tags"})),
            })
            .await?;
        ensure(
            refused.html.contains(bilibi_ui::stale_record())
                && knowledge.revision(db, &manager, draft_id, None).await?.tags
                    == ["billing, refunds", "policy"],
            "saving tags does not replace tags someone else changed meanwhile",
        )?;
        editor
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Event(&json!({"type": "cancel_tags"})),
            })
            .await?;

        let displayed = knowledge.revision(db, &manager, draft_id, None).await?;
        let publish_key = format!("publish:{}:{}", displayed.id, displayed.version);
        let open_editor = json!({
            "type": "open_edit_body",
            "key": format!("{}:{}", displayed.id, displayed.version)
        });
        let before_refresh = editor
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Refresh,
            })
            .await?;
        ensure(
            before_refresh.html.contains(&publish_key),
            "the rendered Publish action identifies the draft the reader sees",
        )?;
        let revised = write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.article.save",
            json!({
                "article_id": draft_id,
                "revision_id": displayed.id,
                "version": displayed.version,
                "audience": "external",
                "body_markdown": "Revised return instructions for customers."
            }),
        )
        .await?;
        let outcome = editor
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Event(&open_editor),
            })
            .await?;
        ensure(
            outcome
                .notice
                .is_some_and(|(kind, _)| kind == bilibi_ui::StatusKind::Error)
                && !outcome.html.contains("id=\"knowledge-body-form\""),
            "a queued Edit click cannot open a newer draft version",
        )?;
        let newer_key = format!("publish:{}:{}", revised["revision_id"], revised["version"]);
        let after_refresh = editor
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Refresh,
            })
            .await?;
        ensure(
            after_refresh.html.contains(&newer_key),
            "a live refresh renders the newly edited draft",
        )?;
        let publish = json!({"type": "transition_article", "key": publish_key});
        let outcome = editor
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Event(&publish),
            })
            .await?;
        let remaining = knowledge.revision(db, &manager, draft_id, None).await?;
        ensure(
            outcome
                .notice
                .is_some_and(|(kind, _)| kind == bilibi_ui::StatusKind::Error)
                && remaining.status == "draft"
                && remaining.published_revision_id.is_none()
                && remaining.audience == "external",
            "a queued Publish click cannot publish a newer external draft after refresh",
        )?;

        let language = write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.language.save",
            json!({"code": "es", "name": "Spanish"}),
        )
        .await?;
        let language_id = language["id"].as_i64().ok_or("language ID")?;
        let language_tab = HashMap::from([("tab".to_owned(), "languages".to_owned())]);
        articles
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Params(&language_tab),
            })
            .await?;
        let ask = json!({"type": "ask_remove_language", "language_id": language_id.to_string()});
        let confirmation = articles
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Event(&ask),
            })
            .await?;
        ensure(
            confirmation.html.contains("Remove Spanish (es)?"),
            "the removal dialog names the original language",
        )?;
        write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.language.remove",
            json!({"code": "es"}),
        )
        .await?;
        let replacement = write(
            db,
            &plans,
            &app,
            &mgr_tok,
            &manager,
            "core.knowledge.language.save",
            json!({"code": "es", "name": "Español"}),
        )
        .await?;
        let remove = json!({"type": "remove_language"});
        let outcome = articles
            .update(LiveRequest {
                db,
                scope: &manager,
                credential: &mgr_tok,
                input: LiveInput::Event(&remove),
            })
            .await?;
        ensure(
            outcome
                .notice
                .is_some_and(|(kind, _)| matches!(kind, bilibi_ui::StatusKind::Error))
                && knowledge.languages(db, &manager).await?.iter().any(|lang| {
                    replacement["id"].as_i64() == Some(lang.id) && lang.name == "Español"
                }),
            "confirming a stale language removal keeps the replacement row",
        )?;

        for (tab_name, expected) in [
            ("articles", "Invoice payment options"),
            ("unanswered", tab_question),
            ("templates", template_name),
            ("languages", "English"),
        ] {
            let q = HashMap::from([("tab".to_string(), tab_name.to_string())]);
            let rendered = staff_pages
                .0
                .render(PageRequest {
                    db,
                    scope: Some(&manager),
                    operation: "list",
                    path: &empty,
                    query: &q,
                    body: &[],
                    framed: false,
                })
                .await?;
            ensure(
                rendered.html.contains(expected),
                format!("/knowledge?tab={tab_name} shows {expected}"),
            )?;
        }
        let art_path = HashMap::from([("id".to_string(), page_art_id.to_string())]);
        let art_rendered = staff_pages
            .0
            .render(PageRequest {
                db,
                scope: Some(&manager),
                operation: "article",
                path: &art_path,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await?;
        ensure(
            art_rendered.html.contains("Invoice payment options")
                && art_rendered.html.contains("payment-details.txt"),
            "/knowledge/articles/{id} renders inline article and uploaded file",
        )?;

        let portal_pages = app
            .services
            .get::<PageService<PortalScope, bilibi_database::Error>>("core/knowledge.portal")?;
        let help_list = portal_pages
            .0
            .render(PageRequest {
                db,
                scope: Some(&portal_customer),
                operation: "list",
                path: &empty,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await?;
        ensure(
            help_list.html.contains("Invoice payment options")
                && !help_list.html.contains("Parental leave policy")
                && !help_list.html.contains("Two-factor recovery playbook"),
            "/portal/help shows external articles and excludes internal articles",
        )?;
        let service = "core/knowledge.portal";
        let search_query = HashMap::from([("search".to_string(), "inbox".to_string())]);
        portal_pages
            .0
            .render(PageRequest {
                db,
                scope: Some(&portal_customer),
                operation: "list",
                path: &empty,
                query: &search_query,
                body: &[],
                framed: false,
            })
            .await?;
        ensure(
            search_count(db, &portal_customer).await? == 0,
            "a searched Help URL records no activity",
        )?;
        let mut list = portal_pages
            .0
            .mount(PageRequest {
                db,
                scope: Some(&portal_customer),
                operation: "list",
                path: &empty,
                query: &search_query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("Help list mount")?;
        for (text, expected) in [
            ("invoice", 1),
            ("invoice payment", 1),
            ("delivery", 2),
            ("", 2),
            ("invoice", 3),
        ] {
            let filters = json!({"type": "filters", "filters[search]": text});
            let response = bilibi_database::page_write::during(
                bilibi_database::page_write::Event {
                    service,
                    name: "filters".into(),
                    permit: page_contracts.permit(service, "filters"),
                },
                list.update(LiveRequest {
                    db,
                    scope: &portal_customer,
                    credential: "",
                    input: LiveInput::Event(&filters),
                }),
            )
            .await?;
            ensure(
                (text != "invoice" || response.html.contains("Invoice payment options"))
                    && search_count(db, &portal_customer).await? == expected,
                format!("rapid refinements share one search, replacements and retyping count again ({text})"),
            )?;
        }
        let language = json!({
            "type": "filters", "filters[search]": "invoice", "filters[language]": "en"
        });
        let page = json!({"type": "page", "page": "2"});
        for input in [
            LiveInput::Event(&language),
            LiveInput::Event(&page),
            LiveInput::Refresh,
        ] {
            list.update(LiveRequest {
                db,
                scope: &portal_customer,
                credential: "",
                input,
            })
            .await?;
        }
        ensure(
            search_count(db, &portal_customer).await? == 3,
            "language changes, pagination and refreshes record no activity",
        )?;
        let before_open = knowledge.rating(db, &manager, page_art_id).await?;
        let mut open = async || {
            portal_pages
                .0
                .render(PageRequest {
                    db,
                    scope: Some(&portal_customer),
                    operation: "article",
                    path: &art_path,
                    query: &empty,
                    body: &[],
                    framed: false,
                })
                .await
        };
        let portal_art = open().await?;
        open().await?;
        ensure(
            portal_art.html.contains("Did this answer your question?"),
            "/portal/help/articles/{id} renders usefulness prompt",
        )?;
        // Exercise the same event permit as the live host. Calling the
        // facade alone would miss a missing portal page write declaration.
        let mut help = portal_pages
            .0
            .mount(PageRequest {
                db,
                scope: Some(&portal_customer),
                operation: "article",
                path: &art_path,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("live help article")?;
        let vote_key = portal_art
            .html
            .split_once("id=\"portal-help-rate-yes\"")
            .and_then(|(_, rest)| rest.split_once('>'))
            .and_then(|(button, _)| button.split_once("data-value-key=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(key, _)| key)
            .ok_or("portal vote revision key")?;
        let vote = json!({"type": "portal_rate", "key": vote_key, "vote": "yes"});
        bilibi_database::page_write::during(
            bilibi_database::page_write::Event {
                service,
                name: "portal_rate".into(),
                permit: page_contracts.permit(service, "portal_rate"),
            },
            help.update(LiveRequest {
                db,
                scope: &portal_customer,
                credential: "",
                input: LiveInput::Event(&vote),
            }),
        )
        .await?;
        ensure(
            knowledge
                .portal_rating(db, &portal_customer, page_art_id)
                .await?
                == Some(true),
            "a signed-in customer can rate a help article through its live page",
        )?;
        let rating = knowledge.rating(db, &manager, page_art_id).await?;
        let opens: i64 = db
            .get()
            .await?
            .query_one(
                "SELECT count(*) FROM walkthrough_help_activity WHERE tenant_id=$1 AND person_id=$2
             AND article_id=$3 AND revision_id=$4",
                &[
                    &portal_customer.scope().tenant(),
                    &portal_customer.person().get(),
                    &page_art_id,
                    &rating.revision_id,
                ],
            )
            .await?
            .get(0);
        ensure(
            opens == 2 && rating.view_count == before_open.view_count + 1,
            format!(
                "expected two customer opens and one new daily view, got {opens} opens and {} new views",
                rating.view_count - before_open.view_count
            ),
        )?;
        let old_vote = json!({"type":"portal_rate","key":"9223372036854775807","vote":"no"});
        let response = bilibi_database::page_write::during(
            bilibi_database::page_write::Event {
                service,
                name: "portal_rate".into(),
                permit: page_contracts.permit(service, "portal_rate"),
            },
            help.update(LiveRequest {
                db,
                scope: &portal_customer,
                credential: "",
                input: LiveInput::Event(&old_vote),
            }),
        )
        .await?;
        ensure(
            response.notice.is_some()
                && response.html.contains("portal-help-rate-yes")
                && knowledge
                    .portal_rating(db, &portal_customer, page_art_id)
                    .await?
                    == Some(true),
            "a stale vote refreshes Help without clearing the saved vote",
        )?;
        let p_files = knowledge
            .portal_article(db, &portal_customer, page_art_id)
            .await?
            .files;
        ensure(
            p_files.len() == 1,
            "portal customer sees external article attachment",
        )?;
        let portal_downloads = app.services.get::<DownloadService<
            PortalScope,
            bilibi_database::Error,
            bilibi_media::FileStream,
        >>("core/knowledge.portal_files")?;
        let dl_path = HashMap::from([
            ("id".to_string(), page_art_id.to_string()),
            ("public_id".to_string(), p_files[0].public_id.clone()),
        ]);
        let dl = portal_downloads
            .0
            .serve(bilibi_ui::download::DownloadRequest {
                db,
                scope: &portal_customer,
                operation: "file",
                path: &dl_path,
                query: &empty,
            })
            .await?;
        ensure(
            dl.filename == "payment-details.txt" && dl.len == staged_bytes.len() as u64,
            "portal attachment metadata matches the uploaded file",
        )?;
        use tokio::io::AsyncReadExt;
        let mut reader = dl.into_reader();
        let mut received = vec![0; staged_bytes.len()];
        reader.read_exact(&mut received).await?;
        ensure(
            received.as_slice() == staged_bytes && reader.read(&mut [0]).await? == 0,
            "the customer receives exactly the uploaded bytes",
        )?;

        drop(reader);
        // A rescan can start after the customer loaded the page.
        let changed = db.get().await?.execute(
            "UPDATE base_media_assets s SET scan_state='pending',scanner=NULL,scanner_version=NULL,scan_signature=NULL,scan_reason=NULL,scanned_at=NULL \
             FROM base_media_attachments f WHERE f.tenant_id=$1 AND s.tenant_id=f.tenant_id AND s.id=f.media_asset_id AND f.public_id=$2",
            &[&manager.tenant(), &p_files[0].public_id]).await?;
        ensure(
            changed == 1
                && matches!(
                    portal_downloads
                        .0
                        .serve(bilibi_ui::download::DownloadRequest {
                            db,
                            scope: &portal_customer,
                            operation: "file",
                            path: &dl_path,
                            query: &empty,
                        })
                        .await,
                    Err(bilibi_database::Error::NotFound)
                ),
            "a pending rescan hides the attachment from a saved link",
        )?;

        // A draft with different text must not replace the live search hit.
        let live = knowledge.revision(db, &manager, page_art_id, None).await?;
        let translation = write(
            db, &plans, &app, &mgr_tok, &manager, "core.knowledge.article.localize",
            json!({"article_id": page_art_id, "language": if live.language == "de" {"en"} else {"de"},
                "title": "Translated billing guide"}),
        ).await?;
        let translation_id = translation["article_id"].as_i64().ok_or("translation id")?;
        let draft = write(
            db, &plans, &app, &mgr_tok, &manager, "core.knowledge.article.save",
            json!({"article_id": page_art_id, "version": live.version, "revision_id": live.id,
                "title":"Billing draft", "summary":"Review payment dates", "body_markdown":"Check the due date."}),
        ).await?;
        let mutable = json!({"article_id":translation_id, "revision_id":draft["revision_id"], "version":draft["version"], "translation_revision_id":translation["revision_id"], "translation_version":translation["version"]});
        ensure(
            write(
                db,
                &plans,
                &app,
                &mgr_tok,
                &manager,
                "core.knowledge.localization.mark_current",
                mutable,
            )
            .await
            .is_err(),
            "a draft source cannot be certified",
        )?;
        let matches = global_search.suggest(db, &manager, "invoice").await?;
        ensure(
            matches.hits.iter().any(|hit| {
                hit.href == format!("/knowledge/articles/{page_art_id}") && hit.title == live.title
            }),
            "global search still finds the live invoice guide when its draft has different text",
        )?;
        let opened = staff_pages
            .0
            .render(PageRequest {
                db,
                scope: Some(&manager),
                operation: "article",
                path: &art_path,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await?;
        ensure(
            opened.title.as_deref() == Some(live.title.as_str())
                && opened.html.contains("Pay online or by bank transfer."),
            "the global result opens the published text",
        )?;

        let updated = write(db, &plans, &app, &mgr_tok, &manager, "core.knowledge.article.transition",
            json!({"article_id":page_art_id, "version":draft["version"], "revision_id":draft["revision_id"], "to":"published"})).await?;
        let mark = json!({"article_id": translation_id, "revision_id": updated["revision_id"], "version":updated["version"], "translation_revision_id":translation["revision_id"],"translation_version":translation["version"]});
        let operation = "core.knowledge.localization.mark_current";
        ensure(
            write(
                db,
                &plans,
                &app,
                &author_a_tok,
                &author_a,
                operation,
                mark.clone(),
            )
            .await
            .is_err(),
            "a staff author cannot certify a translation",
        )?;
        let mut stale = mark.clone();
        stale["version"] = json!(updated["version"].as_i64().ok_or("published version")? + 1);
        ensure(
            write(db, &plans, &app, &mgr_tok, &manager, operation, stale)
                .await
                .is_err(),
            "an approver must have reviewed the same source version",
        )?;
        let mut changed = mark.clone();
        changed["translation_version"] = json!(
            translation["version"]
                .as_i64()
                .ok_or("translation version")?
                + 1
        );
        ensure(
            write(db, &plans, &app, &mgr_tok, &manager, operation, changed)
                .await
                .is_err(),
            "a changed translation requires a new review",
        )?;
        let certified = write(db, &plans, &app, &mgr_tok, &manager, operation, mark).await?;
        ensure(
            certified["certified_source_number"] == updated["number"]
                && certified["certified_source_number"].as_i64() == Some(2),
            "an approver can certify the translation against the displayed source",
        )?;
        let edited = write(db,&plans,&app,&mgr_tok,&manager,"core.knowledge.article.save",
            json!({"article_id":translation_id,"revision_id":certified["revision_id"],"version":certified["version"],"body_markdown":"Revised billing instructions."})).await?;
        let languages = read(
            db,
            &registry,
            &manager,
            "core.knowledge.localization.list",
            json!({"article_id":page_art_id}),
        )
        .await?;
        ensure(
            edited["certified_source_number"].is_null()
                && languages["items"].as_array().is_some_and(|rows| {
                    rows.iter().any(|item| {
                        item["article_id"] == translation_id && item["outdated"] == true
                    })
                }),
            "editing a translation clears review of the previous text",
        )?;
    }

    // 6. Unanswered questions (`without_approval`, PII scrubbing, dedup, auto-close on publish & scheduled sweeps).
    println!("== 6. unanswered questions & scheduled publishing/gap sweeps");
    let gap_op = registry
        .describe(&**db.get().await?, &manager, "core.knowledge.gap.record")
        .await?;
    ensure(
        gap_op["without_approval"].is_string(),
        "core.knowledge.gap.record declares without_approval",
    )?;
    let guide_doc = registry
        .guide(&**db.get().await?, &manager, "core.knowledge")
        .await?;
    ensure(
        guide_doc["body"]
            .as_str()
            .or_else(|| guide_doc["content"].as_str())
            .is_some_and(|g| g.contains("core.knowledge.ask")),
        "core.knowledge guide is discoverable",
    )?;

    let gap1 = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.gap.record",
        json!({
            "question": "How do I update customs broker details for jane.doe@acme.example or +60 12-345 6789 on shipment 99887766?",
            "audience": "external",
            "source": {"kind": "person", "id": linked_person_id.to_string()}
        }),
    )
    .await?;
    let gap_id = gap1["id"].as_i64().ok_or("gap id")?;
    let sample = gap1["sample_question"].as_str().unwrap_or_default();
    ensure(
        !sample.contains("jane.doe")
            && !sample.contains("345 6789")
            && !sample.contains("99887766")
            && sample.contains("[email]")
            && sample.contains("[phone]")
            && sample.contains("[id]"),
        format!("PII scrubber redacted email, phone and 6+ digit ID: {sample}"),
    )?;

    // Record a second gap for `linked_person_id` that we will place under a legal hold.
    let held_gap = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.gap.record",
        json!({
            "question": "What are the disputed demurrage storage charges on held container?",
            "audience": "external",
            "source": {"kind": "person", "id": linked_person_id.to_string()}
        }),
    )
    .await?;
    let held_gap_id = held_gap["id"].as_i64().ok_or("held gap id")?;

    // Bot system principal records an equivalent question -> deduplicates and bumps `ask_count` to 2.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, bot_scope.mutation_context("walkthrough.bot_gap"))
            .await?;
        let dup = knowledge
            .record_gap_in(
                &mut tx,
                &bot_scope,
                &GapInput {
                    question:
                        "Please tell us how to update customs broker details on shipment 11223344?"
                            .into(),
                    audience: "external".into(),
                    ..GapInput::default()
                },
            )
            .await?;
        tx.commit().await?;
        ensure(
            dup.id == gap_id && dup.ask_count == 2,
            "equivalent unanswered question deduplicates to ask_count=2",
        )?;
    }

    // Publish an article with `closes_gap_id` -> automatically resolves the gap!
    write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Updating customs broker details",
            "summary": "Edit the customs broker field on an open shipment before customs clearance.",
            "body_markdown": "## Change broker\n\nOpen the shipment and pick a registered customs broker.",
            "audience": "external",
            "closes_gap_id": gap_id,
            "publish": true
        }),
    )
    .await?;
    let resolved_gaps = read(
        db,
        &registry,
        &manager,
        "core.knowledge.gap.list",
        json!({"status": "resolved"}),
    )
    .await?;
    ensure(
        resolved_gaps["rows"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|g| g["id"] == gap_id && g["status"] == "resolved")
        }),
        "publishing an article with closes_gap_id resolves the gap automatically",
    )?;

    // Scheduled publishing & expiry + 90-day gap retention sweep via real `Scheduler` + `Executor`.
    let expiring = write(
        db,
        &plans,
        &app,
        &mgr_tok,
        &manager,
        "core.knowledge.article.create",
        json!({
            "title": "Temporary holiday hours",
            "summary": "Warehouse closes at noon on New Year's Eve.",
            "body_markdown": "## Holiday hours\n\nLast dispatch leaves at 11:30.",
            "audience": "external",
            "publish": true
        }),
    )
    .await?;
    let expiring_art_id = expiring["article_id"]
        .as_i64()
        .ok_or("expiring article_id")?;
    let expiring_rev_id = expiring["revision_id"].as_i64().ok_or("expiring rev_id")?;
    let expired_gap_id: i64 = {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE core_knowledge_revisions SET expires_at = now() - interval '5 minutes' \
                 WHERE tenant_id=$1 AND id=$2",
                &[&manager.tenant(), &expiring_rev_id],
            )
            .await?;
        client
            .query_one(
                "INSERT INTO core_knowledge_gaps(\
                    tenant_id, audience, language, topic, topic_hash, sample_question, expires_at\
                 ) VALUES ($1, 'external', 'en', 'old-expired-topic', repeat('a', 64), 'Old expired question?', now() - interval '1 day') \
                 RETURNING id",
                &[&manager.tenant()],
            )
            .await?
            .get(0)
    };

    // Live reads already exclude elapsed `expires_at <= now()` before the 5-minute sweep runs.
    let ask_elapsed = read(
        db,
        &registry,
        &manager,
        "core.knowledge.ask",
        json!({"text": "New Year's Eve noon last dispatch", "audience": "external"}),
    )
    .await?;
    ensure(
        ask_elapsed["answer"] == "no_answer",
        "live ask excludes revisions whose expires_at has elapsed",
    )?;

    // Run the real scheduler + queue executor to sweep due article expiries and 90-day gaps.
    let (stop_queue, stopped_queue) = tokio::sync::watch::channel(false);
    let queue_task = tokio::spawn(
        Executor::from_services(
            &app.services,
            &pool,
            QueueConfig {
                concurrency: 2,
                poll_interval: Duration::from_millis(50),
                ..QueueConfig::default()
            },
        )?
        .run(stopped_queue),
    );
    let scheduler = Scheduler::new(&pool, schedule, SchedulerConfig::default())?;
    let poll = scheduler
        .poll(
            db,
            jiff::Timestamp::now() + jiff::SignedDuration::from_mins(6),
        )
        .await?;
    ensure(
        poll.claimed
            .iter()
            .any(|(key, _, _)| key == "core/knowledge-publishing"),
        format!("scheduler claimed core/knowledge-publishing: {poll:?}"),
    )?;
    for _ in 0..100 {
        let swept: bool = db
            .get()
            .await?
            .query_one(
                "SELECT (SELECT status FROM core_knowledge_revisions WHERE tenant_id=$1 AND id=$2) = 'expired' \
                 AND NOT EXISTS (SELECT 1 FROM core_knowledge_gaps WHERE tenant_id=$1 AND id=$3)",
                &[&manager.tenant(), &expiring_rev_id, &expired_gap_id],
            )
            .await?
            .get(0);
        if swept {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let after_exp = knowledge
        .revision(db, &manager, expiring_art_id, None)
        .await?;
    ensure(
        after_exp.status == "expired",
        "scheduled publishing worker transitioned due revision to expired",
    )?;
    let remaining_passages: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT COUNT(*)::bigint FROM core_knowledge_passages WHERE tenant_id=$1 AND revision_id=$2",
            &[&manager.tenant(), &expiring_rev_id],
        )
        .await?
        .get(0);
    ensure(
        remaining_passages == 0,
        "scheduled expiry deleted all indexed passage rows for expired revision",
    )?;
    let renewed = write(db,&plans,&app,&mgr_tok,&manager,"core.knowledge.article.save",
        json!({"article_id":expiring_art_id,"revision_id":after_exp.id,"version":after_exp.version,"expires_at":"","publish":true})).await?;
    ensure(
        renewed["status"] == "published"
            && renewed["expires_at"] == ""
            && renewed["revision_id"] != expiring_rev_id,
        "clearing expiry republishes a fresh revision and preserves the expired one",
    )?;
    let remaining_old_gap: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT COUNT(*)::bigint FROM core_knowledge_gaps WHERE tenant_id=$1 AND id=$2",
            &[&manager.tenant(), &expired_gap_id],
        )
        .await?
        .get(0);
    ensure(
        remaining_old_gap == 0,
        "scheduled 90-day retention sweep deleted expired gap row",
    )?;

    // 7. Personal data (`core/knowledge.readers` and `core/knowledge.gaps`) via `base/privacy`:
    println!("== 7. personal data locate, export, legal hold & erasure");
    //    Access locate + export, legal hold on `held_gap_id`, and Erasure keeping anonymous vote totals!
    let subject_person = PersonId::new(linked_person_id).map_err(|_| "person id")?;
    let company_org = OrganisationId::new(primary_company).map_err(|_| "company id")?;

    let access = privacy
        .receive(
            &mut **db.get_mut().await?,
            &admin,
            NewRequest {
                kind: RequestKind::Access,
                person: subject_person,
                identifiers: Vec::new(),
                company: company_org,
            },
        )
        .await?;
    let located = privacy.locate(db, &admin, access.id).await?;
    for expected_store in ["core/knowledge.readers", "core/knowledge.gaps"] {
        let count: i64 = located
            .iter()
            .filter(|(store, _, _)| *store == expected_store)
            .flat_map(|(_, _, found)| found.kinds.iter().map(|k| k.by_person))
            .sum();
        ensure(
            count >= 1,
            format!("{expected_store} located person's records in base/privacy"),
        )?;
    }
    let access = privacy
        .verify(
            &mut **db.get_mut().await?,
            &admin,
            access.id,
            access.version,
            "Portal account verified",
            &[],
        )
        .await?;
    let access = privacy
        .approve(
            &mut **db.get_mut().await?,
            &admin,
            access.id,
            access.version,
        )
        .await?;
    for _ in 0..120 {
        let cur = privacy
            .request(&**db.get().await?, &admin, access.id)
            .await?;
        if cur.status != "running" {
            ensure(
                cur.status == "completed",
                format!("privacy access status: {}", cur.status),
            )?;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (_, zip_bytes, _) = privacy
        .request_document(db, &admin, access.id, None)
        .await?;
    let export_bundle: Value = {
        use std::io::Read;
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))?;
        let mut text = String::new();
        zip.by_name("export.json")?.read_to_string(&mut text)?;
        serde_json::from_str(&text)?
    };
    for expected_store in ["core/knowledge.readers", "core/knowledge.gaps"] {
        let exported_records = export_bundle["stores"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["store"] == expected_store)
            .map(|s| &s["records"]);
        ensure(
            exported_records.is_some_and(|r| !r.is_null()),
            format!("{expected_store} exported records into export.json"),
        )?;
    }

    // Place a legal hold on `held_gap_id` so erasure deletes `gap_id` + reader rows while deferring `held_gap_id`.
    privacy
        .place_hold(
            &mut **db.get_mut().await?,
            &admin,
            HoldTarget::Record {
                kind: GAP_RECORD.into(),
                id: held_gap_id,
            },
            "Disputed demurrage inquiry hold",
        )
        .await?;

    let second_totp = enroll_totp(db, &app, &second).await?;
    {
        let expected = match workflow
            .approval_policy(db, &admin, ERASURE_CASE, primary_company)
            .await
        {
            Ok((id, _)) => Some(id),
            Err(bilibi_database::Error::NotFound) => None,
            Err(e) => return Err(e.into()),
        };
        let mut tx = boundary
            .begin(
                &mut **db.get_mut().await?,
                admin.mutation_context("walkthrough.erasure_rules"),
            )
            .await?;
        workflow
            .publish_approval_policy_in(
                &mut tx,
                &admin,
                ApprovalPolicyChange {
                    case: ERASURE_CASE,
                    company: primary_company,
                    expected,
                    policy: bilibi_privacy::erasure_rules(),
                    reason: "Erasure approval rules for knowledge walkthrough",
                },
            )
            .await?;
        tx.commit().await?;
    }

    let erasure = privacy
        .receive(
            &mut **db.get_mut().await?,
            &admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person: subject_person,
                identifiers: Vec::new(),
                company: company_org,
            },
        )
        .await?;
    let erasure = privacy
        .verify(
            &mut **db.get_mut().await?,
            &admin,
            erasure.id,
            erasure.version,
            "Signed erasure request checked",
            &[],
        )
        .await?;
    let sent_erasure = privacy
        .submit_erasure(
            &mut **db.get_mut().await?,
            &admin,
            erasure.id,
            erasure.version,
        )
        .await?;
    let er_round = sent_erasure
        .approval_request
        .ok_or("erasure approval round")?;
    let er_detail = workflow.approval_detail(db, &second, er_round).await?;
    let er_stage = &er_detail.request.stages[er_detail.request.stage_index];
    let mut er_vote = ActionRequest::new(
        ERASURE_DECIDE,
        format!("knowledge-erasure:{er_round}"),
        er_detail.subject_version,
    );
    er_vote.payload = json!({
        "request": er_round,
        "version": er_detail.request.version,
        "stage": er_stage.key,
        "seat": er_stage.seats[0].key,
        "routing_version": er_detail.request.routing_version,
        "approve": true,
        "reason": "Identity and hold scope verified",
        "input": {}
    });
    workflow
        .execute_action(
            db,
            &second
                .clone()
                .presenting_step_up(&totp_code(&second_totp, 0))
                .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(
                    &er_detail.summary[0].value,
                )),
            bilibi_privacy::SUBJECT,
            sent_erasure.id,
            er_vote,
        )
        .await?;

    for _ in 0..120 {
        let cur = privacy
            .request(&**db.get().await?, &admin, sent_erasure.id)
            .await?;
        if cur.status != "running" {
            ensure(
                cur.status == "completed",
                format!("privacy erasure status: {}", cur.status),
            )?;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    stop_queue.send(true)?;
    queue_task.await??;

    // Confirm unheld gap was erased, held gap was kept, and anonymous article vote/view totals were preserved!
    let (unheld_left, held_left): (i64, i64) = {
        let client = db.get().await?;
        let r = client
            .query_one(
                "SELECT \
                    (SELECT COUNT(*)::bigint FROM core_knowledge_gaps WHERE tenant_id=$1 AND id=$2), \
                    (SELECT COUNT(*)::bigint FROM core_knowledge_gaps WHERE tenant_id=$1 AND id=$3)",
                &[&manager.tenant(), &gap_id, &held_gap_id],
            )
            .await?;
        (r.get(0), r.get(1))
    };
    ensure(unheld_left == 0, "unheld personal-data gap was erased")?;
    ensure(
        held_left == 1,
        "legally held gap was preserved during erasure",
    )?;

    let preserved = knowledge.rating(db, &manager, external_id).await?;
    ensure(
        preserved.useful_count == 1 && preserved.view_count >= 1,
        "anonymous revision vote and view totals remain intact after personal-data erasure",
    )?;

    println!("knowledge-walkthrough: all proofs passed");
    Ok(())
}
