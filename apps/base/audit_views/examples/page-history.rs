//! Who sees the History of an editable page, on a disposable migrated
//! database, through the panel the host mounts and the operation AI
//! connections read. Nobody here but the administrator and the auditor holds
//! the audit permission: the manager edits every company, the contractor only
//! the company they work in, the viewer none. Each line is `ok` or `FAIL`;
//! the run fails if any check does.
//!
//!   BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes DATABASE_URL=... APP_ORIGIN=... \
//!     cargo run -p bilibi-audit-views --example page-history
//!
//! Permissions the fixture accounts lack are plain SQL, as an administrator
//! would grant them on the Roles page.
use bilibi_agent_api::Registry;
use bilibi_audit_views::{HistoryKind, HISTORY_KINDS};
use bilibi_database::{Change, Db, Error, MutationBoundary};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;

/// A kind no table owns, and one the address table owns, both kept beside a
/// company under its id.
const UNCLAIMED: &str = "walkthrough.company_profile";
const OWNED: &str = "address";
inventory::submit! { Contribution::new(HISTORY_KINDS, UNCLAIMED, Provenance { module: "base/audit_views", source: file!(), line: line!() }, &HistoryKind { record: "company", kind: UNCLAIMED }) }
inventory::submit! { Contribution::new(HISTORY_KINDS, "walkthrough.company_address", Provenance { module: "base/audit_views", source: file!(), line: line!() }, &HistoryKind { record: "company", kind: OWNED }) }
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error>;

#[derive(Default)]
struct Proof {
    failed: Vec<String>,
}
impl Proof {
    fn check(&mut self, label: &str, ok: bool) {
        println!("{} {label}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            self.failed.push(label.into());
        }
    }
}

struct Reader<'a> {
    app: &'a bilibi_web::App,
    token: String,
    scope: Scope,
}
impl<'a> Reader<'a> {
    async fn sign_in(app: &'a bilibi_web::App, db: &mut Db, email: &str) -> Result<Self, Failure> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        Ok(Self {
            app,
            token: login.token,
            scope,
        })
    }

    /// The panel drawn for this reader, or its refusal.
    async fn panel(
        &self,
        db: &mut Db,
        operation: &'static str,
        path: &[(&str, &str)],
    ) -> Result<Result<String, Error>, Failure> {
        let service = self
            .app
            .services
            .get::<PageService<Scope, Error>>("base/audit_views.history")?;
        let path: HashMap<String, String> = path
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let mounted = service
            .0
            .mount(PageRequest {
                db,
                operation,
                scope: Some(&self.scope),
                path: &path,
                query: &HashMap::new(),
                body: &[],
                framed: false,
            })
            .await;
        let mut panel = match mounted {
            Ok(panel) => panel.ok_or("the History panel did not mount")?,
            Err(error) => return Ok(Err(error)),
        };
        Ok(panel
            .update(LiveRequest {
                db,
                scope: &self.scope,
                credential: &self.token,
                input: LiveInput::Refresh,
            })
            .await
            .map(|body| body.html))
    }

    /// The History the host mounts on a page.
    async fn page(
        &self,
        db: &mut Db,
        service: &str,
        operation: &'static str,
        address: Value,
    ) -> Result<Result<String, Error>, Failure> {
        self.panel(
            db,
            "page",
            &[
                ("panel", "page-history"),
                ("service", service),
                ("operation", operation),
                ("address", &address.to_string()),
            ],
        )
        .await
    }
    async fn company(&self, db: &mut Db, id: i64) -> Result<Result<String, Error>, Failure> {
        self.page(
            db,
            "core/company.pages",
            "detail",
            json!({"id": id.to_string()}),
        )
        .await
    }

    /// What an AI connection of this reader reads for a page.
    async fn ai(&self, db: &mut Db, page: &str) -> Result<Option<String>, Failure> {
        let registry = self
            .app
            .services
            .get::<Registry>("base/agent_api.registry")?;
        Ok(registry
            .read(
                db,
                &self.scope,
                "base.audit_views.record.history",
                &json!({"page": page}),
            )
            .await
            .ok()
            .map(|answer| answer["result"].to_string()))
    }
}

