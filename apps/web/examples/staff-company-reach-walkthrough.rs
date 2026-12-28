//! Running proof of who may change which company (ADR 19, "Company records").
//! A desk alone grants no company edit. The built-in Sales role adds and
//! edits customers, the built-in Supply chain role vendors, and neither ever
//! reaches one of the organisation's own companies, which need
//! `admin.company.tenant-wide.manage`. An address follows every company that
//! uses it. An upgrade changes the built-in roles
//! and leaves a tenant's own roles alone, one named Sales included.
//!
//!     BILIBI_STAFF_REACH_DEMO=disposable cargo run -p bilibi-web --example staff-company-reach-walkthrough
//!
//! Use only a disposable database.
#[path = "support/staff_access.rs"]
mod staff_access;

use bilibi_address::{AddressId, AddressInput, AddressService, Update, WriteError};
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_authz::{
    grants::{CreatedRole, Direct, Grants},
    roles::NewRole,
};
use bilibi_base::{
    artifacts::{Operation as FileOperation, Owner as _},
    party_ids::OrganisationId,
};
use bilibi_company::{
    Edit, CREATE, CUSTOMERS, DELETE, SALES_ROLE, SUPPLY_CHAIN_ROLE, TENANT_WIDE, UPDATE, VENDORS,
    VIEW,
};
use bilibi_database::{migrate, Db, Error};
use bilibi_tenancy::{Authentication, ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SAM: i64 = 3;
const ADMIN: i64 = 6;
/// Sam's desk, and the tenant's primary company.
const DESK: i64 = 1;
/// A company of the organisation where somebody else has a desk.
const SISTER: i64 = 2;
/// A subsidiary of the primary company where nobody has a desk.
const SUBSIDIARY: i64 = 3;
/// The parent of the primary company, where nobody has a desk.
const HOLDING: i64 = 4;
/// Outside the organisation: linked as neither, a customer, a vendor, both.
const UNLINKED: i64 = 10;
const CUSTOMER: i64 = 11;
const VENDOR: i64 = 12;
const BOTH: i64 = 13;

fn require(ok: bool, detail: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(detail.into().into())
    }
}

/// One account as a signed-in person, sealed again for every plan.
struct Person<'a> {
    auth: &'a Authentication,
    user: i64,
}
impl Person<'_> {
    async fn scope(&self, db: &mut Db) -> Result<Scope> {
        let client = db.get().await?;
        Ok(self
            .auth
            .authenticate(&**client, 1, self.user, String::new())
            .await?)
    }
}
impl PlanAuthority for Person<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            Ok(PlanIdentity {
                scope: self
                    .auth
                    .authenticate(tx, 1, self.user, String::new())
                    .await?,
                credential_binding: format!("walkthrough-user:{}", self.user),
            })
        })
    }
}

struct Proof<'a> {
    app: &'a bilibi_web::App,
    plans: &'a Plans,
    addresses: &'a AddressService,
    checking: bilibi_walkthrough_fixture::Checking,
}
impl Proof<'_> {
    /// Reviews and saves one plan, as a page or an agent does. `Err` holds the
    /// refusal's words.
    async fn write(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        steps: &[(&str, Value)],
    ) -> Result<std::result::Result<Value, String>> {
        let steps: Vec<_> = steps
            .iter()
            .map(|(key, input)| PlannedOperation {
                key: (*key).into(),
                input: input.clone(),
            })
            .collect();
        let review = self.plans.preview(db, person, &steps).await?;
        if review["valid"] != true {
            return Ok(Err(review["results"].to_string()));
        }
        let scope = person.scope(db).await?;
        Ok(self
            .plans
            .commit(db, &scope, person, &steps)
            .await
            .map_err(|error| format!("{error:?}")))
    }
    async fn allowed(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        what: &str,
        steps: &[(&str, Value)],
    ) -> Result<Value> {
        let saved = self
            .write(db, person, steps)
            .await?
            .map_err(|refusal| format!("{what} was refused: {refusal}"))?;
        println!("  saved:   {what}");
        Ok(saved)
    }
    async fn refused(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        what: &str,
        steps: &[(&str, Value)],
    ) -> Result<()> {
        match self.write(db, person, steps).await? {
            Ok(saved) => Err(format!("{what} was saved: {saved}").into()),
            Err(refusal) => {
                let words = refusal.to_lowercase();
                require(
                    words.contains("missing_capability")
                        || words.contains("forbidden")
                        || words.contains("you do not have permission"),
                    format!("{what} was refused for another reason: {refusal}"),
                )?;
                println!("  refused: {what}");
                Ok(())
            }
        }
    }
    async fn refused_mentioning(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        what: &str,
        expected: &str,
        steps: &[(&str, Value)],
    ) -> Result<()> {
        match self.write(db, person, steps).await? {
            Ok(saved) => Err(format!("{what} was saved: {saved}").into()),
            Err(refusal) => {
                let words = refusal.to_lowercase();
                require(
                    words.contains("you do not have permission") && refusal.contains(expected),
                    format!("{what} refusal did not name “{expected}”: {refusal}"),
                )?;
                println!("  refused: {what}");
                Ok(())
            }
        }
    }
    async fn company(&self, id: i64) -> Result<(i64, String)> {
        let row = self
            .checking
            .query_one(
                "SELECT version,phone FROM companies WHERE tenant_id=1 AND id=$1",
                &[&id],
            )
            .await?;
        Ok((row.get(0), row.get(1)))
    }
    /// A committed field edit without a review first, so the write's own check
    /// answers.
    async fn edit(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        id: i64,
        phone: &str,
    ) -> Result<bilibi_database::Result<()>> {
        let (version, _) = self.company(id).await?;
        let scope = person.scope(db).await?;
        Ok(self
            .app
            .company
            .save_as(
                db,
                &scope,
                &Edit {
                    id,
                    field: "phone".into(),
                    value: phone.into(),
                    version,
                },
            )
            .await)
    }
    async fn edits(&self, db: &mut Db, person: &Person<'_>, id: i64, phone: &str) -> Result<()> {
        self.edit(db, person, id, phone).await??;
        require(
            self.company(id).await?.1 == phone,
            format!("the phone of company {id} was not saved"),
        )?;
        println!("  saved:   the phone of company {id}");
        Ok(())
    }
    async fn cannot_edit(&self, db: &mut Db, person: &Person<'_>, id: i64) -> Result<()> {
        let before = self.company(id).await?;
        match self.edit(db, person, id, "+60 3 0000 0000").await? {
            Err(Error::Forbidden) => {}
            other => return Err(format!("editing company {id} was {other:?}").into()),
        }
        require(
            self.company(id).await? == before,
            format!("a refused edit changed company {id}"),
        )?;
        println!("  refused: the phone of company {id}");
        Ok(())
    }
    async fn files(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        id: i64,
        operation: FileOperation,
    ) -> Result<bilibi_database::Result<()>> {
        let scope = person.scope(db).await?;
        let client = db.get().await?;
        Ok(bilibi_company::FILES
            .authorize(&**client, &scope, OrganisationId::new(id)?, operation, None)
            .await)
    }
}

