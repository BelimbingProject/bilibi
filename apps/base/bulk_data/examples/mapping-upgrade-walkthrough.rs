//! Walkthrough of migration 011 (saved mappings become the tenant's) on the
//! schema it upgrades, against an explicitly supplied empty disposable DB. No
//! test harness. It replays Bulk Data's migrations 001 to 010 on a stand-in
//! `tenants` table, saves mappings whose names clash once the company is
//! dropped (including a name already shaped like a renamed one, and names at
//! the 120-character limit), runs 011 and checks that every mapping and its
//! columns survive under a unique name within the limit.
type Failure = Box<dyn std::error::Error>;

const PRIOR: [&str; 10] = [
    include_str!("../migrations/001-imports.sql"),
    include_str!("../migrations/002-exports.sql"),
    include_str!("../migrations/003-updates.sql"),
    include_str!("../migrations/004-export-erasure.sql"),
    include_str!("../migrations/005-import-results.sql"),
    include_str!("../migrations/006-import-erasure.sql"),
    include_str!("../migrations/007-import-undo.sql"),
    include_str!("../migrations/008-preview-reservations.sql"),
    include_str!("../migrations/009-universal-ai-imports.sql"),
    include_str!("../migrations/010-pass-mappings.sql"),
];
const UPGRADE: &str = include_str!("../migrations/011-tenant-wide-mappings.sql");

// (id, tenant, company, name): ids 10 to 12 are the reported clash, 20 to 22
// the same at 120 characters, 30 another tenant's own "Contacts".
const SAVED: &str = "
INSERT INTO base_bulk_data_mappings(id,tenant_id,company_id,record_type,name,columns,mapping,created_by) VALUES
 (10,1,1,'core.contact.create','Contacts','[\"a\"]','{\"a\":\"name\"}',1),
 (11,1,2,'core.contact.create','Contacts','[\"b\"]','{\"b\":\"name\"}',1),
 (12,1,3,'core.contact.create','Contacts (company 1, 10)','[\"c\"]','{\"c\":\"name\"}',1),
 (20,1,1,'core.contact.create',repeat('L',120),'[\"d\"]','{\"d\":\"name\"}',1),
 (21,1,2,'core.contact.create',repeat('l',120),'[\"e\"]','{\"e\":\"name\"}',1),
 (22,1,3,'core.contact.create',repeat('L',104)||' (company 1, 20)','[\"f\"]','{\"f\":\"name\"}',1),
 (30,2,1,'core.contact.create','Contacts','[\"g\"]','{\"g\":\"name\"}',1);
CREATE TABLE walkthrough_saved AS SELECT id, tenant_id, record_type, columns, mapping FROM base_bulk_data_mappings;";

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_BULK_DATA_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_BULK_DATA_DEMO=disposable and an empty disposable DATABASE_URL".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let unit = pool.open();
    let client = unit.get().await?;
    let empty: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_tables WHERE schemaname='public'",
            &[],
        )
        .await?
        .get(0);
    if empty != 0 {
        return Err("DATABASE_URL must name an empty database".into());
    }
    client
        .batch_execute(
            "CREATE TABLE tenants(id bigint PRIMARY KEY); INSERT INTO tenants VALUES (1),(2);",
        )
        .await?;
    for migration in PRIOR {
        client.batch_execute(migration).await?;
    }
    client.batch_execute(SAVED).await?;
    client.batch_execute(UPGRADE).await?;

    let mut failures = 0;
    let mut check = |name: &str, ok: bool, detail: String| {
        println!("{} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        failures += usize::from(!ok);
    };
    let names: Vec<(i64, String)> = client
        .query(
            "SELECT id, name FROM base_bulk_data_mappings ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let name = |id: i64| {
        names
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, n)| n.as_str())
            .unwrap_or("")
    };
    let kept: i64 = client
        .query_one(
            "SELECT count(*) FROM walkthrough_saved s JOIN base_bulk_data_mappings m USING (id) WHERE m.tenant_id=s.tenant_id AND m.record_type=s.record_type AND m.columns=s.columns AND m.mapping=s.mapping",
            &[],
        )
        .await?
        .get(0);
    check(
        "Every saved mapping keeps its id, columns and fields",
        kept == 7 && names.len() == 7,
        format!("kept={kept} rows={}", names.len()),
    );
    let clashes: i64 = client
        .query_one(
            "SELECT count(*) - count(DISTINCT (tenant_id, record_type, lower(name))) FROM base_bulk_data_mappings",
            &[],
        )
        .await?
        .get(0);
    check(
        "Names are unique in each tenant and record type",
        clashes == 0,
        format!("clashes={clashes}"),
    );
    let longest = names
        .iter()
        .map(|(_, n)| n.chars().count())
        .max()
        .unwrap_or(0);
    check(
        "Every name stays within 120 characters",
        longest <= 120,
        format!("longest={longest}"),
    );
    check(
        "The newest of a clash and other tenants keep their names",
        name(11) == "Contacts"
            && name(12) == "Contacts (company 1, 10)"
            && name(21) == "l".repeat(120)
            && name(30) == "Contacts",
        format!("11={:?} 12={:?} 30={:?}", name(11), name(12), name(30)),
    );
    check(
        "An older clash gets its company and id, and a counter when that is taken",
        name(10) == "Contacts (company 1, 10, 2)",
        format!("10={:?}", name(10)),
    );
    check(
        "A long name is cut before its suffix, never the suffix",
        name(20) == format!("{} (company 1, 20, 2)", "L".repeat(101)),
        format!("20={:?}", name(20)),
    );
    if failures > 0 {
        return Err(format!("{failures} walkthrough check(s) failed").into());
    }
    println!("All mapping-upgrade walkthrough checks passed.");
    Ok(())
}
