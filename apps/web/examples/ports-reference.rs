//! Running specimen of optional ports (`base/ports`), separate from product
//! code. Run it against an isolated DATABASE_URL, once with nothing mounted
//! and once with the reference provider mounted:
//!
//! ```text
//! cp -r fixtures/containers/port_reference apps/domains/
//! python3 scripts/discover-modules.py
//! cargo run -p bilibi-web --example ports-reference
//! rm -r apps/domains/port_reference && python3 scripts/discover-modules.py && git checkout -- Cargo.lock
//! ```
//!
//! The example is the consumer: it names only the port ID and its own serde
//! types for the documented shape, never the provider's crate. Unmounted, the
//! call answers `Unavailable`. Mounted, the provider answers on the caller's
//! client and scope: the walkthrough admin (`grant_all`) reads a line, the
//! viewer is refused by the provider's own capability, another tenant's line
//! is not found, a line written in the caller's still-open transaction is
//! visible through that transaction only, and a request or answer of another
//! shape is refused. The write port cancels a line on the caller's own write:
//! committed with it, rolled back with it, and a refusal by the provider
//! leaves the caller's transaction unable to commit.
use bilibi_authz::grants::Grants;
use bilibi_database::{Error, MutationBoundary, Result};
use bilibi_module_registry::{Contribution, Provenance, Services};
use bilibi_ports::{
    Port, PortClient, PortError, PortFuture, PortProvider, Ports, RecordFact, RecordFactValue,
    PORTS, RECORD_FACTS, SERVICE,
};
use bilibi_tenancy::Authentication;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fmt::Debug;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const ORDER_LINE: &str = "port_reference/orders.order_line";
const CANCEL_LINE: &str = "port_reference/orders.cancel_line";
struct SlowFact;
static FACTS_STARTED: std::sync::LazyLock<tokio::sync::Barrier> =
    std::sync::LazyLock::new(|| tokio::sync::Barrier::new(2));
impl PortProvider for SlowFact {
    fn call<'a>(
        &'a self,
        client: PortClient<'a>,
        scope: &'a bilibi_tenancy::Scope,
        _request: serde_json::Value,
    ) -> PortFuture<'a> {
        Box::pin(async move {
            if scope.tenant() != 1 {
                return Err(Error::Forbidden);
            }
            FACTS_STARTED.wait().await;
            bilibi_ports::on_client!(client, |client| client.query_one("SELECT 1", &[]).await)?;
            bilibi_ports::answer(&RecordFactValue {
                label: "Slow".into(),
                value: "ready".into(),
            })
        })
    }
}
static SLOW_FACT: SlowFact = SlowFact;
const FACT_SOURCE: Provenance = Provenance {
    module: "core/company",
    source: file!(),
    line: line!(),
};
inventory::submit! { Contribution::new(PORTS, "core/company.walkthrough_fact_one", FACT_SOURCE, &Port { provider: &SLOW_FACT }) }
inventory::submit! { Contribution::new(PORTS, "core/company.walkthrough_fact_two", FACT_SOURCE, &Port { provider: &SLOW_FACT }) }
inventory::submit! { Contribution::new(RECORD_FACTS, "core/company.walkthrough_fact_one", FACT_SOURCE, &RecordFact { record_kind: "walkthrough/facts", port: "core/company.walkthrough_fact_one" }) }
inventory::submit! { Contribution::new(RECORD_FACTS, "core/company.walkthrough_fact_two", FACT_SOURCE, &RecordFact { record_kind: "walkthrough/facts", port: "core/company.walkthrough_fact_two" }) }

/// This consumer's view of the documented request and answer; the answer
/// carries more fields than it reads.
#[derive(Serialize)]
struct LineRequest {
    company_id: i64,
    line_id: i64,
}
#[derive(Debug, Deserialize)]
#[expect(dead_code, reason = "the field is printed through Debug only")]
struct Line {
    order_number: String,
    quantity: String,
    unit_price: String,
    currency_code: String,
    status: String,
}
/// A shape the provider does not answer.
#[derive(Debug, Deserialize)]
#[expect(
    dead_code,
    reason = "the shape is only parsed to prove the provider answers a different one"
)]
struct Receipts {
    received_quantity: String,
}

