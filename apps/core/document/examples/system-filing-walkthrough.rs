//! Walkthrough proof of system-principal document filing under a named company:
//! - refused without a company,
//! - refused before a grant, with empty `company_ids`, or with a standing grant,
//! - allowed through `create_for_company` (plus `protect_revision`, `add_revision`,
//!   and `share`) when the principal's `core.document.manage` grant names the company,
//! - refused for another company in the same tenant, a cross-tenant company, an
//!   archived company, a trading-partner company, a human caller, and after
//!   revoking the company from the grant.
//!
//! `BILIBI_DOCUMENT_SYSTEM_FILING=disposable DATABASE_URL=… cargo run -p bilibi-document --example system-filing-walkthrough --locked`
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_authz::grants::Grants;
use bilibi_authz::{
    system_grant_companies, system_grant_names_company, StandingGrant, SystemAuthentication,
    SystemPrincipalDefinition, SystemScope, VocabularyContribution, STANDING_GRANTS, VOCABULARY,
};
use bilibi_database::{Db, Error};
use bilibi_document::{
    Documents, Draft, Reference, RevisionInput, ScanStatus, ShareInput, Source, StreamUpload,
    Upload, WriteError, MANAGE, SERVICE, VIEW,
};
use bilibi_media::{Media, ScanFacts, ScanFuture, Scanner, Verdict};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{Config as QueueConfig, Executor};
use bilibi_tenancy::{Authentication, ProofFuture, Scope};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const PRINCIPAL: &str = "document-filing-walkthrough";
const STANDING_PRINCIPAL: &str = "document-filing-standing";
const SET: &str = "base.authz_agent.system_principal.set";

inventory::submit! { Contribution::new(VOCABULARY, "core/document.system-filing-walkthrough", Provenance { module: "core/document", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[],
    verbs: &[],
    capabilities: &[],
    roles: &[],
    system_principals: &[
        SystemPrincipalDefinition { name: PRINCIPAL, capabilities: &[MANAGE, VIEW, bilibi_company::VIEW] },
        SystemPrincipalDefinition { name: STANDING_PRINCIPAL, capabilities: &[MANAGE] },
    ],
}) }
inventory::submit! { Contribution::new(STANDING_GRANTS, STANDING_PRINCIPAL, Provenance { module: "core/document", source: file!(), line: line!() }, &StandingGrant {
    principal: STANDING_PRINCIPAL,
    capabilities: &[MANAGE],
}) }

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct CleanScanner;
impl Scanner for CleanScanner {
    fn name(&self) -> &str {
        "document-system-filing"
    }
    fn version(&self) -> String {
        "1".into()
    }
    fn scan<'a>(
        &'a self,
        file: &'a mut (dyn tokio::io::AsyncRead + Send + Unpin),
        _facts: ScanFacts<'a>,
    ) -> ScanFuture<'a> {
        Box::pin(async move {
            let mut bytes = Vec::new();
            if tokio::io::AsyncReadExt::read_to_end(file, &mut bytes)
                .await
                .is_err()
            {
                return Verdict::Unavailable;
            }
            Verdict::Clean
        })
    }
}

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}
impl PlanAuthority for Browser<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

fn external_draft(name: &str, url: &str, related: Vec<Reference>) -> Draft {
    Draft {
        name: Some(name.into()),
        source: Source::External,
        external_url: Some(url.into()),
        change_log: Some("Signed agreement at execution".into()),
        related,
        ..Draft::default()
    }
}

async fn seal(app: &bilibi_web::App, db: &Db, tenant: i64, principal: &str) -> Result<Scope> {
    let auth: std::sync::Arc<Authentication> = app.services.get("base/tenancy.authentication")?;
    let client = db.get().await?;
    let identity = SystemScope::rehydrate(&**client, tenant, Some(principal)).await?;
    Ok(auth.for_system(&**client, &identity).await?)
}

async fn set_grant(
    db: &mut Db,
    plans: &Plans,
    admin: &Scope,
    browser: &Browser<'_>,
    input: serde_json::Value,
) -> Result<()> {
    let ops = [PlannedOperation {
        key: SET.into(),
        input,
    }];
    let preview = plans.preview(db, browser, &ops).await?;
    if preview["valid"] != true {
        return Err(format!("grant preview failed: {}", preview["results"]).into());
    }
    plans.commit(db, admin, browser, &ops).await?;
    Ok(())
}

