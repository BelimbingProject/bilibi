use super::{Failure, Person};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio_postgres::Client;

const PRODUCT: &str = "core.product.create";
const COMPANY: &str = "core.company.create";
const TYPES: &str = "base.bulk_data.types";
const PREVIEW: &str = "base.bulk_data.import.preview";
const START: &str = "base.bulk_data.import.start";
const ADDRESS: &str = "core.address.create";
const TEAM: &str = "core.team.create";

fn listed(types: &Value, key: &str) -> bool {
    types
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["key"] == key)
}

fn product(types: &Value) -> Option<&Value> {
    types
        .as_array()?
        .iter()
        .find(|entry| entry["key"] == PRODUCT)
}

async fn check_repeated_code(
    admin: &Person<'_>,
    db: &mut Db,
    run: i64,
    mapping: &Value,
) -> Result<(), Failure> {
    let checked = admin.pass(db, PREVIEW, run, mapping).await?;
    let rows = admin
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id": run, "pass": "preview", "outcome": "error"}),
        )
        .await?;
    if checked.preview.create != 1 || checked.preview.error != 1 || rows[0]["row"] != 2 {
        return Err("The import check should accept the first code and refuse row 2.".into());
    }
    Ok(())
}

pub(super) async fn walk(admin: &Person<'_>, db: &mut Db, sql: &Client) -> Result<(), Failure> {
    let tenant = admin.scope.tenant();
    let user = admin.scope.user();
    let bytes =
        b"Code,Name,Kind,Unit,Category\r\nBULK-WALK,Imported Widget,goods,each,Physical\r\nBULK-WALK,Second Widget,goods,each,Physical\r\n";
    if product(&admin.read(db, TYPES, json!({})).await?).is_some()
        || admin
            .upload(db, PRODUCT, "products.csv", bytes)
            .await
            .is_ok()
    {
        return Err("someone without the product write grant could access the import".into());
    }
    sql.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'products.manage',true)",
        &[&tenant, &user],
    ).await?;
    if product(&admin.read(db, TYPES, json!({})).await?).is_none() {
        return Err("the permitted Product import was not discovered".into());
    }
    let id = admin.upload(db, PRODUCT, "products.csv", bytes).await?;
    let mapping = json!({"fields": [
        {"field": "code", "column": "Code"},
        {"field": "name", "column": "Name"},
        {"field": "kind", "column": "Kind"},
        {"field": "base_unit", "column": "Unit"},
        {"field": "category", "column": "Category"}
    ]});
    check_repeated_code(admin, db, id, &mapping).await?;
    let before = sql
        .query_opt(
            "SELECT id FROM core_products WHERE tenant_id=$1 AND code='BULK-WALK'",
            &[&tenant],
        )
        .await?;
    if before.is_some() {
        return Err("The Product check created a record.".into());
    }
    let run = admin.pass(db, START, id, &mapping).await?;
    let observed = sql.query_one(
        "SELECT EXISTS(SELECT 1 FROM core_products WHERE tenant_id=$1 AND code='BULK-WALK' AND name='Imported Widget' AND category='Physical'), EXISTS(SELECT 1 FROM base_audit_mutations WHERE tenant_id=$1 AND trace_id=$2 AND auditable_type='product' AND actor_id=$3)",
        &[&tenant, &run.trace_id, &user],
    ).await?;
    if run.run.create != 1
        || run.run.error != 1
        || !observed.get::<_, bool>(0)
        || !observed.get::<_, bool>(1)
    {
        return Err("the discovered import did not create and audit the allowed product".into());
    }
    let id = admin
        .upload(
            db,
            COMPANY,
            "companies.csv",
            b"Code,Name\r\nBULK-COMPANY,First Discovered Company\r\nBULK-COMPANY,Another Discovered Company\r\n",
        )
        .await?;
    let mapping = json!({"fields": [
        {"field": "code", "column": "Code"},
        {"field": "name", "column": "Name"}
    ]});
    check_repeated_code(admin, db, id, &mapping).await?;
    let before = sql
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code='BULK-COMPANY'",
            &[&tenant],
        )
        .await?;
    if before.is_some() {
        return Err("The Company check created a record.".into());
    }
    let run = admin.pass(db, START, id, &mapping).await?;
    let saved: String = sql
        .query_one(
            "SELECT name FROM companies WHERE tenant_id=$1 AND code='BULK-COMPANY'",
            &[&tenant],
        )
        .await?
        .get(0);
    if run.run.create != 1 || run.run.error != 1 || saved != "First Discovered Company" {
        return Err(
            "Company import should create the first company and refuse its repeated code".into(),
        );
    }
    println!("Discovered CSV imports refused repeated codes for Products and Companies during both check and import.");
    Ok(())
}

