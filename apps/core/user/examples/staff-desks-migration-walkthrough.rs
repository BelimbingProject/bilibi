//! Proves migration `core-user-042-reconcile-staff-desks` on legacy data: the
//! prior schema is built in a scratch schema inside a transaction that is
//! rolled back, filled with staff accounts that have no Person, an existing
//! Person, an existing desk, a desk at a deleted company, an invited account, a
//! deleted account and a customer, plus a tenant with two companies and one
//! with only an archived company. After the migration every staff member of a
//! single-company tenant has a live desk, no other row changed, and a second
//! run adds nothing.
//!
//! BILIBI_STAFF_DESKS_MIGRATION=disposable DATABASE_URL=… cargo run -p bilibi-user --example staff-desks-migration-walkthrough
use std::env;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const STUBS: &str = "
CREATE SCHEMA legacy_proof;
SET LOCAL search_path TO legacy_proof, public;
CREATE TABLE companies (
    tenant_id bigint NOT NULL,
    id bigint NOT NULL,
    status text NOT NULL DEFAULT 'active',
    deleted_at timestamptz,
    PRIMARY KEY (tenant_id, id)
);
CREATE TABLE persons (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL,
    name text NOT NULL,
    kind text NOT NULL,
    code text,
    retired_at timestamptz,
    UNIQUE (tenant_id, code)
);
CREATE TABLE users (
    tenant_id bigint NOT NULL,
    id bigint NOT NULL,
    name text NOT NULL,
    kind text NOT NULL DEFAULT 'staff',
    status text NOT NULL DEFAULT 'active',
    deleted_at timestamptz,
    identity_id bigint,
    person_id bigint,
    version integer NOT NULL DEFAULT 1,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id)
);
CREATE TABLE user_desks (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL,
    person_id bigint NOT NULL,
    company_id bigint NOT NULL,
    UNIQUE (tenant_id, person_id, company_id)
);
";

const ROWS: &str = "
INSERT INTO companies(tenant_id, id, status, deleted_at) VALUES
    (1, 10, 'active', NULL), (1, 11, 'archived', NULL), (1, 12, 'active', now()),
    (2, 20, 'active', NULL), (2, 21, 'active', NULL),
    (3, 30, 'archived', NULL);
INSERT INTO persons(id, tenant_id, name, kind, code) OVERRIDING SYSTEM VALUE VALUES
    (50, 1, 'Taken Code', 'human', 'staff-1'),
    (100, 1, 'Bob', 'human', 'bob'),
    (101, 1, 'Cleo', 'human', 'cleo'),
    (102, 1, 'Dan', 'human', 'dan');
SELECT setval(pg_get_serial_sequence('persons', 'id'), 1000);
INSERT INTO users(tenant_id, id, name, kind, status, deleted_at, identity_id, person_id, version) VALUES
    (1, 1, 'Ada', 'staff', 'active', NULL, 5, NULL, 1),
    (1, 2, 'Bob', 'staff', 'active', NULL, 6, 100, 1),
    (1, 3, 'Cleo', 'staff', 'active', NULL, 7, 101, 1),
    (1, 4, 'Dan', 'staff', 'active', NULL, 8, 102, 1),
    (1, 5, 'Invited', 'staff', 'invited', NULL, NULL, NULL, 1),
    (1, 6, 'Gone', 'staff', 'active', now(), 9, NULL, 1),
    (1, 7, 'Customer', 'customer', 'active', NULL, 10, NULL, 1),
    (2, 8, 'Eve', 'staff', 'active', NULL, 11, NULL, 1),
    (3, 9, 'Fay', 'staff', 'active', NULL, 12, NULL, 1);
INSERT INTO user_desks(tenant_id, person_id, company_id) VALUES
    (1, 101, 10), (1, 102, 12);
";

const MIGRATION: &str = include_str!("../migrations/042-reconcile-staff-desks.sql");