async fn doc_count(db: &Db, tenant: i64) -> Result<i64> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM core_documents WHERE tenant_id=$1",
            &[&tenant],
        )
        .await?
        .get(0))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DOCUMENT_SYSTEM_FILING").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_DOCUMENT_SYSTEM_FILING=disposable and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let app = bilibi_web::App::new(&pool, "http://localhost:35564")?;
    app.services
        .get::<Media>("base/media.store")?
        .bind_scanner(Arc::new(CleanScanner))?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(
        Executor::from_services(
            &app.services,
            &pool,
            QueueConfig {
                concurrency: 2,
                poll_interval: Duration::from_millis(150),
                ..QueueConfig::default()
            },
        )?
        .run(stopped),
    );
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let documents = app.services.get::<Documents>(SERVICE)?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;

    let admin_login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &admin_login.token).await?;
    let browser = Browser {
        app: &app,
        token: &admin_login.token,
    };
    let manager_login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &manager_login.token).await?;
    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer = app.security.guard(db, &viewer_login.token).await?;

    let principal = seal(&app, db, 1, PRINCIPAL).await?;
    let standing = seal(&app, db, 1, STANDING_PRINCIPAL).await?;
    let related = vec![Reference::new("company", "1")];
    let draft = external_draft(
        "Signed MSA - Company 001",
        "https://esign.example.test/envelopes/1/signed.pdf",
        related.clone(),
    );

    // 1. Pre-authz checks & refused before any grant:
    //    - Unprivileged actor calling set_system_for_companies with nonexistent/archived
    //      ids is refused Forbidden (no existence oracle).
    //    - System principal calling prove_system_companies is refused Forbidden.
    //    - Undeclared/stale authz_system_grants row is inert.
    assert!(matches!(
        grants
            .set_system_for_companies(db, &viewer, PRINCIPAL, MANAGE, Some(true), &[999_999, 3])
            .await,
        Err(Error::Forbidden)
    ));
    {
        let client = db.get().await?;
        assert!(matches!(
            grants
                .prove_system_companies(&**client, &principal, &[1])
                .await,
            Err(Error::Forbidden)
        ));
    }
    db.get()
        .await?
        .execute(
            "INSERT INTO authz_system_grants(tenant_id,principal,capability,is_allowed,company_ids) VALUES(1,'stale-undeclared',$1,true,'{1}')",
            &[&MANAGE],
        )
        .await?;
    {
        let client = db.get().await?;
        assert!(!system_grant_names_company(&**client, 1, "stale-undeclared", MANAGE, 1).await?);
        assert!(
            system_grant_companies(&**client, 1, "stale-undeclared", MANAGE)
                .await?
                .is_empty()
        );
    }
    {
        let client = db.get().await?;
        let preview = documents
            .preview_create_for_company(&**client, &principal, 1, &draft)
            .await;
        assert!(
            matches!(preview, Err(WriteError::Access(Error::Forbidden))),
            "expected Forbidden before grant, got {preview:?}"
        );
    }

    // 2. Refused with a standing grant that names no company.
    {
        let client = db.get().await?;
        let preview = documents
            .preview_create_for_company(&**client, &standing, 1, &draft)
            .await;
        assert!(
            matches!(preview, Err(WriteError::Forbidden)),
            "expected Forbidden for standing grant with no company_ids, got {preview:?}"
        );
    }

    // 3. Refused on `allow` with empty `company_ids` (names no company), and
    //    `company_ids` refused on `deny` / cross-tenant company.
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": MANAGE,
            "rule": "allow",
            "expected_rule": "clear",
            "company_ids": [],
        }),
    )
    .await?;
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": VIEW,
            "rule": "allow",
            "expected_rule": "clear",
        }),
    )
    .await?;
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": bilibi_company::VIEW,
            "rule": "allow",
            "expected_rule": "clear",
        }),
    )
    .await?;
    {
        let client = db.get().await?;
        let preview = documents
            .preview_create_for_company(&**client, &principal, 1, &draft)
            .await;
        assert!(
            matches!(preview, Err(WriteError::Forbidden)),
            "expected Forbidden with empty company_ids, got {preview:?}"
        );
    }
    let bad_deny = plans
        .preview(
            db,
            &browser,
            &[PlannedOperation {
                key: SET.into(),
                input: json!({
                    "principal": PRINCIPAL,
                    "capability": MANAGE,
                    "rule": "deny",
                    "expected_rule": "allow",
                    "company_ids": [1],
                }),
            }],
        )
        .await?;
    assert!(
        bad_deny["valid"] != true,
        "deny with company_ids must be invalid"
    );
    let bad_cross = plans
        .preview(
            db,
            &browser,
            &[PlannedOperation {
                key: SET.into(),
                input: json!({
                    "principal": PRINCIPAL,
                    "capability": MANAGE,
                    "rule": "allow",
                    "expected_rule": "allow",
                    "company_ids": [100],
                }),
            }],
        )
        .await?;
    assert!(
        bad_cross["valid"] != true,
        "grant naming a cross-tenant company must be invalid"
    );

    // 4. Grant Company 1 explicitly; never allow filing without a company.
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": MANAGE,
            "rule": "allow",
            "expected_rule": "allow",
            "company_ids": [1],
        }),
    )
    .await?;
    {
        let client = db.get().await?;
        let no_company = documents
            .preview_create(&**client, &principal, &draft)
            .await;
        assert!(
            matches!(no_company, Err(WriteError::Invalid(_))),
            "expected Invalid(no desk) when filing without a company, got {no_company:?}"
        );
        let human_for_company = documents
            .preview_create_for_company(&**client, &manager, 1, &draft)
            .await;
        assert!(
            matches!(human_for_company, Err(WriteError::Forbidden)),
            "expected Forbidden when a person calls create_for_company, got {human_for_company:?}"
        );
    }
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, principal.mutation_context("core.document.create"))
            .await?;
        let no_company = documents.create(&mut tx, &principal, &draft).await;
        assert!(
            matches!(no_company, Err(WriteError::Invalid(_))),
            "create without company must fail for system principal, got {no_company:?}"
        );
        tx.rollback().await?;
    }
    let person_company_op = plans
        .preview(
            db,
            &Browser {
                app: &app,
                token: &manager_login.token,
            },
            &[PlannedOperation {
                key: "core.document.create".into(),
                input: json!({
                    "company_id": 1,
                    "name": "Person must not pass company_id",
                    "source": "external",
                    "external_url": "https://esign.example.test/envelopes/person/signed.pdf",
                }),
            }],
        )
        .await?;
    assert!(
        person_company_op["valid"] != true,
        "person calling core.document.create with company_id must be refused, got {person_company_op:?}"
    );

    // 5. Allowed case: create_for_company(1), protect_revision, add_revision, share.
    assert_eq!(doc_count(db, 1).await?, 0);
    let doc = {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, principal.mutation_context("core.document.create"))
            .await?;
        let doc = documents
            .create_for_company(&mut tx, &principal, 1, &draft)
            .await?;
        documents
            .protect_revision(
                &mut tx,
                &principal,
                doc.id,
                doc.revision,
                &Reference::new("company", "1"),
                "Signed agreement at execution",
            )
            .await?;
        let rev2 = documents
            .add_revision(
                &mut tx,
                &principal,
                doc.id,
                doc.revision as i64,
                &RevisionInput {
                    change_log: "Counter-signed copy".into(),
                    external_url: Some(
                        "https://esign.example.test/envelopes/1/countersigned.pdf".into(),
                    ),
                    ..RevisionInput::default()
                },
            )
            .await?;
        assert_eq!(rev2.revision, 2);
        assert_eq!(rev2.created_by, 0);
        assert_eq!(rev2.created_by_principal.as_deref(), Some(PRINCIPAL));
        let email_share = documents
            .share(
                &mut tx,
                &principal,
                doc.id,
                &ShareInput {
                    user_id: admin.user(),
                    can_download: true,
                    email: true,
                    ..ShareInput::default()
                },
            )
            .await;
        assert!(
            matches!(email_share, Err(WriteError::Invalid(_))),
            "principal email share must be refused, got {email_share:?}"
        );
        documents
            .share(
                &mut tx,
                &principal,
                doc.id,
                &ShareInput {
                    user_id: admin.user(),
                    can_download: true,
                    ..ShareInput::default()
                },
            )
            .await?;
        let viewer_shared = documents
            .share(
                &mut tx,
                &principal,
                doc.id,
                &ShareInput {
                    user_id: viewer.user(),
                    ..ShareInput::default()
                },
            )
            .await?;
        documents
            .unshare(&mut tx, &principal, doc.id, viewer_shared.grant.id)
            .await?;
        let extra_link = documents
            .link(&mut tx, &principal, doc.id, &Reference::new("company", "2"))
            .await?;
        assert_eq!(extra_link.linked_by, 0);
        assert_eq!(extra_link.linked_by_principal.as_deref(), Some(PRINCIPAL));
        tx.commit().await?;
        doc
    };
    assert_eq!(doc.company_id, 1);
    assert_eq!(doc.created_by, 0);
    assert_eq!(doc.created_by_principal.as_deref(), Some(PRINCIPAL));
    assert_eq!(doc_count(db, 1).await?, 1);

    // Principal and shared admin can read; unshared viewer is refused.
    assert_eq!(documents.get(db, &principal, doc.id).await?.id, doc.id);
    assert_eq!(documents.get(db, &admin, doc.id).await?.id, doc.id);
    assert!(matches!(
        documents.get(db, &viewer, doc.id).await,
        Err(Error::Forbidden)
    ));

    // Verify stored principal attribution and no user_id=0 access rows.
    {
        let client = db.get().await?;
        let doc_row = client
            .query_one(
                "SELECT created_by, created_by_principal FROM core_documents WHERE tenant_id=1 AND id=$1",
                &[&doc.id],
            )
            .await?;
        assert!(doc_row.get::<_, Option<i64>>(0).is_none());
        assert_eq!(
            doc_row.get::<_, Option<String>>(1).as_deref(),
            Some(PRINCIPAL)
        );

        let rev_count: i64 = client
            .query_one(
                "SELECT count(*) FROM core_document_revisions WHERE tenant_id=1 AND document_id=$1 AND created_by IS NULL AND created_by_principal=$2",
                &[&doc.id, &PRINCIPAL],
            )
            .await?
            .get(0);
        assert_eq!(rev_count, 2);

        let prot_row = client
            .query_one(
                "SELECT protected_by, protected_by_principal FROM core_document_revision_protections WHERE tenant_id=1 AND document_id=$1",
                &[&doc.id],
            )
            .await?;
        assert!(prot_row.get::<_, Option<i64>>(0).is_none());
        assert_eq!(
            prot_row.get::<_, Option<String>>(1).as_deref(),
            Some(PRINCIPAL)
        );

        let access_zero: i64 = client
            .query_one(
                "SELECT count(*) FROM core_document_access WHERE tenant_id=1 AND document_id=$1 AND user_id=0",
                &[&doc.id],
            )
            .await?
            .get(0);
        assert_eq!(access_zero, 0);

        let access_admin = client
            .query_one(
                "SELECT granted_by, granted_by_principal FROM core_document_access WHERE tenant_id=1 AND document_id=$1 AND user_id=$2",
                &[&doc.id, &admin.user()],
            )
            .await?;
        assert!(access_admin.get::<_, Option<i64>>(0).is_none());
        assert_eq!(
            access_admin.get::<_, Option<String>>(1).as_deref(),
            Some(PRINCIPAL)
        );

        let audit_count: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='core.document.document' AND auditable_id=$1 AND actor_type='system' AND system_principal=$2",
                &[&doc.id.to_string(), &PRINCIPAL],
            )
            .await?
            .get(0);
        assert!(audit_count >= 1);

        let linked_payload: serde_json::Value = client
            .query_one(
                "SELECT payload FROM base_events WHERE tenant_id=1 AND name='core/document.linked' AND subject=$1 ORDER BY id DESC LIMIT 1",
                &[&format!("core.document.document:{}", doc.id)],
            )
            .await?
            .get(0);
        assert_eq!(linked_payload["actor_principal"], PRINCIPAL);
    }

    // 6. Refusal for another company:
    //    - Company 2 (same tenant, live operating company, not in grant)
    //    - Company 100 (other tenant)
    //    - Company 3 (archived in tenant 1)
    //    - Company 4 (trading partner in tenant 1, even if named in grant)
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE companies SET status='archived' WHERE tenant_id=1 AND id=3",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) \
                 SELECT 1,1,4,id FROM company_relationship_roles WHERE tenant_id=1 AND code='customer'",
                &[],
            )
            .await?;
    }
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": MANAGE,
            "rule": "allow",
            "expected_rule": "allow",
            "company_ids": [1, 4],
        }),
    )
    .await?;
    for (label, company_id, check) in [
        ("other operating company 2", 2_i64, "forbidden"),
        ("cross-tenant company 100", 100_i64, "not_found"),
        ("archived company 3", 3_i64, "invalid"),
        ("trading partner company 4", 4_i64, "forbidden"),
    ] {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, principal.mutation_context("core.document.create"))
            .await?;
        let outcome = documents
            .create_for_company(&mut tx, &principal, company_id, &draft)
            .await;
        let ok = matches!(
            (check, &outcome),
            ("forbidden", Err(WriteError::Forbidden))
                | ("not_found", Err(WriteError::NotFound))
                | ("invalid", Err(WriteError::Invalid(_)))
        );
        assert!(ok, "expected {check} for {label}, got {outcome:?}");
        tx.rollback().await?;
    }
    assert_eq!(doc_count(db, 1).await?, 1);

    // 7. After narrowing the grant to [2], Company 1 document can no longer be
    //    changed or read by the principal, while Company 2 becomes allowed.
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": MANAGE,
            "rule": "allow",
            "expected_rule": "allow",
            "company_ids": [2],
        }),
    )
    .await?;
    assert!(matches!(
        documents.get(db, &principal, doc.id).await,
        Err(Error::Forbidden)
    ));
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(
                client,
                principal.mutation_context("core.document.add_revision"),
            )
            .await?;
        let rev3 = documents
            .add_revision(
                &mut tx,
                &principal,
                doc.id,
                2,
                &RevisionInput {
                    change_log: "Should be refused".into(),
                    external_url: Some("https://esign.example.test/envelopes/1/rev3.pdf".into()),
                    ..RevisionInput::default()
                },
            )
            .await;
        assert!(
            matches!(rev3, Err(WriteError::Forbidden)),
            "expected Forbidden after Company 1 removed from grant, got {rev3:?}"
        );
        tx.rollback().await?;
    }
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, principal.mutation_context("core.document.create"))
            .await?;
        let doc2 = documents
            .create_for_company(
                &mut tx,
                &principal,
                2,
                &external_draft(
                    "Signed MSA - Company 002",
                    "https://esign.example.test/envelopes/2/signed.pdf",
                    vec![Reference::new("company", "2")],
                ),
            )
            .await?;
        assert_eq!(doc2.company_id, 2);
        tx.commit().await?;
    }
    assert_eq!(doc_count(db, 1).await?, 2);

    // 8. Without VIEW, editing a previously filed document is refused Forbidden
    //    even while MANAGE names that company. Re-allowing VIEW restores access.
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": MANAGE,
            "rule": "allow",
            "expected_rule": "allow",
            "company_ids": [1],
        }),
    )
    .await?;
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": VIEW,
            "rule": "deny",
            "expected_rule": "allow",
        }),
    )
    .await?;
    {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(
                client,
                principal.mutation_context("core.document.add_revision"),
            )
            .await?;
        let denied_edit = documents
            .add_revision(
                &mut tx,
                &principal,
                doc.id,
                2,
                &RevisionInput {
                    change_log: "Needs VIEW as well as MANAGE".into(),
                    external_url: Some("https://esign.example.test/envelopes/1/rev3.pdf".into()),
                    ..RevisionInput::default()
                },
            )
            .await;
        assert!(
            matches!(denied_edit, Err(WriteError::Access(Error::Forbidden))),
            "expected Forbidden when VIEW is denied, got {denied_edit:?}"
        );
        tx.rollback().await?;
    }
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": VIEW,
            "rule": "allow",
            "expected_rule": "deny",
        }),
    )
    .await?;

    // 9. Internal signed PDF upload & filing under named company (no person):
    //    - store_file without a company refuses the principal,
    //    - store_file_for_company refuses a human and refuses ungranted company 2,
    //    - store_file_for_company and store_file_stream_for_company succeed for
    //      granted company 1 and attach via create_for_company / add_revision,
    //    - sharing with an active user lets the user read back the PDF bytes.
    let signed_pdf_v1 = b"%PDF-1.4\n% signed contract revision 1\n%%EOF\n";
    let signed_pdf_v2 = b"%PDF-1.4\n% countersigned contract revision 2\n%%EOF\n";
    assert!(matches!(
        documents
            .store_file(
                db,
                &principal,
                Upload {
                    file_name: "signed-v1.pdf",
                    bytes: signed_pdf_v1,
                },
            )
            .await,
        Err(WriteError::Invalid(_))
    ));
    assert!(matches!(
        documents
            .store_file_for_company(
                db,
                &admin,
                1,
                Upload {
                    file_name: "signed-v1.pdf",
                    bytes: signed_pdf_v1,
                },
            )
            .await,
        Err(WriteError::Forbidden)
    ));
    assert!(matches!(
        documents
            .store_file_for_company(
                db,
                &principal,
                2,
                Upload {
                    file_name: "signed-v1.pdf",
                    bytes: signed_pdf_v1,
                },
            )
            .await,
        Err(WriteError::Forbidden)
    ));
    let stored_v1 = documents
        .store_file_for_company(
            db,
            &principal,
            1,
            Upload {
                file_name: "signed-v1.pdf",
                bytes: signed_pdf_v1,
            },
        )
        .await?;
    assert_eq!(stored_v1.scan_status, ScanStatus::Clean);
    let stored_v2 = documents
        .store_file_stream_for_company(
            db,
            &principal,
            1,
            StreamUpload {
                file_name: "signed-v2.pdf".into(),
                reader: tokio::io::BufReader::new(&signed_pdf_v2[..]),
            },
        )
        .await?;
    assert_eq!(stored_v2.scan_status, ScanStatus::Clean);
    let pdf_doc = {
        let client = db.get_mut().await?;
        let mut tx = app
            .mutations
            .begin(client, principal.mutation_context("core.document.create"))
            .await?;
        let created = documents
            .create_for_company(
                &mut tx,
                &principal,
                1,
                &Draft {
                    name: Some("Executed MSA (Signed PDF)".into()),
                    source: Source::Internal,
                    artifact_id: Some(stored_v1.artifact_id.clone()),
                    change_log: Some("Signed agreement PDF from webhook".into()),
                    related: vec![Reference::new("company", "1")],
                    ..Draft::default()
                },
            )
            .await?;
        assert_eq!(created.company_id, 1);
        assert_eq!(created.created_by, 0);
        assert_eq!(created.created_by_principal.as_deref(), Some(PRINCIPAL));
        documents
            .protect_revision(
                &mut tx,
                &principal,
                created.id,
                1,
                &Reference::new("company", "1"),
                "Signed PDF executed at callback",
            )
            .await?;
        let rev2 = documents
            .add_revision(
                &mut tx,
                &principal,
                created.id,
                created.version,
                &RevisionInput {
                    change_log: "Countersigned copy".into(),
                    artifact_id: Some(stored_v2.artifact_id.clone()),
                    ..RevisionInput::default()
                },
            )
            .await?;
        assert_eq!(rev2.revision, 2);
        assert_eq!(rev2.created_by_principal.as_deref(), Some(PRINCIPAL));
        documents
            .share(
                &mut tx,
                &principal,
                created.id,
                &ShareInput {
                    user_id: admin.user(),
                    can_download: true,
                    ..ShareInput::default()
                },
            )
            .await?;
        tx.commit().await?;
        created
    };
    let read_back = documents.read_file(db, &admin, pdf_doc.id, 2).await?;
    assert_eq!(read_back.file_name, "signed-v2.pdf");
    assert_eq!(read_back.bytes, signed_pdf_v2);

    // Consistency check: attaching a file stored under Company 2 when creating
    // a document under Company 1 is refused.
    set_grant(
        db,
        &plans,
        &admin,
        &browser,
        json!({
            "principal": PRINCIPAL,
            "capability": MANAGE,
            "rule": "allow",
            "expected_rule": "allow",
            "company_ids": [1, 2],
        }),
    )
    .await?;
    let stored_company2 = documents
        .store_file_for_company(
            db,
            &principal,
            2,
            Upload {
                file_name: "company-2-signed.pdf",
                bytes: signed_pdf_v1,
            },
        )
        .await?;
    let client = db.get().await?;
    let cross_company_file = documents
        .preview_create_for_company(
            &**client,
            &principal,
            1,
            &Draft {
                name: Some("Cross-company file mismatch".into()),
                source: Source::Internal,
                artifact_id: Some(stored_company2.artifact_id),
                ..Draft::default()
            },
        )
        .await;
    assert!(
        matches!(cross_company_file, Err(WriteError::Invalid(_))),
        "expected Invalid when file belongs to another company, got {cross_company_file:?}"
    );

    let _ = stop.send(true);
    let _ = worker.await;
    println!("system-filing-walkthrough: all checks passed");
    Ok(())
}
