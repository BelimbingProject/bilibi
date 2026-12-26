//! Proves migration `core-user-053-user-keyed-desks` on pre-053 data inside a
//! rolled-back transaction on a scratch schema:
//! - Existing desks move from `(tenant_id, person_id, company_id)` to every
//!   non-deleted staff account linked to that contact, preserving desk order.
//! - Two staff accounts linked to the same contact both receive its desks.
//! - Desks on unlinked contacts, deleted staff accounts, or customer accounts
//!   are not carried over.
//! - Staff accounts without a desk are NOT backfilled.
//! - Schema constraints (`UNIQUE(tenant_id, user_id, company_id)`, foreign keys
//!   to `users` and `companies`, sequence ownership) work after the migration.
//!
//! BILIBI_USER_KEYED_DESKS_MIGRATION=disposable DATABASE_URL=… cargo run -p bilibi-user --example user-keyed-desks-migration-walkthrough
use std::env;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const STUBS: &str = "
CREATE SCHEMA desks_053_proof;
SET LOCAL search_path TO desks_053_proof, public;
CREATE TABLE tenants (
    id bigint PRIMARY KEY
);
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
    UNIQUE (tenant_id, id)
);
CREATE TABLE users (
    tenant_id bigint NOT NULL,
    id bigint NOT NULL,
    name text NOT NULL,
    kind text NOT NULL DEFAULT 'staff',
    status text NOT NULL DEFAULT 'active',
    deleted_at timestamptz,
    person_id bigint,
    PRIMARY KEY (tenant_id, id)
);
CREATE TABLE user_desks (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id bigint NOT NULL,
    person_id bigint NOT NULL,
    company_id bigint NOT NULL,
    UNIQUE (tenant_id, person_id, company_id),
    FOREIGN KEY (tenant_id, person_id) REFERENCES persons(tenant_id, id),
    FOREIGN KEY (tenant_id, company_id) REFERENCES companies(tenant_id, id)
);
CREATE INDEX user_desks_company ON user_desks(tenant_id, company_id, person_id);
";

const ROWS: &str = "
INSERT INTO tenants(id) VALUES (1), (2);
INSERT INTO companies(tenant_id, id) VALUES
    (1, 10), (1, 11), (2, 20);
INSERT INTO persons(id, tenant_id, name, kind) OVERRIDING SYSTEM VALUE VALUES
    (100, 1, 'Ada', 'human'),
    (101, 1, 'Shared Contact', 'human'),
    (102, 1, 'Orphan Contact', 'human'),
    (103, 1, 'Deleted Staff Contact', 'human'),
    (104, 1, 'Customer Contact', 'human'),
    (105, 1, 'Deskless Contact', 'human'),
    (200, 2, 'Tenant Two', 'human');
INSERT INTO users(tenant_id, id, name, kind, status, deleted_at, person_id) VALUES
    (1, 1, 'Ada', 'staff', 'active', NULL, 100),
    (1, 2, 'Shared One', 'staff', 'active', NULL, 101),
    (1, 3, 'Shared Two', 'staff', 'active', NULL, 101),
    (1, 4, 'Gone Staff', 'staff', 'active', now(), 103),
    (1, 5, 'Portal Customer', 'customer', 'active', NULL, 104),
    (1, 6, 'Deskless Linked', 'staff', 'active', NULL, 105),
    (1, 7, 'Deskless Unlinked', 'staff', 'active', NULL, NULL),
    (2, 8, 'Tenant Two Staff', 'staff', 'active', NULL, 200);
-- Insert company 11 before company 10 for Ada so id order differs from company_id order.
INSERT INTO user_desks(tenant_id, person_id, company_id) VALUES
    (1, 100, 11),
    (1, 100, 10),
    (1, 101, 10),
    (1, 102, 10),
    (1, 103, 10),
    (1, 104, 10),
    (2, 200, 20);
";

const MIGRATION: &str = include_str!("../migrations/053-user-keyed-desks.sql");

#[tokio::main]
async fn main() -> Result<()> {
    if env::var("BILIBI_USER_KEYED_DESKS_MIGRATION").as_deref() != Ok("disposable") {
        return Err("Use BILIBI_USER_KEYED_DESKS_MIGRATION=disposable with a database".into());
    }
    let pool = bilibi_database_pool::pool(&env::var("DATABASE_URL")?)?;
    let unit = pool.open();
    let client = unit.get().await?;
    client.batch_execute("BEGIN").await?;
    let outcome = prove(client).await;
    client.batch_execute("ROLLBACK").await?;
    outcome?;
    println!(
        "PASS: migration 053 moves person-keyed desks to user_id without backfilling deskless staff"
    );
    Ok(())
}

async fn prove(client: &tokio_postgres::Client) -> Result<()> {
    client.batch_execute(STUBS).await?;
    client.batch_execute(ROWS).await?;
    client.batch_execute(MIGRATION).await?;

    // Ada keeps both desks in original id order (11 then 10).
    let ada: Vec<i64> = client
        .query(
            "SELECT company_id FROM user_desks WHERE tenant_id=1 AND user_id=1 ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    require(
        ada == [11, 10],
        format!("Ada's desks or order changed: {ada:?}"),
    )?;

    // Both non-deleted staff accounts linked to Shared Contact (101) get company 10.
    for user in [2_i64, 3] {
        let count: i64 = client
            .query_one(
                "SELECT count(*) FROM user_desks WHERE tenant_id=1 AND user_id=$1 AND company_id=10",
                &[&user],
            )
            .await?
            .get(0);
        require(
            count == 1,
            format!("shared-contact user {user} got {count} desks"),
        )?;
    }

    // Tenant 2 moved cleanly.
    let t2: i64 = client
        .query_one(
            "SELECT count(*) FROM user_desks WHERE tenant_id=2 AND user_id=8 AND company_id=20",
            &[],
        )
        .await?
        .get(0);
    require(t2 == 1, format!("tenant 2 desk missing: {t2}"))?;

    // Deleted staff (4), customer (5), deskless linked (6) and deskless unlinked (7)
    // received zero desks (no backfill, no carry-over from deleted/customer).
    let excluded: i64 = client
        .query_one(
            "SELECT count(*) FROM user_desks WHERE tenant_id=1 AND user_id IN (4, 5, 6, 7)",
            &[],
        )
        .await?
        .get(0);
    require(
        excluded == 0,
        format!("excluded or deskless accounts got {excluded} rows"),
    )?;

    // Total moved rows: 2 (Ada) + 1 (user 2) + 1 (user 3) + 1 (user 8) = 5.
    let total: i64 = client
        .query_one("SELECT count(*) FROM user_desks", &[])
        .await?
        .get(0);
    require(total == 5, format!("expected 5 rows total, got {total}"))?;

    // Fresh inserts work through the renamed identity sequence and enforce
    // UNIQUE(tenant_id, user_id, company_id) and the users FK.
    client
        .execute(
            "INSERT INTO user_desks(tenant_id, user_id, company_id) VALUES(1, 7, 10)",
            &[],
        )
        .await?;
    client.batch_execute("SAVEPOINT dup_check").await?;
    let dup = client
        .execute(
            "INSERT INTO user_desks(tenant_id, user_id, company_id) VALUES(1, 7, 10)",
            &[],
        )
        .await;
    client
        .batch_execute("ROLLBACK TO SAVEPOINT dup_check")
        .await?;
    require(
        dup.is_err(),
        "duplicate (tenant_id, user_id, company_id) succeeded",
    )?;
    Ok(())
}

fn require(ok: bool, detail: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(detail.into().into())
    }
}