fn show<T: Debug>(step: &str, result: std::result::Result<T, PortError>) {
    match result {
        Ok(answer) => println!("{step}: answered {answer:?}"),
        Err(PortError::Unavailable(port)) => println!("{step}: unavailable ({port})"),
        Err(PortError::Refused(error)) => println!("{step}: refused by the provider: {error:?}"),
        Err(PortError::Shape { port, detail }) => {
            println!("{step}: shape mismatch on {port}: {detail}")
        }
    }
}

fn line(company_id: i64, line_id: i64) -> LineRequest {
    LineRequest {
        company_id,
        line_id,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    bilibi_base::link();
    bilibi_core::link();
    bilibi_domains::link();
    bilibi_extensions::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_web::verify_composition(db).await?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let mut services = Services::default();
    services.provide(
        "bootstrap.independent",
        std::sync::Arc::new(pool.independent()),
    )?;
    services.provide(
        "bootstrap.background",
        std::sync::Arc::new(pool.background()),
    )?;
    services.provide(
        "bootstrap.composition",
        std::sync::Arc::new(bilibi_web::composition()),
    )?;
    services.install(&modules)?;
    services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let ports = services.get::<Ports>(SERVICE)?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;

    println!("mounted Domain modules: {:?}", bilibi_domains::MODULES);
    println!("mounted ports: {:?}", ports.ids().collect::<Vec<_>>());
    println!("{ORDER_LINE} available: {}", ports.available(ORDER_LINE));
    println!(
        "mounted write ports: {:?}",
        ports.write_ids().collect::<Vec<_>>()
    );
    println!("{CANCEL_LINE} writable: {}", ports.writable(CANCEL_LINE));

    let client = db.get_mut().await?;
    let admin = authentication
        .authenticate(&**client, 1, 4, "ports".into())
        .await?;
    let viewer = authentication
        .authenticate(&**client, 1, 2, "ports".into())
        .await?;

    // Each fact takes its own connection. Open both beforehand, held at once,
    // so the shared deadline never has to cover opening one.
    let both = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let warmed = db
        .parallel(
            [(); 2],
            2,
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            move |db, ()| {
                let both = both.clone();
                Box::pin(async move {
                    let opened = db.get_mut().await.is_ok();
                    both.wait().await;
                    opened
                })
            },
        )
        .await
        .unwrap_or_default();
    assert_eq!(warmed, [true, true]);
    let facts = ports
        .record_facts(db, &admin, "walkthrough/facts", "1")
        .await;
    assert_eq!(
        facts.len(),
        2,
        "both concurrent facts must finish within the shared deadline"
    );
    println!("PASS: both concurrent record facts finish within the shared deadline");
    let client = db.get_mut().await?;

    if !ports.available(ORDER_LINE) {
        show(
            "admin reads line 1 of company 1",
            ports
                .call::<_, Line>(&**client, &admin, ORDER_LINE, &line(1, 1))
                .await,
        );
        // Unmounted, a write port changes nothing and the caller's own write
        // still commits.
        let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
        let mut tx = boundary
            .begin(client, admin.mutation_context("ports.reference"))
            .await?;
        let unavailable = ports
            .write::<_, Line>(&mut tx, &admin, CANCEL_LINE, &line(1, 1))
            .await;
        assert!(matches!(unavailable, Err(PortError::Unavailable(_))));
        show("admin cancels line 1 of company 1", unavailable);
        tx.commit().await?;
        println!("PASS: an unavailable write port leaves the caller's write able to commit");
        return Ok(());
    }

    // The provider's fixture rows: line 1 in tenant 1's company 1, line 2 in
    // tenant 2's company 100.
    client
        .batch_execute(
            "TRUNCATE port_reference_order_lines RESTART IDENTITY;
             INSERT INTO port_reference_order_lines(tenant_id,company_id,order_number,quantity,unit_price,currency_code,status)
             VALUES (1,1,'PO-0001',12.5,40,'MYR','sent'), (2,100,'PO-9001',3,10,'MYR','sent')",
        )
        .await?;

    show(
        "admin reads line 1 of company 1",
        ports
            .call::<_, Line>(&**client, &admin, ORDER_LINE, &line(1, 1))
            .await,
    );
    show(
        "viewer reads line 1 of company 1",
        ports
            .call::<_, Line>(&**client, &viewer, ORDER_LINE, &line(1, 1))
            .await,
    );
    show(
        "admin reads tenant 2's line 2",
        ports
            .call::<_, Line>(&**client, &admin, ORDER_LINE, &line(100, 2))
            .await,
    );

    // The caller's own write transaction: the provider reads through it.
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let tx = boundary
        .begin(client, admin.mutation_context("ports.reference"))
        .await?;
    let pending: i64 = tx
        .sql()
        .query_one(
            "INSERT INTO port_reference_order_lines(tenant_id,company_id,order_number,quantity,unit_price,currency_code,status)
             VALUES (1,1,'PO-0002',1,99.5,'MYR','draft') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    show(
        &format!("admin reads uncommitted line {pending} through the open transaction"),
        ports
            .call::<_, Line>(&tx, &admin, ORDER_LINE, &line(1, pending))
            .await,
    );
    let elsewhere = bilibi_walkthrough_fixture::checking().await?;
    show(
        &format!("admin reads line {pending} on another connection"),
        ports
            .call::<_, Line>(&**elsewhere, &admin, ORDER_LINE, &line(1, pending))
            .await,
    );
    tx.rollback().await?;
    show(
        &format!("admin reads line {pending} after the rollback"),
        ports
            .call::<_, Line>(&**client, &admin, ORDER_LINE, &line(1, pending))
            .await,
    );

    show(
        "admin sends a request the provider does not accept",
        ports
            .call_json(&**client, &admin, ORDER_LINE, json!({"line_id": "one"}))
            .await,
    );
    show(
        "admin reads the answer as another shape",
        ports
            .call::<_, Receipts>(&**client, &admin, ORDER_LINE, &line(1, 1))
            .await,
    );

    // The write port: the provider's audited change rides the caller's write.
    let status = async |client: &tokio_postgres::Client| -> Result<String> {
        Ok(client
            .query_one(
                "SELECT status FROM port_reference_order_lines WHERE tenant_id=1 AND id=1",
                &[],
            )
            .await?
            .get(0))
    };
    let mut tx = boundary
        .begin(client, admin.mutation_context("ports.reference"))
        .await?;
    let cancelled = ports
        .write::<_, Line>(&mut tx, &admin, CANCEL_LINE, &line(1, 1))
        .await;
    assert!(matches!(&cancelled, Ok(line) if line.status == "cancelled"));
    show("admin cancels line 1, then rolls back", cancelled);
    tx.rollback().await?;
    assert_eq!(status(client).await?, "sent");
    println!("PASS: the provider's write rolled back with the caller's");

    let mut tx = boundary
        .begin(client, viewer.mutation_context("ports.reference"))
        .await?;
    let refused = ports
        .write::<_, Line>(&mut tx, &viewer, CANCEL_LINE, &line(1, 1))
        .await;
    assert!(matches!(refused, Err(PortError::Refused(Error::Forbidden))));
    show("viewer cancels line 1", refused);
    assert!(tx.commit().await.is_err());
    println!("PASS: a refused write port leaves the caller's write unable to commit");

    let mut tx = boundary
        .begin(client, admin.mutation_context("ports.reference"))
        .await?;
    let cancelled = ports
        .write::<_, Line>(&mut tx, &admin, CANCEL_LINE, &line(1, 1))
        .await;
    show("admin cancels line 1, then commits", cancelled);
    tx.commit().await?;
    assert_eq!(status(client).await?, "cancelled");
    let audited: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='port_reference.orders.order_line' AND auditable_id='1'",
            &[],
        )
        .await?
        .get(0);
    assert_eq!(audited, 1);
    println!("PASS: the provider's write committed with the caller's and was audited once");
    Ok(())
}