fn address(company: impl Into<Value>) -> Value {
    json!({"company_id": company.into(), "address": {"label": "Office", "line1": "1 Harbour Road"}, "attachment": {"kinds": ["billing"]}})
}
fn new_line(address: (i64, i64, String), line: &str) -> (&'static str, Value) {
    (
        "core.address.update",
        json!({"address_id": address.0, "version": address.1, "address": {"label": "Office", "line1": line}}),
    )
}
fn contact(company: impl Into<Value>, name: &str) -> Value {
    json!({"company_id": company.into(), "name": name})
}
fn link(source: i64, target: impl Into<Value>, role: i64) -> Value {
    json!({"source_organisation_id": source, "target_kind": "organisation", "target_id": target.into(), "role_id": role})
}

impl Proof<'_> {
    async fn id(&self, sql: &str) -> Result<i64> {
        Ok(self
            .checking
            .query_one(sql, &[])
            .await
            .map_err(|error| format!("{sql}: {error}"))?
            .get(0))
    }
    /// A saved address used by `companies`, as id, version and first line.
    async fn office(&self, companies: &[i64]) -> Result<(i64, i64, String)> {
        let id: i64 = self
            .checking
            .query_one(
                "INSERT INTO addresses(tenant_id,label,line1) VALUES(1,'Office','1 Harbour Road') RETURNING id",
                &[],
            )
            .await?
            .get(0);
        for company in companies {
            self.checking
                .execute(
                    "INSERT INTO address_attachments(tenant_id,address_id,organisation_id) VALUES(1,$1,$2)",
                    &[&id, company],
                )
                .await?;
        }
        self.saved_address(id).await
    }
    async fn saved_address(&self, id: i64) -> Result<(i64, i64, String)> {
        let row = self
            .checking
            .query_one(
                "SELECT version,line1 FROM addresses WHERE tenant_id=1 AND id=$1",
                &[&id],
            )
            .await?;
        Ok((id, row.get(0), row.get(1)))
    }
    /// The facade's own answer, with no review before it.
    async fn move_address(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        address: &(i64, i64, String),
        line: &str,
    ) -> Result<bilibi_address::WriteResult<()>> {
        let scope = person.scope(db).await?;
        let update = Update {
            version: address.1,
            address: AddressInput {
                label: Some("Office".into()),
                line1: Some(line.into()),
                ..AddressInput::default()
            },
        };
        Ok(self
            .addresses
            .update(db, &scope, AddressId::new(address.0)?, &update)
            .await
            .map(|_| ()))
    }
    /// Renders `/addresses/{id}` as `person`.
    async fn address_page(&self, db: &mut Db, person: &Person<'_>, id: i64) -> Result<String> {
        let scope = person.scope(db).await?;
        let path = HashMap::from([("id".into(), id.to_string())]);
        let query = HashMap::new();
        let pages = self
            .app
            .services
            .get::<PageService<Scope, Error>>("core/address.pages")?;
        let mut live = pages
            .0
            .mount(PageRequest {
                db,
                operation: "detail",
                scope: Some(&scope),
                path: &path,
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or("the address page did not mount")?;
        Ok(live
            .update(LiveRequest {
                db,
                scope: &scope,
                credential: "walkthrough",
                input: LiveInput::Refresh,
            })
            .await?
            .html)
    }
    /// An address used by `companies` is refused on the detail page, in
    /// operation review and by the facade, says `expected`, and stays as it
    /// was.
    async fn address_closed(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        companies: &[i64],
        expected: &str,
    ) -> Result<()> {
        let before = self.office(companies).await?;
        self.check_address_refused(
            db,
            person,
            &before,
            expected,
            &[],
            &format!("company {companies:?}"),
        )
        .await
    }
    async fn check_address_refused(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        before: &(i64, i64, String),
        expected: &str,
        forbidden: &[&str],
        label: &str,
    ) -> Result<()> {
        match self
            .write(db, person, &[new_line(before.clone(), "2 Hill Road")])
            .await?
        {
            Err(words)
                if words.contains("uses this address")
                    && words.contains(expected)
                    && forbidden.iter().all(|bad| !words.contains(bad)) => {}
            other => {
                return Err(format!("the address of {label} answered {other:?}").into());
            }
        }
        match self.move_address(db, person, before, "2 Hill Road").await? {
            Err(WriteError::Access(Error::Refused(words)))
                if words.contains(expected) && forbidden.iter().all(|bad| !words.contains(bad)) => {
            }
            other => {
                return Err(format!("the facade answered {other:?} for {label}").into());
            }
        }
        let html = self.address_page(db, person, before.0).await?;
        require(
            html.contains("address-read-only-notice")
                && html.contains(expected)
                && !html.contains("address-edit-location-button")
                && forbidden.iter().all(|bad| !html.contains(bad)),
            format!("the page for {label} did not show the refusal ({expected})"),
        )?;
        require(
            self.saved_address(before.0).await? == *before,
            format!("a refused change moved the address of {label}"),
        )?;
        println!("  refused: changing the address of {label} ({expected})");
        Ok(())
    }
    async fn check_address_archived(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        before: &(i64, i64, String),
        forbidden: &[&str],
        label: &str,
    ) -> Result<()> {
        match self
            .write(db, person, &[new_line(before.clone(), "2 Hill Road")])
            .await?
        {
            Err(words)
                if words.contains("archived_owner")
                    && words.contains("archived company")
                    && forbidden.iter().all(|bad| !words.contains(bad)) => {}
            other => {
                return Err(format!("the archived address of {label} answered {other:?}").into());
            }
        }
        match self.move_address(db, person, before, "2 Hill Road").await? {
            Err(WriteError::Archived) => {}
            other => {
                return Err(format!("the facade answered {other:?} for archived {label}").into());
            }
        }
        let html = self.address_page(db, person, before.0).await?;
        require(
            html.contains("address-read-only-notice")
                && html.contains("An archived company uses this address, so it is read-only.")
                && !html.contains("address-edit-location-button")
                && forbidden.iter().all(|bad| !html.contains(bad)),
            format!("the page for archived {label} did not show the archived read-only notice"),
        )?;
        require(
            self.saved_address(before.0).await? == *before,
            format!("an archived address change moved {label}"),
        )?;
        println!("  archived: changing the address of {label} answered read-only");
        Ok(())
    }
    async fn address_open(
        &self,
        db: &mut Db,
        person: &Person<'_>,
        companies: &[i64],
    ) -> Result<()> {
        let before = self.office(companies).await?;
        let html = self.address_page(db, person, before.0).await?;
        require(
            !html.contains("address-read-only-notice")
                && html.contains("address-edit-location-button"),
            format!("the page for {companies:?} should be editable"),
        )?;
        self.write(db, person, &[new_line(before.clone(), "2 Hill Road")])
            .await?
            .map_err(|words| format!("the address of {companies:?} was refused: {words}"))?;
        let reviewed = self.saved_address(before.0).await?;
        require(
            reviewed.2 == "2 Hill Road",
            "the reviewed change was not saved",
        )?;
        self.move_address(db, person, &reviewed, "3 Hill Road")
            .await??;
        require(
            self.saved_address(before.0).await?.2 == "3 Hill Road",
            "the facade's change was not saved",
        )?;
        println!("  saved:   changing the address of company {companies:?}");
        Ok(())
    }
    async fn affiliation(&self, company: i64) -> Result<i64> {
        Ok(self
            .checking
            .query_one(
                "INSERT INTO person_affiliations(tenant_id,person_id,organisation_id) VALUES(1,(SELECT id FROM persons WHERE tenant_id=1 AND kind='human' AND retired_at IS NULL ORDER BY id LIMIT 1),$1) RETURNING id",
                &[&company],
            )
            .await?
            .get(0))
    }
    /// Every change to a company's own record that someone without reach is
    /// refused, and the record they still read.
    async fn closed(&self, db: &mut Db, person: &Person<'_>, id: i64, role: i64) -> Result<()> {
        self.cannot_edit(db, person, id).await?;
        let (version, _) = self.company(id).await?;
        let affiliation_id = self.affiliation(id).await?;
        for (what, key, input) in [
            (
                "suspend",
                "core.company.company.change_status",
                json!({"id": id, "version": version, "operation": "suspend"}),
            ),
            (
                "archive",
                "core.company.company.change_status",
                json!({"id": id, "version": version, "operation": "archive"}),
            ),
            (
                "an address",
                "core.address.company.create_and_attach",
                address(id),
            ),
            (
                "a contact",
                "core.affiliation.contact.create",
                contact(id, "Nora Contact"),
            ),
            (
                "unlinking a contact",
                "core.affiliation.unlink",
                json!({"affiliation_id": affiliation_id, "version": 1}),
            ),
            (
                "a link",
                "core.company.relationship.assign",
                link(id, UNLINKED, role),
            ),
        ] {
            self.refused(
                db,
                person,
                &format!("{what} for company {id}"),
                &[(key, input)],
            )
            .await?;
        }
        self.address_closed(db, person, &[id], "not edit it")
            .await?;
        let answer = self.files(db, person, id, FileOperation::Create).await?;
        require(
            matches!(answer, Err(Error::Forbidden)),
            format!("adding a file to company {id} was {answer:?}"),
        )?;
        let scope = person.scope(db).await?;
        let client = db.get().await?;
        bilibi_company::detail(&**client, &scope, id).await?;
        println!(
            "  told:    {}",
            bilibi_company::record_refusal(&**client, &scope, id).await?
        );
        Ok(())
    }
    /// Every change to a company's own record that someone with reach saves.
    async fn open(&self, db: &mut Db, person: &Person<'_>, id: i64) -> Result<()> {
        self.edits(db, person, id, &format!("+60 3 2000 {id:04}"))
            .await?;
        let created = self
            .allowed(
                db,
                person,
                &format!("an address and a contact for company {id}"),
                &[
                    ("core.address.company.create_and_attach", address(id)),
                    (
                        "core.affiliation.contact.create",
                        contact(id, &format!("Contact {id} {}", person.user)),
                    ),
                ],
            )
            .await?;
        let affiliation_id = created["results"][1]["result"]["result"]["affiliation"]["id"]
            .as_i64()
            .ok_or("missing affiliation id")?;
        self.allowed(
            db,
            person,
            &format!("unlinking a contact for company {id}"),
            &[(
                "core.affiliation.unlink",
                json!({"affiliation_id": affiliation_id, "version": 1}),
            )],
        )
        .await?;
        self.address_open(db, person, &[id]).await?;
        self.files(db, person, id, FileOperation::Create).await??;
        println!("  allowed: adding a file to company {id}");
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_STAFF_REACH_DEMO").as_deref() != Ok("disposable") {
        return Err("use a disposable database and set BILIBI_STAFF_REACH_DEMO=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let addresses = app
        .services
        .get::<AddressService>(bilibi_address::SERVICE)?;
    let sam = Person {
        auth: &auth,
        user: SAM,
    };
    let admin = Person {
        auth: &auth,
        user: ADMIN,
    };
    let proof = Proof {
        app: &app,
        plans: &plans,
        addresses: &addresses,
        checking: bilibi_walkthrough_fixture::checking().await?,
    };

    println!("== An upgrade changes the built-in roles and no other");
    // Before this version: Staff and a tenant's own copy of it hold the
    // tenant-wide permission and add, edit and delete companies, and tenant 2 already runs a
    // Sales role of its own.
    let own_sales = proof
        .id("INSERT INTO roles(tenant_id,name,code,is_system,grant_all) VALUES(2,'Sales','sales',false,false) RETURNING id")
        .await?;
    let copy = proof
        .id("INSERT INTO roles(tenant_id,name,code,is_system,grant_all) VALUES(1,'Office Staff','office_staff',false,false) RETURNING id")
        .await?;
    grants.reconcile(db).await?;
    let staff = proof
        .id("SELECT id FROM roles WHERE tenant_id=1 AND code='staff' AND is_system")
        .await?;
    proof
        .checking
        .execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) SELECT 1,r,k FROM unnest(ARRAY[$1::bigint,$2]) r, unnest(ARRAY[$3::text,$4,$5,$6]) k",
            &[&staff, &copy, &TENANT_WIDE, &CREATE, &DELETE, &UPDATE],
        )
        .await?;
    let (_, skipped) = grants.reconcile(db).await?;
    let row = proof
        .checking
        .query_one(
            "SELECT (SELECT count(*) FROM role_capabilities WHERE tenant_id=1 AND role_id=$1 AND capability=ANY(ARRAY[$3::text,$4,$5,$6])),
                    (SELECT count(*) FROM role_capabilities WHERE tenant_id=1 AND role_id=$2 AND capability=ANY(ARRAY[$3::text,$4,$5,$6])),
                    EXISTS(SELECT 1 FROM base_audit_actions WHERE tenant_id=1 AND event='authz.system_role.reconciled' AND payload->>'code'='staff' AND payload->'removed' ?& ARRAY[$3::text,$4,$5,$6])",
            &[&staff, &copy, &TENANT_WIDE, &CREATE, &DELETE, &UPDATE],
        )
        .await?;
    require(
        row.get::<_, i64>(0) == 0,
        "Staff kept a permission it should lose",
    )?;
    require(
        row.get::<_, i64>(1) == 4,
        "the upgrade changed a custom role",
    )?;
    require(row.get(2), "the removal is not in the audit log")?;
    println!("  Staff lost all four with an audit entry; the custom copy kept them");
    require(
        skipped.iter().any(|line| {
            line.contains("(sales) in tenant 2") && line.contains(&own_sales.to_string())
        }),
        format!("the role a tenant already had was not reported: {skipped:?}"),
    )?;
    let kept = proof
        .checking
        .query_one(
            "SELECT NOT is_system AND name='Sales' AND NOT EXISTS(SELECT 1 FROM role_capabilities c WHERE c.tenant_id=2 AND c.role_id=$1), (SELECT count(*) FROM roles WHERE tenant_id=2 AND code IN ('sales','supply_chain')) FROM roles WHERE tenant_id=2 AND id=$1",
            &[&own_sales],
        )
        .await?;
    require(kept.get(0), "the upgrade rewrote a tenant's own Sales role")?;
    require(
        kept.get::<_, i64>(1) == 2,
        "tenant 2 should have its own Sales and the built-in Supply chain",
    )?;
    println!("  {}", skipped.join("\n  "));

    // Company 4 owns the primary company, which owns company 3. Company 2 is
    // outside that hierarchy, has a desk (Kim's), and is wrongly linked as a
    // customer and a vendor. Sam holds only Staff.
    let customer = proof
        .id("SELECT id FROM company_relationship_roles WHERE tenant_id=1 AND code='customer'")
        .await?;
    let prospect = proof
        .id("SELECT id FROM company_relationship_roles WHERE tenant_id=1 AND code='prospect'")
        .await?;
    let vendor = proof
        .id("SELECT id FROM company_relationship_roles WHERE tenant_id=1 AND code='vendor'")
        .await?;
    let partner = proof
        .id("SELECT id FROM company_relationship_roles WHERE tenant_id=1 AND code='partner'")
        .await?;
    proof
        .checking
        .execute(
            "UPDATE companies SET parent_id=CASE id WHEN 3 THEN 1 ELSE 4 END WHERE tenant_id=1 AND id IN (1,3)",
            &[],
        )
        .await?;
    for (target, role) in [
        (SISTER, customer),
        (SISTER, vendor),
        (CUSTOMER, customer),
        (VENDOR, vendor),
        (BOTH, customer),
        (BOTH, vendor),
    ] {
        proof
            .checking
            .execute(
                "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) VALUES(1,$1,$2,$3)",
                &[&DESK, &target, &role],
            )
            .await?;
    }
    proof
        .checking
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=$1",
            &[&SAM],
        )
        .await?;
    let manager = admin.scope(db).await?;
    grants.assign_role(db, &manager, SAM, staff, true).await?;
    app.user.set_desk(db, &manager, DESK, SAM, true).await?;
    let sales = proof
        .id("SELECT id FROM roles WHERE tenant_id=1 AND code='sales' AND is_system AND name='Sales'")
        .await?;
    let supply_chain = proof
        .id("SELECT id FROM roles WHERE tenant_id=1 AND code='supply_chain' AND is_system AND name='Supply chain'")
        .await?;
    require(
        (SALES_ROLE, SUPPLY_CHAIN_ROLE) == ("sales", "supply_chain"),
        "a role code changed",
    )?;

    staff_access::check(db, &proof, &sam).await?;

    println!("== An assigned records clerk keeps the company at the desk and reads the rest");
    let clerk = proof
        .id("SELECT id FROM roles WHERE tenant_id=1 AND code='clerk' AND is_system")
        .await?;
    grants.assign_role(db, &manager, SAM, clerk, true).await?;
    proof.edits(db, &sam, DESK, "+60 3 1111 1111").await?;
    for id in [
        SISTER, SUBSIDIARY, HOLDING, CUSTOMER, VENDOR, BOTH, UNLINKED,
    ] {
        proof.closed(db, &sam, id, customer).await?;
    }
    // An address belongs to every company that uses it, and to nobody's
    // record while no company does.
    proof.address_open(db, &sam, &[DESK]).await?;
    proof.address_open(db, &sam, &[]).await?;
    proof
        .address_closed(db, &sam, &[DESK, CUSTOMER], "Edit customers")
        .await?;
    proof
        .address_closed(db, &sam, &[DESK, VENDOR], "Edit vendors")
        .await?;
    // Two or more own companies sharing an address require tenant-wide reach
    // (or unlinking and adding a new address), never a desk switch or desk grant.
    let shared_own = proof.office(&[DESK, SISTER]).await?;
    proof
        .check_address_refused(
            db,
            &sam,
            &shared_own,
            "tenant-wide company management",
            &["Switch to it", "for a desk"],
            "several own companies (single desk)",
        )
        .await?;
    require(
        proof
            .address_page(db, &sam, shared_own.0)
            .await?
            .contains("unlink this address"),
        "shared own-company refusal should mention unlinking the address",
    )?;
    // An archived company makes the address read-only before permission or desk advice.
    let archived_vendor = proof
        .id("INSERT INTO companies(tenant_id,name,code,status) VALUES(1,'Archived Vendor','archived_vendor','archived') RETURNING id")
        .await?;
    proof
        .checking
        .execute(
            "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) VALUES(1,$1,$2,$3)",
            &[&DESK, &archived_vendor, &vendor],
        )
        .await?;
    let archived_own = proof
        .id(&format!(
            "INSERT INTO companies(tenant_id,parent_id,name,code,status) VALUES(1,{DESK},'Archived Subsidiary','archived_subsidiary','archived') RETURNING id"
        ))
        .await?;
    let archived_vendor_address = proof.office(&[DESK, archived_vendor]).await?;
    proof
        .check_address_archived(
            db,
            &sam,
            &archived_vendor_address,
            &["Edit vendors", "permission", "desk"],
            "desk and archived vendor",
        )
        .await?;
    let archived_own_address = proof.office(&[DESK, archived_own]).await?;
    proof
        .check_address_archived(
            db,
            &sam,
            &archived_own_address,
            &["tenant-wide", "Switch to it", "desk"],
            "desk and archived own company",
        )
        .await?;
    // All linked companies are checked without the 500-attachment display cap.
    let crowded_vendor = proof.office(&[]).await?;
    proof
        .checking
        .execute(
            "WITH people AS (INSERT INTO persons(tenant_id,name,code,kind) SELECT 1,'Crowded Contact ' || i,'crowded_contact_' || i,'human' FROM generate_series(1,505) i RETURNING id) INSERT INTO address_attachments(tenant_id,address_id,person_id) SELECT 1,$1,id FROM people",
            &[&crowded_vendor.0],
        )
        .await?;
    proof
        .checking
        .execute(
            "INSERT INTO address_attachments(tenant_id,address_id,organisation_id) VALUES(1,$1,$2)",
            &[&crowded_vendor.0, &VENDOR],
        )
        .await?;
    proof
        .check_address_refused(
            db,
            &sam,
            &crowded_vendor,
            "Edit vendors",
            &[],
            "505 people plus vendor (#506)",
        )
        .await?;
    let crowded_archived = proof.office(&[]).await?;
    proof
        .checking
        .execute(
            "INSERT INTO address_attachments(tenant_id,address_id,person_id) SELECT 1,$1,person_id FROM address_attachments WHERE tenant_id=1 AND address_id=$2 AND person_id IS NOT NULL",
            &[&crowded_archived.0, &crowded_vendor.0],
        )
        .await?;
    proof
        .checking
        .execute(
            "INSERT INTO address_attachments(tenant_id,address_id,organisation_id) VALUES(1,$1,$2)",
            &[&crowded_archived.0, &archived_vendor],
        )
        .await?;
    proof
        .check_address_archived(
            db,
            &sam,
            &crowded_archived,
            &["Edit vendors", "permission"],
            "505 people plus archived vendor (#506)",
        )
        .await?;
    proof
        .refused(
            db,
            &sam,
            "a new company, before anything is saved",
            &[("core.company.create", json!({"name": "Half Finished"}))],
        )
        .await?;
    for (what, role_id, expected) in [
        (
            "linking a customer from the desk",
            customer,
            "Edit customers",
        ),
        (
            "linking a prospect from the desk",
            prospect,
            "Edit customers",
        ),
        ("linking a vendor from the desk", vendor, "Edit vendors"),
    ] {
        proof
            .refused_mentioning(
                db,
                &sam,
                what,
                expected,
                &[(
                    "core.company.relationship.assign",
                    link(DESK, UNLINKED, role_id),
                )],
            )
            .await?;
    }
    let partner_saved = proof
        .allowed(
            db,
            &sam,
            "linking a non-partner role (partner) from the desk",
            &[(
                "core.company.relationship.assign",
                link(DESK, UNLINKED, partner),
            )],
        )
        .await?;
    let partner_link_id = partner_saved["results"][0]["result"]["result"]["id"]
        .as_i64()
        .ok_or("missing partner link id")?;
    proof
        .allowed(
            db,
            &sam,
            "unlinking the partner role from the desk",
            &[(
                "core.company.relationship.unlink",
                json!({"relationship_id": partner_link_id, "version": 1}),
            )],
        )
        .await?;
    // Desk guidance in record_refusal follows reachable() (including all_desks).
    proof
        .checking
        .execute(
            "UPDATE users SET all_desks=true WHERE tenant_id=1 AND id=$1",
            &[&SAM],
        )
        .await?;
    {
        let scope = sam.scope(db).await?;
        let client = db.get().await?;
        let guidance = bilibi_company::record_refusal(&**client, &scope, SUBSIDIARY).await?;
        require(
            guidance.contains("Switch to it in the top bar first."),
            format!("all_desks user should be told to switch desks, got: {guidance}"),
        )?;
    }
    proof
        .check_address_refused(
            db,
            &sam,
            &shared_own,
            "tenant-wide company management",
            &["Switch to it", "for a desk"],
            "several own companies (all desks)",
        )
        .await?;
    proof
        .checking
        .execute(
            "UPDATE users SET all_desks=false WHERE tenant_id=1 AND id=$1",
            &[&SAM],
        )
        .await?;
    {
        let scope = sam.scope(db).await?;
        let client = db.get().await?;
        let guidance = bilibi_company::record_refusal(&**client, &scope, SUBSIDIARY).await?;
        require(
            guidance.contains("Ask an administrator for a desk here."),
            format!("single-desk user should be told to ask for a desk, got: {guidance}"),
        )?;
    }

    let desk_customer_link = proof
        .id(&format!(
            "SELECT id FROM company_relationships WHERE tenant_id=1 AND source_organisation_id={DESK} AND target_organisation_id={CUSTOMER} AND role_id={customer} AND unlinked_at IS NULL"
        ))
        .await?;
    let desk_vendor_link = proof
        .id(&format!(
            "SELECT id FROM company_relationships WHERE tenant_id=1 AND source_organisation_id={DESK} AND target_organisation_id={VENDOR} AND role_id={vendor} AND unlinked_at IS NULL"
        ))
        .await?;

    grants.assign_role(db, &manager, SAM, clerk, false).await?;
    for (job, role, right, other_right, theirs, others, other_link, code, other_code, other_perm) in [
        (
            "Sales",
            sales,
            customer,
            vendor,
            CUSTOMER,
            VENDOR,
            desk_vendor_link,
            CUSTOMERS,
            VENDORS,
            "Edit vendors",
        ),
        (
            "Supply chain",
            supply_chain,
            vendor,
            customer,
            VENDOR,
            CUSTOMER,
            desk_customer_link,
            VENDORS,
            CUSTOMERS,
            "Edit customers",
        ),
    ] {
        println!("== {job} adds and edits its own partners");
        // The role is enough by itself: Staff is taken away meanwhile.
        grants.assign_role(db, &manager, SAM, staff, false).await?;
        grants.assign_role(db, &manager, SAM, role, true).await?;
        let scope = sam.scope(db).await?;
        {
            let client = db.get().await?;
            require(
                bilibi_authz::holds(&**client, &scope, code).await?
                    && bilibi_authz::holds(&**client, &scope, "admin.affiliation.unlink").await?
                    && !bilibi_authz::holds(&**client, &scope, DELETE).await?
                    && !bilibi_authz::holds(&**client, &scope, other_code).await?,
                format!(
                    "{job} should hold {code} and admin.affiliation.unlink, and neither {other_code} nor {DELETE}"
                ),
            )?;
        }
        for id in [theirs, BOTH, UNLINKED] {
            proof.open(db, &sam, id).await?;
        }
        proof.closed(db, &sam, others, right).await?;
        proof.address_open(db, &sam, &[DESK, theirs]).await?;
        proof.address_open(db, &sam, &[theirs, BOTH]).await?;
        proof
            .address_closed(db, &sam, &[theirs, others], other_perm)
            .await?;
        // One plan is one decision: a step out of reach saves none of it.
        let (mine, not_mine) = (
            proof.office(&[theirs]).await?,
            proof.office(&[others]).await?,
        );
        let mixed = proof
            .write(
                db,
                &sam,
                &[
                    new_line(mine.clone(), "4 Hill Road"),
                    new_line(not_mine.clone(), "4 Hill Road"),
                ],
            )
            .await?;
        require(
            matches!(&mixed, Err(words) if words.contains(other_perm))
                && proof.saved_address(mine.0).await? == mine
                && proof.saved_address(not_mine.0).await? == not_mine,
            format!("a plan with both addresses answered {mixed:?}"),
        )?;
        println!("  refused: one plan that changes {theirs}'s and {others}'s addresses");
        for own in [SISTER, SUBSIDIARY, HOLDING] {
            proof.closed(db, &sam, own, right).await?;
        }
        // Only a current link from an own company opens partner reach:
        // linking from an outside company never opens the other side's partner.
        let external_saved = proof
            .allowed(
                db,
                &sam,
                &format!("an external link from {theirs} to {others}"),
                &[(
                    "core.company.relationship.assign",
                    link(theirs, others, right),
                )],
            )
            .await?;
        let external_id = external_saved["results"][0]["result"]["result"]["id"]
            .as_i64()
            .ok_or("missing external link id")?;
        proof.cannot_edit(db, &sam, others).await?;
        proof
            .allowed(
                db,
                &sam,
                "unlinking the external link",
                &[(
                    "core.company.relationship.unlink",
                    json!({"relationship_id": external_id, "version": 1}),
                )],
            )
            .await?;
        // Partner relationship roles require the matching partner right.
        proof
            .refused_mentioning(
                db,
                &sam,
                &format!("{job} assigning the other partner role from the desk"),
                other_perm,
                &[(
                    "core.company.relationship.assign",
                    link(DESK, UNLINKED, other_right),
                )],
            )
            .await?;
        proof
            .refused_mentioning(
                db,
                &sam,
                &format!("{job} creating and linking with the other partner role in one plan"),
                other_perm,
                &[
                    (
                        "core.company.create",
                        json!({"name": format!("{job} Refused Plan")}),
                    ),
                    (
                        "core.company.relationship.assign",
                        link(DESK, json!({"$ref": "1.id"}), other_right),
                    ),
                ],
            )
            .await?;
        for (what, key, input) in [
            (
                "updating dates on the other partner link",
                "core.company.relationship.update",
                json!({"relationship_id": other_link, "version": 1, "effective_from": "2026-01-01"}),
            ),
            (
                "ending the other partner link",
                "core.company.relationship.end",
                json!({"relationship_id": other_link, "version": 1, "effective_to": "2026-12-31"}),
            ),
            (
                "unlinking the other partner link",
                "core.company.relationship.unlink",
                json!({"relationship_id": other_link, "version": 1}),
            ),
        ] {
            proof
                .refused_mentioning(
                    db,
                    &sam,
                    &format!("{job} {what}"),
                    other_perm,
                    &[(key, input)],
                )
                .await?;
        }
        // Straight after creating, before anybody links it.
        let name = format!("{job} Partner");
        proof
            .allowed(
                db,
                &sam,
                "a new company",
                &[("core.company.create", json!({"name": name}))],
            )
            .await?;
        let added = proof
            .id(&format!(
                "SELECT id FROM companies WHERE tenant_id=1 AND name='{name}'"
            ))
            .await?;
        proof.open(db, &sam, added).await?;
        proof
            .allowed(
                db,
                &sam,
                "one plan: a company, its address, its contact and the link",
                &[
                    (
                        "core.company.create",
                        json!({"name": format!("{job} One Plan")}),
                    ),
                    (
                        "core.address.company.create_and_attach",
                        address(json!({"$ref": "1.id"})),
                    ),
                    (
                        "core.affiliation.contact.create",
                        contact(json!({"$ref": "1.id"}), &format!("{job} Person")),
                    ),
                    (
                        "core.company.relationship.assign",
                        link(DESK, json!({"$ref": "1.id"}), right),
                    ),
                ],
            )
            .await?;
        let planned = proof
            .id(&format!(
                "SELECT id FROM companies WHERE tenant_id=1 AND name='{job} One Plan'"
            ))
            .await?;
        proof.edits(db, &sam, planned, "+60 3 3333 3333").await?;

        let branch_name = format!("{job} Branch");
        proof
            .allowed(
                db,
                &sam,
                "a branch company under a partner, with a contact",
                &[
                    (
                        "core.company.create",
                        json!({"name": branch_name, "parent_id": theirs}),
                    ),
                    (
                        "core.affiliation.contact.create",
                        contact(json!({"$ref": "1.id"}), &format!("{job} Branch Person")),
                    ),
                ],
            )
            .await?;
        let branch = proof
            .id(&format!(
                "SELECT id FROM companies WHERE tenant_id=1 AND name='{branch_name}'"
            ))
            .await?;
        let (branch_ver, _) = proof.company(branch).await?;
        proof
            .allowed(
                db,
                &sam,
                "moving a partner branch to another company outside the organisation",
                &[(
                    "core.company.company.change_parent",
                    json!({"company_id": branch, "version": branch_ver, "parent_id": UNLINKED}),
                )],
            )
            .await?;
        let (branch_ver, _) = proof.company(branch).await?;
        proof
            .allowed(
                db,
                &sam,
                "clearing a partner branch's parent outside the organisation",
                &[(
                    "core.company.company.change_parent",
                    json!({"company_id": branch, "version": branch_ver, "parent_id": null}),
                )],
            )
            .await?;

        println!("== {job} cannot change the organisation's own hierarchy");
        let (version, _) = proof.company(DESK).await?;
        proof
            .refused(
                db,
                &sam,
                "detaching the desk's company from its parent",
                &[(
                    "core.company.company.change_parent",
                    json!({"company_id": DESK, "version": version, "parent_id": null}),
                )],
            )
            .await?;
        let (theirs_ver, _) = proof.company(theirs).await?;
        proof
            .refused(
                db,
                &sam,
                "moving a partner under the desk company",
                &[(
                    "core.company.company.change_parent",
                    json!({"company_id": theirs, "version": theirs_ver, "parent_id": DESK}),
                )],
            )
            .await?;
        proof
            .refused(
                db,
                &sam,
                "a new company under the desk company",
                &[(
                    "core.company.create",
                    json!({"name": format!("{job} Desk Subsidiary"), "parent_id": DESK}),
                )],
            )
            .await?;
        // Even when the desk company has no parent, attaching it under an
        // outside company requires tenant-wide company management.
        proof
            .checking
            .execute(
                "UPDATE companies SET parent_id=NULL WHERE tenant_id=1 AND id=$1",
                &[&DESK],
            )
            .await?;
        let (desk_root_ver, _) = proof.company(DESK).await?;
        proof
            .refused(
                db,
                &sam,
                "setting a partner as parent of the desk company",
                &[(
                    "core.company.company.change_parent",
                    json!({"company_id": DESK, "version": desk_root_ver, "parent_id": theirs}),
                )],
            )
            .await?;
        proof
            .checking
            .execute(
                "UPDATE companies SET parent_id=$2 WHERE tenant_id=1 AND id=$1",
                &[&DESK, &HOLDING],
            )
            .await?;
        proof
            .refused(
                db,
                &sam,
                "a new company inside the group, with a contact",
                &[
                    (
                        "core.company.create",
                        json!({"name": format!("{job} Subsidiary"), "parent_id": SUBSIDIARY}),
                    ),
                    (
                        "core.affiliation.contact.create",
                        contact(json!({"$ref": "1.id"}), "Nora Contact"),
                    ),
                ],
            )
            .await?;

        println!("== {job} does not set a company up");
        require(
            matches!(
                app.company
                    .assign_primary_company(db, &scope, theirs, true)
                    .await,
                Err(bilibi_company::WriteError::Access(Error::Forbidden))
            ),
            format!("{job} changed the primary company"),
        )?;
        require(
            matches!(
                app.user.set_desk(db, &scope, theirs, SAM, true).await,
                Err(Error::Forbidden)
            ),
            format!("{job} gave a desk"),
        )?;
        println!("  refused: the primary company and a desk");
        proof
            .refused(
                db,
                &sam,
                "a partner's time zone",
                &[(
                    "core.company.time_zone.set",
                    json!({"company_id": theirs, "time_zone": "Asia/Tokyo"}),
                )],
            )
            .await?;
        grants.assign_role(db, &manager, SAM, role, false).await?;
        grants.assign_role(db, &manager, SAM, staff, true).await?;
        proof.cannot_edit(db, &sam, theirs).await?;
    }

    println!("== HR creates desk contacts without unlinking affiliations");
    let hr = proof
        .id("SELECT id FROM roles WHERE tenant_id=1 AND code='hr' AND is_system")
        .await?;
    grants.assign_role(db, &manager, SAM, staff, false).await?;
    grants.assign_role(db, &manager, SAM, hr, true).await?;
    {
        let scope = sam.scope(db).await?;
        let client = db.get().await?;
        require(
            bilibi_authz::holds(&**client, &scope, "admin.affiliation.create").await?
                && bilibi_authz::holds(&**client, &scope, "admin.affiliation.update").await?
                && bilibi_authz::holds(&**client, &scope, "admin.affiliation.prove").await?
                && !bilibi_authz::holds(&**client, &scope, "admin.affiliation.unlink").await?,
            "HR should hold create/update/prove on affiliations and not admin.affiliation.unlink",
        )?;
    }
    let hr_contact = proof
        .allowed(
            db,
            &sam,
            "an HR contact at the desk",
            &[(
                "core.affiliation.contact.create",
                contact(DESK, "HR Contact"),
            )],
        )
        .await?;
    let hr_affiliation_id = hr_contact["results"][0]["result"]["result"]["affiliation"]["id"]
        .as_i64()
        .ok_or("missing HR affiliation id")?;
    proof
        .refused(
            db,
            &sam,
            "HR unlinking a desk affiliation",
            &[(
                "core.affiliation.unlink",
                json!({"affiliation_id": hr_affiliation_id, "version": 1}),
            )],
        )
        .await?;
    grants.assign_role(db, &manager, SAM, hr, false).await?;
    grants.assign_role(db, &manager, SAM, staff, true).await?;

    println!("== The company permissions alone reach what they did before");
    let created = grants
        .create_role_with_capabilities(
            db,
            &manager,
            &NewRole {
                company_id: Some(DESK),
                name: "Records Desk".into(),
                code: "records_desk".into(),
                description: "Keeps company records".into(),
            },
            &[VIEW.into(), CREATE.into(), UPDATE.into(), DELETE.into()],
        )
        .await?;
    let records = match created {
        CreatedRole::Created(id) => id,
        CreatedRole::Refused(errors) => {
            return Err(format!("the custom role was refused: {errors:?}").into());
        }
    };
    grants.assign_role(db, &manager, SAM, staff, false).await?;
    grants.assign_role(db, &manager, SAM, records, true).await?;
    proof.edits(db, &sam, DESK, "+60 3 4444 4444").await?;
    for id in [SISTER, SUBSIDIARY, CUSTOMER, VENDOR, UNLINKED] {
        proof.cannot_edit(db, &sam, id).await?;
    }

    println!("== The tenant-wide right, once assigned, opens every company");
    grants
        .set_direct(
            db,
            &manager,
            SAM,
            TENANT_WIDE,
            Some(Direct::Allow(bilibi_authz::Reach::All)),
        )
        .await?;
    for id in [SISTER, SUBSIDIARY, HOLDING, CUSTOMER, VENDOR] {
        proof.edits(db, &sam, id, "+60 3 5555 5555").await?;
    }
    // This person's own role keeps companies, not addresses. The clerk role adds those.
    grants.assign_role(db, &manager, SAM, clerk, true).await?;
    proof
        .address_open(db, &sam, &[DESK, SISTER, HOLDING, CUSTOMER, VENDOR])
        .await?;
    proof
        .check_address_archived(
            db,
            &sam,
            &archived_vendor_address,
            &["Edit vendors", "permission"],
            "archived vendor with tenant-wide reach",
        )
        .await?;
    grants.assign_role(db, &manager, SAM, clerk, false).await?;
    proof
        .allowed(
            db,
            &sam,
            "creating a subsidiary under the desk company with tenant-wide reach",
            &[(
                "core.company.create",
                json!({"name": "Tenant Wide Subsidiary", "parent_id": DESK}),
            )],
        )
        .await?;
    let tw_link = proof
        .allowed(
            db,
            &sam,
            "linking a customer from the desk with tenant-wide reach",
            &[(
                "core.company.relationship.assign",
                link(DESK, UNLINKED, customer),
            )],
        )
        .await?;
    let tw_link_id = tw_link["results"][0]["result"]["result"]["id"]
        .as_i64()
        .ok_or("missing tenant-wide link id")?;
    proof
        .allowed(
            db,
            &sam,
            "unlinking a customer from the desk with tenant-wide reach",
            &[(
                "core.company.relationship.unlink",
                json!({"relationship_id": tw_link_id, "version": 1}),
            )],
        )
        .await?;
    grants
        .set_direct(db, &manager, SAM, TENANT_WIDE, None)
        .await?;
    proof.cannot_edit(db, &sam, SUBSIDIARY).await?;

    println!("== Tenant-setup operator files stay bounded to the tenant's own companies");
    {
        let t2_own = proof
            .id("SELECT company_id FROM tenant_primary_companies WHERE tenant_id=2")
            .await?;
        let t2_partner = proof
            .id("INSERT INTO companies(tenant_id,name,code,status) VALUES(2,'Tenant 2 Partner','t2_partner','active') RETURNING id")
            .await?;
        let client = db.get().await?;
        let setup = auth.for_tenant_setup(&**client, &manager, 2).await?;
        bilibi_company::FILES
            .authorize(
                &**client,
                &setup,
                OrganisationId::new(t2_own)?,
                FileOperation::Read,
                None,
            )
            .await?;
        bilibi_company::FILES
            .authorize(
                &**client,
                &setup,
                OrganisationId::new(t2_own)?,
                FileOperation::Create,
                None,
            )
            .await?;
        for op in [FileOperation::Read, FileOperation::Create] {
            let denied = bilibi_company::FILES
                .authorize(
                    &**client,
                    &setup,
                    OrganisationId::new(t2_partner)?,
                    op,
                    None,
                )
                .await;
            require(
                matches!(denied, Err(Error::Forbidden)),
                format!("setup operator {op:?} on outside company was {denied:?}"),
            )?;
        }
        println!("  allowed on tenant 2's own company; refused on its outside company");
    }

    println!(
        "PASS: Staff keeps personal work, Sales customers, Supply chain vendors, and the organisation's other companies need the assigned right"
    );
    Ok(())
}