pub(super) async fn queue_restricted_company(
    manager: &Person<'_>,
    administrator: &bilibi_tenancy::Scope,
    db: &mut Db,
    sql: &Client,
) -> Result<i64, Failure> {
    let id = manager
        .upload(
            db,
            COMPANY,
            "company-restricted-after-approval.csv",
            b"Code,Name,Tax ID\r\nBULK-RESTRICTED,Restricted Company,TAX-WALK\r\n",
        )
        .await?;
    let version = manager.run(db, id).await.version;
    manager
        .write(
            db,
            START,
            json!({"run_id": id, "version": version, "mapping": {"fields": [
                {"field": "code", "column": "Code"},
                {"field": "name", "column": "Name"},
                {"field": "tax_id", "value": "TAX-WALK"}
            ]}}),
        )
        .await?;
    let role: i64 = sql
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='manager'",
            &[&manager.scope.tenant()],
        )
        .await?
        .get(0);
    let restrictions = manager
        .browser
        .app
        .services
        .get::<bilibi_authz::restrictions::FieldRestrictions>("base/authz.field_restrictions")?;
    restrictions
        .put(db, administrator, "companies", "tax_id", &[role])
        .await?;
    Ok(id)
}

pub(super) async fn check_restricted_company(
    manager: &Person<'_>,
    db: &mut Db,
    sql: &Client,
    id: i64,
) -> Result<(), Failure> {
    let run = manager.settle(db, id).await;
    let rows = manager
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id": id, "pass": "run", "outcome": "error"}),
        )
        .await?;
    let exists = sql
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code='BULK-RESTRICTED'",
            &[&manager.scope.tenant()],
        )
        .await?
        .is_some();
    if run.state != bilibi_bulk_data::RunState::Completed
        || run.run.error != 1
        || exists
        || !rows[0]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("tax_id:"))
    {
        return Err(
            "The queued Company row should be refused after Tax ID becomes restricted.".into(),
        );
    }
    let get = manager
        .read(db, "base.bulk_data.import.get", json!({"run_id": id}))
        .await?;
    let list = manager
        .read(db, "base.bulk_data.import.list", json!({}))
        .await?;
    let listed = list
        .as_array()
        .and_then(|runs| runs.iter().find(|run| run["id"] == id))
        .ok_or("The restricted run was missing from import history.")?;
    for response in [&get, listed] {
        let fields = response["mapping"]["fields"]
            .as_array()
            .ok_or("The run lost its mapping.")?;
        if !fields
            .iter()
            .any(|field| field["field"] == "code" && field["column"] == "Code")
            || !fields
                .iter()
                .any(|field| field["field"] == "tax_id" && field.get("value").is_none())
            || response["result"]["error"] != 1
        {
            return Err("Import history should retain the result and mapping without the restricted fixed value.".into());
        }
    }
    println!("Company import refused a Tax ID restricted after approval without creating the company, and history hid the fixed value.");
    Ok(())
}