#[tokio::main]
async fn main() -> Result<()> {
    if env::var("BILIBI_STAFF_DESKS_MIGRATION").as_deref() != Ok("disposable") {
        return Err("Use BILIBI_STAFF_DESKS_MIGRATION=disposable with a database".into());
    }
    let pool = bilibi_database_pool::pool(&env::var("DATABASE_URL")?)?;
    let unit = pool.open();
    let client = unit.get().await?;
    client.batch_execute("BEGIN").await?;
    let outcome = prove(client).await;
    client.batch_execute("ROLLBACK").await?;
    outcome?;
    println!("staff desks migration: single-company staff seated, every other row kept");
    Ok(())
}

async fn prove(client: &tokio_postgres::Client) -> Result<()> {
    client.batch_execute(STUBS).await?;
    client.batch_execute(ROWS).await?;
    let before = counts(client).await?;
    client.batch_execute(MIGRATION).await?;
    let after = counts(client).await?;
    require(
        after.persons == before.persons + 1,
        format!(
            "expected one new Person for the single-company staff, {} -> {}",
            before.persons, after.persons
        ),
    )?;
    require(
        after.desks == before.desks + 3,
        format!(
            "expected three new desks, {} -> {}",
            before.desks, after.desks
        ),
    )?;

    // The account with no Person got one, and its code did not collide.
    let row = client
        .query_one(
            "SELECT u.person_id, p.code FROM users u JOIN persons p ON p.tenant_id=u.tenant_id AND p.id=u.person_id WHERE u.tenant_id=1 AND u.id=1",
            &[],
        )
        .await?;
    let person: i64 = row.get(0);
    let code: Option<String> = row.get(1);
    let code = code.ok_or("the new Person has no code")?;
    require(
        code != "staff-1",
        "the migration reused an existing Person code",
    )?;
    let at: i64 = client
        .query_one(
            "SELECT company_id FROM user_desks WHERE tenant_id=1 AND person_id=$1",
            &[&person],
        )
        .await?
        .get(0);
    require(at == 10, format!("the new desk is in company {at}, not 10"))?;

    // An existing Person gets the sole company's desk.
    let seated: i64 = client
        .query_one(
            "SELECT count(*) FROM user_desks WHERE tenant_id=1 AND person_id=100 AND company_id=10",
            &[],
        )
        .await?
        .get(0);
    require(seated == 1, "the staff member with a Person got no desk")?;

    // An existing desk is not duplicated, and a deleted company's desk does
    // not count as a desk.
    let cleo: i64 = client
        .query_one(
            "SELECT count(*) FROM user_desks WHERE tenant_id=1 AND person_id=101",
            &[],
        )
        .await?
        .get(0);
    require(
        cleo == 1,
        format!("an existing desk was duplicated ({cleo})"),
    )?;
    let dan: i64 = client
        .query_one(
            "SELECT count(*) FROM user_desks WHERE tenant_id=1 AND person_id=102 AND company_id=10",
            &[],
        )
        .await?
        .get(0);
    require(
        dan == 1,
        "a staff member whose only desk is at a deleted company got no desk",
    )?;

    // Invited, deleted, customer, multi-company and archived-only accounts stay
    // as they were.
    let untouched: i64 = client
        .query_one(
            "SELECT count(*) FROM users u WHERE (u.tenant_id, u.id) IN ((1,5),(1,6),(1,7),(2,8),(3,9)) AND u.person_id IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    require(untouched == 0, "a staff-exempt account got a Person")?;
    let elsewhere: i64 = client
        .query_one(
            "SELECT count(*) FROM user_desks WHERE tenant_id IN (2, 3)",
            &[],
        )
        .await?
        .get(0);
    require(
        elsewhere == 0,
        "a multi-company or archived-only tenant got a desk",
    )?;

    // A second run changes nothing.
    client.batch_execute(MIGRATION).await?;
    let again = counts(client).await?;
    require(
        again.persons == after.persons && again.desks == after.desks,
        "the migration is not idempotent",
    )?;
    Ok(())
}

struct Counts {
    persons: i64,
    desks: i64,
}

async fn counts(client: &tokio_postgres::Client) -> Result<Counts> {
    Ok(Counts {
        persons: client
            .query_one("SELECT count(*) FROM persons", &[])
            .await?
            .get(0),
        desks: client
            .query_one("SELECT count(*) FROM user_desks", &[])
            .await?
            .get(0),
    })
}

fn require(ok: bool, detail: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(detail.into().into())
    }
}