fn shows(trail: &Result<String, Error>, text: &str) -> bool {
    trail.as_ref().is_ok_and(|html| html.contains(text))
}
fn refused(trail: &Result<String, Error>) -> bool {
    matches!(
        trail,
        Err(Error::Forbidden | Error::NotFound | Error::Invalid)
    )
}

/// One audited change, as the kind's owner writes it.
async fn write(
    db: &mut Db,
    boundary: &MutationBoundary,
    writer: &Scope,
    kind: &'static str,
    id: i64,
    old: Value,
    new: Value,
) -> Result<(), Failure> {
    let client = db.get_mut().await?;
    let mut tx = boundary
        .begin(client, writer.mutation_context("walkthrough.page-history"))
        .await?;
    tx.mutate(move |_| {
        Box::pin(async move {
            Ok((
                (),
                vec![Change {
                    kind: kind.into(),
                    id,
                    old,
                    new,
                }],
            ))
        })
    })
    .await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_DISPOSABLE_AUDIT_FIXTURE").as_deref() != Ok("yes") {
        return Err(
            "Set BILIBI_DISPOSABLE_AUDIT_FIXTURE=yes and point DATABASE_URL at a disposable database."
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES
             (1,3,'admin.audit.log.list',true),(1,3,'admin.company.update',false),
             (1,1,'admin.person.view',true),(1,1,'admin.person.list',true),(1,1,'admin.person.update',false),
             (1,1,'admin.address.list',false) ON CONFLICT DO NOTHING",
        )
        .await?;
    let admin = Reader::sign_in(&app, db, "admin@example.test").await?;
    let manager = Reader::sign_in(&app, db, "manager@example.test").await?;
    let viewer = Reader::sign_in(&app, db, "viewer@example.test").await?;
    let auditor = Reader::sign_in(&app, db, "staff@example.test").await?;
    let contractor = Reader::sign_in(&app, db, "contractor@example.test").await?;
    let other = Reader::sign_in(&app, db, "manager@other.example.test").await?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    for (id, name) in [(1, "FIRST-NAME"), (2, "SECOND-NAME")] {
        write(
            db,
            &boundary,
            &admin.scope,
            "company",
            id,
            json!({"name": "Before"}),
            json!({"name": name, "tax_id": format!("{name}-TAX")}),
        )
        .await?;
    }
    write(
        db,
        &boundary,
        &other.scope,
        "company",
        100,
        json!({"name": "Before"}),
        json!({"name": "OTHER-TENANT"}),
    )
    .await?;
    write(
        db,
        &boundary,
        &admin.scope,
        UNCLAIMED,
        1,
        json!({"rating": "B"}),
        json!({"rating": "UNCLAIMED-RATING"}),
    )
    .await?;
    write(
        db,
        &boundary,
        &admin.scope,
        OWNED,
        1,
        json!({"label": "Before"}),
        json!({"label": "ADDRESS-LABEL"}),
    )
    .await?;
    for (company, status) in [(1, "FIRST-DEPARTMENT"), (2, "SECOND-DEPARTMENT")] {
        write(
            db,
            &boundary,
            &admin.scope,
            "company.department",
            9000 + company,
            json!({"company_id": company, "status": "Before"}),
            json!({"company_id": company, "status": status}),
        )
        .await?;
    }
    for (kind, field, value) in [
        ("company.department_type", "name", "DEPARTMENT-TYPE"),
        ("person", "name", "PERSON-NAME"),
    ] {
        write(
            db,
            &boundary,
            &admin.scope,
            kind,
            1,
            json!({field: "Before"}),
            json!({field: value}),
        )
        .await?;
    }
    let mut proof = Proof::default();

    println!("-- a company's page");
    let trail = manager.company(db, 1).await?;
    proof.check(
        "the manager, without the audit permission, sees the company's changes",
        shows(&trail, "FIRST-NAME"),
    );
    proof.check(
        "and nothing of another company",
        !shows(&trail, "SECOND-NAME"),
    );
    proof.check(
        "another module's rows stay out while no table says who reads them",
        !shows(&trail, "UNCLAIMED-RATING"),
    );
    proof.check(
        "and rows of a table the manager may not list stay out",
        !shows(&trail, "ADDRESS-LABEL"),
    );
    let all = auditor.company(db, 1).await?;
    proof.check(
        "the auditor, who may not edit, still sees all of it",
        shows(&all, "FIRST-NAME")
            && shows(&all, "UNCLAIMED-RATING")
            && shows(&all, "ADDRESS-LABEL"),
    );
    proof.check(
        "the viewer is refused",
        refused(&viewer.company(db, 1).await?),
    );
    proof.check(
        "the contractor sees the company they work in",
        shows(&contractor.company(db, 2).await?, "SECOND-NAME"),
    );
    proof.check(
        "without the tax number their role is restricted from",
        !shows(&contractor.company(db, 2).await?, "SECOND-NAME-TAX"),
    );
    proof.check(
        "and is refused at the company they do not work in",
        refused(&contractor.company(db, 1).await?),
    );
    proof.check(
        "a manager of another workspace is refused",
        refused(&other.company(db, 1).await?),
    );
    proof.check(
        "and the manager is refused that workspace's company",
        refused(&manager.company(db, 100).await?),
    );
    let foreign = auditor.company(db, 100).await?;
    proof.check(
        "whose changes the auditor does not see either",
        !shows(&foreign, "OTHER-TENANT"),
    );

    db.get()
        .await?
        .batch_execute(
            "UPDATE principal_capabilities SET is_allowed=true WHERE tenant_id=1 AND user_id=1 AND capability='admin.address.list'",
        )
        .await?;
    let manager = Reader::sign_in(&app, db, "manager@example.test").await?;
    let trail = manager.company(db, 1).await?;
    proof.check(
        "granted the address list, the manager sees the address rows",
        shows(&trail, "ADDRESS-LABEL") && !shows(&trail, "UNCLAIMED-RATING"),
    );

    println!("-- a page of several records");
    let departments = async |reader: &Reader<'_>, db: &mut Db, id: &str| {
        reader
            .page(db, "core/company.pages", "departments", json!({"id": id}))
            .await
    };
    let trail = departments(&manager, db, "1").await?;
    proof.check(
        "the manager sees the departments of the company on the page only",
        shows(&trail, "FIRST-DEPARTMENT") && !shows(&trail, "SECOND-DEPARTMENT"),
    );
    proof.check(
        "the contractor is refused the departments of a company they do not work in",
        refused(&departments(&contractor, db, "1").await?),
    );
    proof.check(
        "the viewer is refused the departments",
        refused(&departments(&viewer, db, "1").await?),
    );
    let types = async |reader: &Reader<'_>, db: &mut Db| {
        reader
            .page(db, "core/company.pages", "department_types", json!({}))
            .await
    };
    proof.check(
        "the manager sees the department types they may edit",
        shows(&types(&manager, db).await?, "DEPARTMENT-TYPE"),
    );
    proof.check(
        "and the viewer does not",
        refused(&types(&viewer, db).await?),
    );

    println!("-- settings");
    for (key, value) in [
        (bilibi_step_up::CAP_KEY, "CAP-VALUE"),
        ("walkthrough.other", "OTHER-VALUE"),
    ] {
        write(
            db,
            &boundary,
            &admin.scope,
            "base/settings",
            9000,
            Value::Null,
            json!({"key": key, "scope": "tenant", "scope_id": 1, "value": value}),
        )
        .await?;
    }
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,'admin.authz.step-up.manage',true)",
            &[],
        )
        .await?;
    let manager = Reader::sign_in(&app, db, "manager@example.test").await?;
    let step_up = async |reader: &Reader<'_>, db: &mut Db| {
        reader
            .page(db, "base/authz.pages", "step-up", json!({}))
            .await
    };
    let trail = step_up(&manager, db).await?;
    proof.check(
        "a setting's first value counts as a change to whoever may set it",
        shows(&trail, "CAP-VALUE") && shows(&trail, "History (1)"),
    );
    proof.check(
        "and another setting stays out",
        !shows(&trail, "OTHER-VALUE") && !shows(&step_up(&auditor, db).await?, "OTHER-VALUE"),
    );
    proof.check(
        "the viewer is refused the setting",
        refused(&step_up(&viewer, db).await?),
    );

    println!("-- tenants");
    for (id, name) in [(1, "OWN-TENANT"), (2, "SECOND-TENANT")] {
        write(
            db,
            &boundary,
            &admin.scope,
            "tenancy.tenant",
            id,
            json!({"name": "Before"}),
            json!({"name": name}),
        )
        .await?;
    }
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,'tenancy.tenant.rename',true)",
            &[],
        )
        .await?;
    let manager = Reader::sign_in(&app, db, "manager@example.test").await?;
    let trail = manager
        .page(db, "core/tenant.pages", "tenants", json!({}))
        .await?;
    proof.check(
        "whoever may rename their tenant, but not list the others, sees their own only",
        shows(&trail, "OWN-TENANT") && !shows(&trail, "SECOND-TENANT"),
    );

    println!("-- records some editors may not edit");
    let client = db.get().await?;
    let mut shared = Vec::new();
    for (company, gone) in [(1, false), (2, false), (2, true)] {
        let id: i64 = client
            .query_one(
                "INSERT INTO addresses(tenant_id,deleted_at) VALUES(1,CASE WHEN $1 THEN now() END) RETURNING id",
                &[&gone],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO address_attachments(tenant_id,address_id,organisation_id) VALUES(1,$1,$2)",
                &[&id, &(company as i64)],
            )
            .await?;
        shared.push(id);
    }
    client
        .batch_execute(&format!(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES
             (1,{editor},'admin.address.view',true),(1,{editor},'admin.address.update',true),
             (1,{editor},'base.templates.manage',true),(1,{editor},'base.templates.view',true),
             (1,{editor},'base.labels.customisations.view',true),
             (1,1,'admin.user.list',true),(1,1,'admin.user.view',true),(1,1,'admin.user.update',true)
             ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
            editor = contractor.scope.user(),
        ))
        .await?;
    for id in &shared {
        write(
            db,
            &boundary,
            &admin.scope,
            "address",
            *id,
            json!({"line1": "Before"}),
            json!({"line1": "STREET-LINE"}),
        )
        .await?;
    }
    let (staff, owner) = (viewer.scope.user(), admin.scope.user());
    for (user, field, value) in [
        (staff, "name", "STAFF-RENAMED"),
        (staff, "recovery_email", "PRIVATE-RECOVERY"),
        (owner, "name", "OWNER-RENAMED"),
    ] {
        write(
            db,
            &boundary,
            &admin.scope,
            "user",
            user,
            json!({field: "Before"}),
            json!({field: value}),
        )
        .await?;
    }
    for (company, text) in [
        (Value::Null, "WORKSPACE-WORDING"),
        (json!(1), "FIRST-WORDING"),
        (json!(2), "SECOND-WORDING"),
    ] {
        write(
            db,
            &boundary,
            &admin.scope,
            "base/templates.revision",
            9000,
            json!({"key": "k", "language": "en", "company_id": company, "slots": "Before"}),
            json!({"key": "k", "language": "en", "company_id": company, "slots": text}),
        )
        .await?;
    }
    let manager = Reader::sign_in(&app, db, "manager@example.test").await?;
    let contractor = Reader::sign_in(&app, db, "contractor@example.test").await?;
    let record = async |reader: &Reader<'_>, db: &mut Db, service: &str, id: i64| {
        reader
            .page(db, service, "detail", json!({"id": id.to_string()}))
            .await
    };
    proof.check(
        "the contractor sees an address of the company they work in",
        shows(
            &record(&contractor, db, "core/address.pages", shared[1]).await?,
            "STREET-LINE",
        ),
    );
    proof.check(
        "and is refused one another company uses",
        refused(&record(&contractor, db, "core/address.pages", shared[0]).await?),
    );
    proof.check(
        "a removed address opens to no editor, in the browser or through AI",
        refused(&record(&contractor, db, "core/address.pages", shared[2]).await?)
            && contractor
                .ai(db, &format!("/addresses/{}", shared[2]))
                .await?
                .is_none(),
    );
    let account = record(&manager, db, "core/user.pages", staff).await?;
    proof.check(
        "an account administrator sees a colleague's changes, not their recovery address",
        shows(&account, "STAFF-RENAMED")
            && shows(&account, "History (1)")
            && !shows(&account, "PRIVATE-RECOVERY"),
    );
    proof.check(
        "which the auditor still sees",
        shows(
            &record(&auditor, db, "core/user.pages", staff).await?,
            "PRIVATE-RECOVERY",
        ),
    );
    proof.check(
        "and is refused the owner's account, which they may not change",
        refused(&record(&manager, db, "core/user.pages", owner).await?),
    );
    let wording = contractor
        .page(db, "base/labels.customisations", "index", json!({}))
        .await?;
    proof.check(
        "whoever may change wording sees the workspace's and their own company's",
        shows(&wording, "WORKSPACE-WORDING")
            && shows(&wording, "SECOND-WORDING")
            && !shows(&wording, "FIRST-WORDING"),
    );

    println!("-- a request that asks for more");
    for (label, address) in [
        ("another kind", json!({"id": "1", "kinds": "person"})),
        ("another record in the id", json!({"id": "1,2"})),
        (
            "SQL in the id",
            json!({"id": "1' OR '1'='1", "tenant": "2"}),
        ),
    ] {
        let trail = manager
            .page(db, "core/company.pages", "detail", address)
            .await?;
        proof.check(
            &format!("{label} opens nothing more"),
            !shows(&trail, "PERSON-NAME") && !shows(&trail, "SECOND-NAME"),
        );
    }
    let named = async |reader: &Reader<'_>, db: &mut Db, kinds: &str| {
        reader
            .panel(
                db,
                "record",
                &[("panel", "p"), ("kinds", kinds), ("id", "1")],
            )
            .await
    };
    proof.check(
        "a panel that names its own kinds stays closed to the manager",
        refused(&named(&manager, db, "company").await?)
            && refused(&named(&manager, db, "person").await?),
    );
    proof.check(
        "and open to the auditor",
        shows(&named(&auditor, db, "company").await?, "FIRST-NAME"),
    );
    proof.check(
        "the manager, who reads contacts but does not edit them, is refused a contact's History",
        refused(
            &manager
                .page(db, "core/person.pages", "detail", json!({"id": "1"}))
                .await?,
        ),
    );
    proof.check(
        "a page without a declaration opens nothing",
        refused(
            &manager
                .page(db, "core/company.pages", "list", json!({}))
                .await?,
        ) && refused(
            &manager
                .page(db, "core/company.pages", "made-up", json!({}))
                .await?,
        ),
    );

    println!("-- AI Connect");
    let has = |answer: &Option<String>, text: &str| {
        answer.as_ref().is_some_and(|answer| answer.contains(text))
    };
    let answer = manager.ai(db, "/companies/1").await?;
    proof.check(
        "the manager's AI reads what the manager sees",
        has(&answer, "FIRST-NAME") && !has(&answer, "UNCLAIMED-RATING"),
    );
    proof.check(
        "the auditor's reads it too",
        has(&auditor.ai(db, "/companies/1").await?, "UNCLAIMED-RATING"),
    );
    proof.check(
        "the viewer's is refused",
        viewer.ai(db, "/companies/1").await?.is_none(),
    );
    proof.check(
        "the contractor's reads their company only",
        has(&contractor.ai(db, "/companies/2").await?, "SECOND-NAME")
            && contractor.ai(db, "/companies/1").await?.is_none(),
    );
    proof.check(
        "without the restricted tax number",
        !has(&contractor.ai(db, "/companies/2").await?, "SECOND-NAME-TAX"),
    );
    proof.check(
        "a page of another workspace's company is refused",
        manager.ai(db, "/companies/100").await?.is_none(),
    );
    proof.check(
        "and so is an address that is no page",
        manager.ai(db, "/companies/1/nowhere").await?.is_none()
            && manager.ai(db, "company").await?.is_none(),
    );

    println!("-- a permission that goes");
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,'admin.company.update',false)",
            &[],
        )
        .await?;
    let manager = Reader::sign_in(&app, db, "manager@example.test").await?;
    proof.check(
        "without the edit permission the manager sees no History",
        refused(&manager.company(db, 1).await?),
    );

    if proof.failed.is_empty() {
        println!("Page History walkthrough passed");
        Ok(())
    } else {
        Err(format!("{} checks failed: {:?}", proof.failed.len(), proof.failed).into())
    }
}