pub(super) async fn structured(
    manager: &Person<'_>,
    administrator: &Person<'_>,
    db: &mut Db,
    sql: &Client,
) -> Result<(), Failure> {
    let tenant = manager.scope.tenant();
    let user = manager.scope.user();
    let types = manager.read(db, TYPES, json!({})).await?;
    for key in [
        ADDRESS,
        "core.address.company.create_and_attach",
        "core.address.person.create_and_attach",
    ] {
        if !listed(&types, key) {
            return Err(format!("The eligible structured contract {key} is missing.").into());
        }
    }
    if listed(&types, "core.person.create") || !listed(&types, "core/person.contacts") {
        return Err("Contacts should offer the enriched import once.".into());
    }
    administrator
        .write(
            db,
            "base.custom_fields.define",
            json!({"record_type":"person","key":"import_note","label":"Import note","kind":"text"}),
        )
        .await?;
    sql.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'admin.person.import',false)",
        &[&tenant, &user],
    ).await?;
    let types = manager.read(db, TYPES, json!({})).await?;
    if !listed(&types, "core.person.create") || listed(&types, "core/person.contacts") {
        return Err("Contacts with create permission should offer the basic import.".into());
    }
    let mapping = json!({"fields":[
        {"field":"name","column":"Name"},
        {"field":"kind","value":"human"},
        {"field":"cf_import_note","value":"Saved with create permission"}
    ],"source_key":"Ref"});
    let run = manager
        .upload(
            db,
            "core.person.create",
            "basic-contacts.csv",
            b"Ref,Name\r\nC1,Basic Import Contact\r\n",
        )
        .await?;
    if manager.pass(db, START, run, &mapping).await?.run.create != 1
        || !sql.query_one(
            "SELECT EXISTS(SELECT 1 FROM persons WHERE tenant_id=$1 AND name='Basic Import Contact' AND custom_fields->>'import_note'='Saved with create permission')",
            &[&tenant],
        ).await?.get::<_, bool>(0)
    {
        return Err("The basic Contact import did not save the custom field with its create grant.".into());
    }
    let child_type = "core/affiliation.affiliations";
    let parents = manager
        .bulk
        .parents(sql, &manager.scope, child_type)
        .await?;
    if !parents
        .get("person_id")
        .is_some_and(|runs| runs.iter().any(|parent| parent.id == run))
    {
        return Err(
            "The completed basic Contact import is missing from Affiliation parents.".into(),
        );
    }
    sql.execute(
        "INSERT INTO base_bulk_data_runs(tenant_id,company_id,record_type,started_by,file_name,header,row_count,state,pass,finished_at) \
         SELECT tenant_id,company_id,record_type,started_by,'newer-import.csv','[]'::jsonb,0,'completed','run',now() \
         FROM base_bulk_data_runs CROSS JOIN generate_series(1,50) WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &run],
    ).await?;
    let parents = manager
        .bulk
        .parents(sql, &manager.scope, child_type)
        .await?;
    if !parents
        .get("person_id")
        .is_some_and(|runs| runs.len() == 50 && runs.iter().all(|parent| parent.id > run))
    {
        return Err("The parent picker should offer only the 50 newer completed imports.".into());
    }
    let child = manager
        .upload(
            db,
            child_type,
            "basic-contact-affiliations.csv",
            b"Ref,Title\r\nC1,Buyer\r\n",
        )
        .await?;
    let company = manager.scope.current_company().ok_or("no workplace")?;
    let mapping = json!({"fields":[
        {"field":"person_id","column":"Ref","parent_run":run},
        {"field":"organisation_id","value":company.get().to_string()},
        {"field":"title","column":"Title"}
    ]});
    if manager.pass(db, PREVIEW, child, &mapping).await?.preview.create != 1
        || manager.pass(db, START, child, &mapping).await?.run.create != 1
        || !sql.query_one(
            "SELECT EXISTS(SELECT 1 FROM person_affiliations a JOIN persons p ON p.tenant_id=a.tenant_id AND p.id=a.person_id WHERE a.tenant_id=$1 AND a.organisation_id=$2 AND p.name='Basic Import Contact' AND a.title='Buyer')",
            &[&tenant, &company.get()],
        ).await?.get::<_, bool>(0)
    {
        return Err("The Affiliation import did not link the contact from the basic parent.".into());
    }
    sql.execute(
        "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability='admin.person.import'",
        &[&tenant, &user],
    ).await?;
    sql.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'admin.affiliation.import',false)",
        &[&tenant, &user],
    ).await?;
    let types = manager.read(db, TYPES, json!({})).await?;
    if !listed(&types, "core.affiliation.create")
        || !listed(&types, "core.affiliation.contact.create")
        || listed(&types, child_type)
    {
        return Err("The Affiliation create grant should expose the two basic targets.".into());
    }
    let namecard_run = manager
        .upload(
            db,
            "core.affiliation.contact.create",
            "namecards.csv",
            b"Name\r\nNamecard Import Contact\r\n",
        )
        .await?;
    let namecard_mapping = json!({"fields":[
        {"field":"name","column":"Name"},
        {"field":"organisation_id","value":company.get().to_string()}
    ]});
    if manager.pass(db, START, namecard_run, &namecard_mapping).await?.run.create != 1
        || !sql.query_one(
            "SELECT EXISTS(SELECT 1 FROM person_affiliations a JOIN persons p ON p.tenant_id=a.tenant_id AND p.id=a.person_id WHERE a.tenant_id=$1 AND a.organisation_id=$2 AND p.name='Namecard Import Contact')",
            &[&tenant, &company.get()],
        ).await?.get::<_, bool>(0)
    {
        return Err("Importing a namecard should create a person and their work affiliation.".into());
    }
    sql.execute(
        "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability='admin.affiliation.import'",
        &[&tenant, &user],
    ).await?;
    let role: i64 = sql
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='manager'",
            &[&tenant],
        )
        .await?
        .get(0);
    check_company_custom_patch(manager, administrator, db, sql, role).await?;
    manager
        .browser
        .app
        .services
        .get::<bilibi_authz::restrictions::FieldRestrictions>("base/authz.field_restrictions")?
        .put(db, &administrator.scope, "addresses", "phone", &[role])
        .await?;
    let schema = manager
        .read(db, "base.bulk_data.schema", json!({"record_type": ADDRESS}))
        .await?;
    let address_fields = schema["input_schema"]["properties"]["address"]["properties"]
        .as_object()
        .ok_or("missing structured address schema")?;
    if address_fields.contains_key("phone")
        || !address_fields.contains_key("line1")
        || schema.get("restricted").is_some()
    {
        return Err("The live Address schema should omit the restricted property.".into());
    }
    let bytes = b"Label,Address line 1\r\nBulk Structured Office,1 Example Way\r\n";
    let run = manager.upload(db, ADDRESS, "addresses.csv", bytes).await?;
    let mapping = json!({"fields":[
        {"field":"address.label","column":"Label"},
        {"field":"address.line1","column":"Address line 1"}
    ]});
    let checked = manager.pass(db, PREVIEW, run, &mapping).await?;
    let saved = manager.pass(db, START, run, &mapping).await?;
    let row = sql.query_one(
        "SELECT line1, phone FROM addresses WHERE tenant_id=$1 AND label='Bulk Structured Office'",
        &[&tenant],
    ).await?;
    if checked.preview.create != 1
        || checked.preview.error != 0
        || saved.run.create != 1
        || saved.run.error != 0
        || row.get::<_, Option<String>>(0).as_deref() != Some("1 Example Way")
        || row.get::<_, Option<String>>(1).is_some()
    {
        return Err("The address import should create an address from plain flattened columns without touching restricted phone.".into());
    }
    // Two-user shared-run masking: administrator imports flattened address.phone,
    // while manager (restricted from addresses.phone) must not see it in CSV
    // sample rows, failed-rows CSV, saved row snapshots, source keys, or messages.
    let shared_bytes = b"Label,Address line 1,Phone,Country\r\nAdmin Shared Office,10 Admin Way,+1-555-0199,\r\nAdmin Bad Office,20 Admin Way,+1-555-9999,ZZ\r\n";
    let admin_run_id = administrator
        .upload(db, ADDRESS, "admin-addresses.csv", shared_bytes)
        .await?;
    let admin_mapping = json!({
        "fields": [
            {"field": "address.label", "column": "Label"},
            {"field": "address.line1", "column": "Address line 1"},
            {"field": "address.phone", "column": "Phone"},
            {"field": "address.country_iso", "column": "Country"}
        ],
        "source_key": "Phone"
    });
    let admin_preview = administrator
        .pass(db, PREVIEW, admin_run_id, &admin_mapping)
        .await?;
    if admin_preview.preview.create != 1 || admin_preview.preview.error != 1 {
        return Err(format!(
            "Administrator's shared address preview should check 1 and fail 1, got {:?}",
            admin_preview.preview
        )
        .into());
    }
    let pages = manager
        .browser
        .app
        .services
        .get::<bilibi_ui::page::PageService<bilibi_tenancy::Scope, bilibi_database::Error>>(
            "base/bulk_data.pages",
        )?;
    let path = std::collections::HashMap::from([("id".to_owned(), admin_run_id.to_string())]);
    let query = std::collections::HashMap::new();
    let rendered = pages
        .0
        .render(bilibi_ui::page::PageRequest {
            db,
            scope: Some(&manager.scope),
            operation: "detail",
            path: &path,
            query: &query,
            body: &[],
            framed: false,
        })
        .await?;
    if !rendered.html.contains("Admin Shared Office")
        || rendered.html.contains("555-0199")
        || rendered.html.contains("555-9999")
    {
        return Err(
            "Manager's shared /imports/{id} page must show non-restricted sample cells and mask restricted address.phone."
                .into(),
        );
    }
    let admin_run = administrator
        .pass(db, START, admin_run_id, &admin_mapping)
        .await?;
    if admin_run.run.create != 1 || admin_run.run.error != 1 {
        return Err(format!(
            "Administrator's shared address run should create 1 and fail 1, got {:?}",
            admin_run.run
        )
        .into());
    }
    let (_, failed_bytes, _) = manager
        .bulk
        .failed_rows(
            db,
            &manager.scope,
            admin_run.id,
            bilibi_bulk_data::Pass::Run,
        )
        .await?;
    let failed_csv = String::from_utf8(failed_bytes)?;
    if failed_csv.contains("555-9999") || failed_csv.contains("555-0199") {
        return Err(format!(
            "Manager's failed-rows CSV leaked restricted address.phone: {failed_csv}"
        )
        .into());
    }
    let manager_rows = manager
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id": admin_run.id, "pass": "run"}),
        )
        .await?;
    let manager_list = manager_rows
        .as_array()
        .ok_or("Expected array of shared rows for manager.")?;
    if manager_list.len() != 2
        || manager_list.iter().any(|row| {
            !row["source_key"].is_null()
                || !row["message"].is_null()
                || row.to_string().contains("555-0199")
                || row.to_string().contains("555-9999")
        })
    {
        return Err(
            "Manager's saved row snapshots, source keys, and messages must mask restricted address.phone."
                .into(),
        );
    }
    let admin_rows = administrator
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id": admin_run.id, "pass": "run"}),
        )
        .await?;
    let admin_list = admin_rows
        .as_array()
        .ok_or("Expected array of shared rows for administrator.")?;
    if admin_list.len() != 2
        || !admin_list
            .iter()
            .any(|row| row["source_key"] == "+1-555-0199")
        || !admin_list.iter().any(|row| row["message"].is_string())
    {
        return Err(
            "Unrestricted administrator should still see source_key and failure message on their own run."
                .into(),
        );
    }
    bilibi_picklists::provision_deployment(sql, tenant).await?;
    sql.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,'teams.manage',true) ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
        &[&tenant, &user],
    ).await?;
    let teams = format!("Name,Leads\r\nStructured Team,[{user}]\r\n");
    let run = manager
        .upload(db, TEAM, "teams.csv", teams.as_bytes())
        .await?;
    let mapping =
        json!({"fields":[{"field":"name","column":"Name"},{"field":"leads","column":"Leads"}]});
    let checked = manager.pass(db, PREVIEW, run, &mapping).await?;
    let saved = manager.pass(db, START, run, &mapping).await?;
    let lead: bool = sql.query_one(
        "SELECT m.lead FROM core_teams t JOIN core_team_members m ON m.tenant_id=t.tenant_id AND m.team_id=t.id WHERE t.tenant_id=$1 AND t.name='Structured Team' AND m.user_id=$2",
        &[&tenant, &user],
    ).await?.get(0);
    if checked.preview.create != 1 || saved.run.create != 1 || !lead {
        return Err("The Team import should create the team with its array of leads.".into());
    }
    println!("Structured CSV created an address and a team, refused a restricted property and a wrong JSON shape, and offered basic Contacts without the import enrichment grant.");
    Ok(())
}

async fn check_company_custom_patch(
    manager: &Person<'_>,
    administrator: &Person<'_>,
    db: &mut Db,
    sql: &Client,
    role: i64,
) -> Result<(), Failure> {
    const PRIVATE_NOTE: &str = "Legacy private company note";
    administrator
        .write(
            db,
            "base.custom_fields.define",
            json!({"record_type":"company","key":"internal_note","label":"Internal note","kind":"text"}),
        )
        .await?;
    let services = &manager.browser.app.services;
    services
        .get::<bilibi_authz::restrictions::FieldRestrictions>("base/authz.field_restrictions")?
        .put(
            db,
            &administrator.scope,
            "companies",
            "cf_internal_note",
            &[role],
        )
        .await?;
    let types = manager.read(db, TYPES, json!({})).await?;
    let fields = types
        .as_array()
        .and_then(|types| types.iter().find(|entry| entry["key"] == COMPANY))
        .and_then(|entry| entry["fields"].as_array())
        .ok_or("Company import is unavailable")?;
    if fields
        .iter()
        .any(|field| matches!(field["name"].as_str(), Some("custom" | "cf_internal_note")))
    {
        return Err("The Company import exposed a raw custom patch or restricted note.".into());
    }
    let id = manager.upload(db, COMPANY, "company-custom.csv",
        b"Name,Custom\r\nCompany with a private note,\"[{\"\"key\"\":\"\"internal_note\"\",\"\"value\"\":\"\"CSV private note\"\"}]\"\r\n").await?;
    let patch = json!([{"key":"internal_note","value":PRIVATE_NOTE}]).to_string();
    let fixed =
        json!({"fields":[{"field":"name","column":"Name"},{"field":"custom","value":patch}]});
    let column =
        json!({"fields":[{"field":"name","column":"Name"},{"field":"custom","column":"Custom"}]});
    let version = manager.run(db, id).await.version;
    for mapping in [&fixed, &column] {
        for operation in [PREVIEW, START] {
            let answer = manager
                .write(
                    db,
                    operation,
                    json!({"run_id":id,"version":version,"mapping":mapping}),
                )
                .await;
            if !answer.is_err_and(|error| error.contains("fields.custom")) {
                return Err("An import accepted a raw Company custom patch.".into());
            }
        }
    }
    let saved: i64 = sql.query_one(
        "INSERT INTO base_bulk_data_mappings(tenant_id,record_type,name,columns,mapping,created_by) \
         SELECT tenant_id,record_type,'Legacy company mapping','[\"Name\"]'::jsonb,$3,started_by \
         FROM base_bulk_data_runs WHERE tenant_id=$1 AND id=$2 RETURNING id",
        &[&manager.scope.tenant(), &id, &fixed],
    ).await?.get(0);
    sql.execute(
        "UPDATE base_bulk_data_runs SET mapping=$3 WHERE tenant_id=$1 AND id=$2",
        &[&manager.scope.tenant(), &id, &fixed],
    )
    .await?;
    let history = manager
        .read(db, "base.bulk_data.import.get", json!({"run_id":id}))
        .await?;
    let mappings = manager
        .read(
            db,
            "base.bulk_data.mapping.list",
            json!({"record_type":COMPANY}),
        )
        .await?;
    if history.to_string().contains(PRIVATE_NOTE)
        || mappings
            .as_array()
            .is_none_or(|mappings| mappings.iter().any(|mapping| mapping["id"] == saved))
    {
        return Err(
            "Company import history or saved mappings exposed a legacy custom patch.".into(),
        );
    }
    let pages =
        services.get::<PageService<Scope, bilibi_database::Error>>("base/bulk_data.pages")?;
    let mut page = pages
        .0
        .mount(PageRequest {
            db,
            operation: "detail",
            scope: Some(&manager.scope),
            path: &HashMap::from([("id".into(), id.to_string())]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("Company import page did not mount")?;
    let apply = json!({"type":"apply_mapping","saved[id]":saved.to_string()});
    for input in [LiveInput::Refresh, LiveInput::Event(&apply)] {
        let body = page
            .update(LiveRequest {
                db,
                scope: &manager.scope,
                credential: manager.browser.token,
                input,
            })
            .await?;
        if body.html.contains(PRIVATE_NOTE) || body.html.contains("Legacy company mapping") {
            return Err("The Company import editor exposed a legacy custom patch.".into());
        }
    }
    println!("Company custom patches were refused and legacy values stayed hidden.");
    Ok(())
}

async fn allow(sql: &Client, tenant: i64, user: i64, capability: &str) -> Result<(), Failure> {
    sql.execute(
        "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,$3,true) ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
        &[&tenant, &user, &capability],
    )
    .await?;
    Ok(())
}

fn entry<'a>(types: &'a Value, key: &str) -> Option<&'a Value> {
    types.as_array()?.iter().find(|entry| entry["key"] == key)
}

fn field_names(entry: &Value) -> Vec<&str> {
    entry["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|field| field["name"].as_str())
        .collect()
}

fn choices_of(entry: &Value, name: &str) -> Vec<String> {
    entry["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|field| field["name"] == name)
        .and_then(|field| field["choices"].as_array())
        .map(|choices| {
            choices
                .iter()
                .filter_map(|choice| choice.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Discovery, live pick lists, document fields and source-key redaction from
/// the operation contracts. The viewer's extra grants stay; the manager's
/// email restriction is removed before return. Imports run as the manager;
/// the viewer has no desk, and a run needs none (ADR 19).
pub(super) async fn contracts(
    manager: &Person<'_>,
    viewer: &Person<'_>,
    administrator: &Person<'_>,
    db: &mut Db,
    sql: &Client,
) -> Result<(), Failure> {
    let tenant = viewer.scope.tenant();
    let viewer_id = viewer.scope.user();
    let manager_id = manager.scope.user();
    sql.execute(
        "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES($1,$2,1) ON CONFLICT DO NOTHING",
        &[&tenant, &viewer_id],
    )
    .await?;
    allow(sql, tenant, viewer_id, "admin.import.view").await?;
    allow(sql, tenant, viewer_id, "admin.import.create").await?;
    let hidden = [
        "core.company.relationship_role.create",
        "core.product.price.add",
        "core.activity.create",
        "core.activity.create_person_guest",
        "core.document.create",
    ];
    let types = viewer.read(db, TYPES, json!({})).await?;
    if hidden.iter().any(|key| listed(&types, key)) {
        return Err("A person without the owner's grant could discover an import.".into());
    }
    match viewer
        .upload(
            db,
            "core.company.relationship_role.create",
            "roles.csv",
            b"Code,Name,Inverse\r\nbulk_vendor,Vendor,Customer\r\n",
        )
        .await
    {
        Ok(_) => {
            return Err("A person without the relationship-role grant could import one.".into());
        }
        Err(why) if why.contains("desk") => {
            return Err(
                "The relationship-role refusal was a missing desk, not the missing grant.".into(),
            );
        }
        Err(_) => {}
    }
    let types = manager.read(db, TYPES, json!({})).await?;
    let role = entry(&types, "core.company.relationship_role.create")
        .ok_or("The relationship-role create grant did not discover the import")?;
    let names = field_names(role);
    if !["code", "name", "inverse_name"]
        .iter()
        .all(|name| names.contains(name))
    {
        return Err("The relationship-role import did not offer the owner's fields.".into());
    }
    let schema = manager
        .read(
            db,
            "base.bulk_data.schema",
            json!({"record_type":"core.company.relationship_role.create"}),
        )
        .await?;
    if schema["input_schema"]["properties"]["code"]["type"] != "string" {
        return Err("The relationship-role schema was not the owner's create contract.".into());
    }
    let run = manager
        .upload(
            db,
            "core.company.relationship_role.create",
            "roles.csv",
            b"Code,Name,Inverse\r\nbulk_vendor,Vendor,Customer\r\n",
        )
        .await?;
    let checked = manager
        .pass(
            db,
            PREVIEW,
            run,
            &json!({"fields":[
                {"field":"code","column":"Code"},
                {"field":"name","column":"Name"},
                {"field":"inverse_name","column":"Inverse"}
            ]}),
        )
        .await?;
    if checked.preview.create != 1 {
        return Err("The relationship-role import check did not accept the row.".into());
    }

    if listed(
        &viewer.read(db, TYPES, json!({})).await?,
        "core.product.price.add",
    ) {
        return Err(
            "A person without the selling-price grant could discover a price import.".into(),
        );
    }
    allow(sql, tenant, viewer_id, "products.prices.manage").await?;
    let types = viewer.read(db, TYPES, json!({})).await?;
    let price = entry(&types, "core.product.price.add")
        .ok_or("The selling-price grant did not discover core.product.price.add")?;
    let names = field_names(price);
    if ![
        "product",
        "company_id",
        "currency",
        "effective_on",
        "amount",
    ]
    .iter()
    .all(|name| names.contains(name))
    {
        return Err("The selling-price import did not offer the owner's create fields.".into());
    }

    allow(sql, tenant, manager_id, "core.activity.view").await?;
    allow(sql, tenant, manager_id, "core.activity.manage").await?;
    let types = manager.read(db, TYPES, json!({})).await?;
    if entry(&types, "core.activity.create").is_none() {
        return Err("core.activity.create was not discovered as an activity create.".into());
    }
    let guest = entry(&types, "core.activity.create_person_guest")
        .ok_or("The person-guest operation was not discovered")?;
    let names = field_names(guest);
    if !["id", "guest_id", "name"]
        .iter()
        .all(|name| names.contains(name))
    {
        return Err("The person-guest import did not offer the owner's fields.".into());
    }
    let activity = manager
        .write(
            db,
            "core.activity.create",
            json!({
                "tags":["call"],
                "title":"Bulk discovery call",
                "starts_at":"2026-12-01T09:00:00+08:00",
                "ends_at":"2026-12-01T09:30:00+08:00",
                "status":"held",
                "direction":"outbound",
                "guests":[{"email":"bulk-guest@example.test"}]
            }),
        )
        .await?;
    let activity_id = activity["id"]
        .as_i64()
        .ok_or("The logged call did not return an activity id")?;
    let guest_id: i64 = sql
        .query_one(
            "SELECT id FROM core_activity_guests WHERE tenant_id=$1 AND activity_id=$2 AND guest_email='bulk-guest@example.test'",
            &[&tenant, &activity_id],
        )
        .await?
        .get(0);
    let guest_csv = format!("Id,Guest,Name\r\n{activity_id},{guest_id},Bulk Guest\r\n");
    let guest_run = manager
        .upload(
            db,
            "core.activity.create_person_guest",
            "guest.csv",
            guest_csv.as_bytes(),
        )
        .await?;
    manager
        .pass(
            db,
            PREVIEW,
            guest_run,
            &json!({"fields":[
                {"field":"id","column":"Id"},
                {"field":"guest_id","column":"Guest"},
                {"field":"name","column":"Name"}
            ]}),
        )
        .await?;
    let guest_rows = manager
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id":guest_run,"pass":"preview"}),
        )
        .await?;
    let guest_row = guest_rows
        .as_array()
        .and_then(|rows| rows.first())
        .ok_or("The person-guest check wrote no row")?;
    if !guest_row["record_id"].is_null() || guest_row["message"] != format!("Guest {guest_id}") {
        return Err(format!("The person-guest result was {guest_row}").into());
    }

    bilibi_picklists::provision_deployment(sql, tenant).await?;
    allow(sql, tenant, viewer_id, "core.document.manage").await?;
    let defined = administrator
        .write(
            db,
            "base.custom_fields.define",
            json!({"record_type":"document","key":"desk_note","label":"Desk note","kind":"text"}),
        )
        .await?;
    let schema = viewer
        .read(
            db,
            "base.bulk_data.schema",
            json!({"record_type":"core.document.create"}),
        )
        .await?;
    let properties = schema["input_schema"]["properties"]
        .as_object()
        .ok_or("The document create schema has no properties")?;
    for (name, list) in [
        ("category", "core.document.category"),
        ("sub_category", "core.document.sub_category"),
        ("document_type", "core.document.type"),
        ("status", "core.document.status"),
    ] {
        if properties[name]["x-bilibi-picklist"] != list {
            return Err(format!("Document {name} was not annotated with {list}").into());
        }
    }
    let sub = &properties["sub_category"]["x-bilibi-picklist-values"];
    let contract = sub["choices"]
        .as_array()
        .and_then(|choices| choices.iter().find(|choice| choice["code"] == "contract"))
        .ok_or("Document sub-category did not resolve the contract code")?;
    if sub["parent_list"] != "core.document.category"
        || contract["parents"]
            .as_array()
            .is_none_or(|parents| !parents.iter().any(|parent| parent == "legal"))
    {
        return Err("Document sub-category choices did not name their parent codes.".into());
    }
    let offered = |schema: &Value, name: &str| {
        schema["csv_fields"]
            .as_array()
            .is_some_and(|fields| fields.iter().any(|field| field["name"] == name))
    };
    if !offered(&schema, "cf_desk_note") || offered(&schema, "custom") {
        return Err("Document custom fields were not offered individually.".into());
    }
    let viewer_role: i64 = sql
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='viewer'",
            &[&tenant],
        )
        .await?
        .get(0);
    administrator
        .browser
        .app
        .services
        .get::<bilibi_authz::restrictions::FieldRestrictions>("base/authz.field_restrictions")?
        .put(
            db,
            &administrator.scope,
            "documents",
            "cf_desk_note",
            &[viewer_role],
        )
        .await?;
    let withheld = viewer
        .read(
            db,
            "base.bulk_data.schema",
            json!({"record_type":"core.document.create"}),
        )
        .await?;
    if offered(&withheld, "cf_desk_note") {
        return Err("A restricted document custom field stayed on the import schema.".into());
    }
    administrator
        .write(
            db,
            "base.custom_fields.archive",
            json!({"record_type":"document","key":"desk_note","version":defined["version"].as_i64().unwrap_or(1)}),
        )
        .await?;
    let archived = viewer
        .read(
            db,
            "base.bulk_data.schema",
            json!({"record_type":"core.document.create"}),
        )
        .await?;
    if offered(&archived, "cf_desk_note") {
        return Err("An archived document custom field stayed on the import schema.".into());
    }
    sql.execute(
        "INSERT INTO base_picklist_values(tenant_id,list,code,label,position,parent_codes) VALUES($1,'core.document.category','bulk_extra','Bulk extra',99,'{}'),($1,'core.document.sub_category','bulk_extra_sub','Bulk extra sub',99,'{bulk_extra}')",
        &[&tenant],
    )
    .await?;
    let added = viewer.read(db, TYPES, json!({})).await?;
    let document = entry(&added, "core.document.create").ok_or("Document create disappeared")?;
    if !choices_of(document, "category")
        .iter()
        .any(|code| code == "bulk_extra")
        || !choices_of(document, "sub_category")
            .iter()
            .any(|code| code == "bulk_extra_sub")
    {
        return Err(
            "base.bulk_data.types did not show a pick-list code added after the last read.".into(),
        );
    }
    let added_schema = viewer
        .read(
            db,
            "base.bulk_data.schema",
            json!({"record_type":"core.document.create"}),
        )
        .await?;
    let added_sub =
        &added_schema["input_schema"]["properties"]["sub_category"]["x-bilibi-picklist-values"];
    let extra = added_sub["choices"]
        .as_array()
        .and_then(|choices| {
            choices
                .iter()
                .find(|choice| choice["code"] == "bulk_extra_sub")
        })
        .ok_or("base.bulk_data.schema omitted a sub-category code added after the last read")?;
    if extra["parents"]
        .as_array()
        .is_none_or(|parents| !parents.iter().any(|parent| parent == "bulk_extra"))
    {
        return Err("The new sub-category did not resolve its parent code.".into());
    }
    sql.execute(
        "UPDATE base_picklist_values SET retired_on=CURRENT_DATE WHERE tenant_id=$1 AND list IN ('core.document.category','core.document.sub_category') AND code IN ('bulk_extra','bulk_extra_sub')",
        &[&tenant],
    )
    .await?;
    let retired = viewer.read(db, TYPES, json!({})).await?;
    let document = entry(&retired, "core.document.create").ok_or("Document create disappeared")?;
    if choices_of(document, "category")
        .iter()
        .any(|code| code == "bulk_extra")
        || choices_of(document, "sub_category")
            .iter()
            .any(|code| code == "bulk_extra_sub")
    {
        return Err("A retired pick-list code stayed in base.bulk_data.types.".into());
    }

    let bytes = b"Name,Kind,Email\r\nAda Bulk,human,ada-bulk@example.test\r\n";
    let contacts = manager
        .upload(db, "core/person.contacts", "ada-bulk.csv", bytes)
        .await?;
    let original = json!({"source_key":"Email","fields":[
        {"field":"name","column":"Name"},
        {"field":"kind","column":"Kind"},
        {"field":"email","column":"Email"}
    ]});
    manager.pass(db, PREVIEW, contacts, &original).await?;
    let shown = manager
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id":contacts,"pass":"preview"}),
        )
        .await?;
    if shown.as_array().is_none_or(|rows| {
        rows.first()
            .is_none_or(|row| row["source_key"] != "ada-bulk@example.test")
    }) {
        return Err("The preview hid a source key the producing mapping still allowed.".into());
    }
    let replaced = json!({"source_key":"Name","fields":[
        {"field":"name","column":"Name"},
        {"field":"kind","column":"Kind"}
    ]});
    manager.pass(db, START, contacts, &replaced).await?;
    let role: i64 = sql
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='manager'",
            &[&tenant],
        )
        .await?
        .get(0);
    let restrictions = manager
        .browser
        .app
        .services
        .get::<bilibi_authz::restrictions::FieldRestrictions>("base/authz.field_restrictions")?;
    restrictions
        .put(db, &administrator.scope, "persons", "email", &[role])
        .await?;
    let own = manager
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id":contacts,"pass":"preview"}),
        )
        .await?;
    // Fixture-only: from here the run is a colleague's upload.
    sql.execute(
        "UPDATE base_bulk_data_runs SET started_by=$3 WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &contacts, &administrator.scope.user()],
    )
    .await?;
    let redacted = manager
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id":contacts,"pass":"preview"}),
        )
        .await?;
    let stored: Option<String> = sql
        .query_one(
            "SELECT source_key FROM base_bulk_data_rows WHERE tenant_id=$1 AND run_id=$2 AND pass='preview'",
            &[&tenant, &contacts],
        )
        .await?
        .get(0);
    if stored.as_deref() != Some("ada-bulk@example.test")
        || own[0]["source_key"] != "ada-bulk@example.test"
        || redacted
            .as_array()
            .is_none_or(|rows| rows.first().is_none_or(|row| !row["source_key"].is_null()))
    {
        restrictions
            .remove(db, &administrator.scope, "persons", "email")
            .await?;
        return Err("The old source key stayed visible after its field was restricted.".into());
    }
    sql.execute(
        "UPDATE base_bulk_data_runs SET pass_mappings='{}'::jsonb WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &contacts],
    )
    .await?;
    restrictions
        .remove(db, &administrator.scope, "persons", "email")
        .await?;
    let suppressed = manager
        .read(
            db,
            "base.bulk_data.import.rows",
            json!({"run_id":contacts,"pass":"preview"}),
        )
        .await?;
    if suppressed
        .as_array()
        .is_none_or(|rows| rows.first().is_none_or(|row| !row["source_key"].is_null()))
    {
        return Err(
            "A source key was shown when its producing mapping could not be proved.".into(),
        );
    }
    println!("Discovered imports, live pick lists and source-key redaction held.");
    Ok(())
}
