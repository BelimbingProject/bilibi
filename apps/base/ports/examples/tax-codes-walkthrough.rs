//! Live PostgreSQL walkthrough for the optional read-only company tax-code
//! catalog port (`base/ports.tax_codes`).
//!
//! Proves:
//! 1. Boot validation: unmounted builds cleanly, duplicate providers, bad port
//!    IDs, and providers that omit `base/ports` from `dependencies` are refused.
//! 2. Unmounted fallback: `tax_codes_available()` is `false` and `tax_codes()`
//!    returns `Ok(None)` on both a plain client and a `MutationTransaction`.
//! 3. Mounted provider: receives sealed `Scope` + `company_id`, returns only
//!    active `(code, rate, name)` entries scoped to `scope.tenant()` and
//!    `company_id`, distinguishes empty `Ok(Some(vec![]))` from unmounted
//!    `Ok(None)`, works for a non-Finance viewer scope, rejects `company_id <= 0`,
//!    and runs inside a `MutationTransaction` on a single-connection pool
//!    without taking a second connection (ADR 38).
use bilibi_database::{Error, MutationBoundary, Result};
use bilibi_database_pool::{pool_with, PoolLimits};
use bilibi_module_registry::{
    Catalog, Consumer, Contribution, Layer, Module, Provenance, RegistryError, Services,
};
use bilibi_ports::{
    on_client, Decimal, PortClient, Ports, TaxCode, TaxCodeCatalog, TaxCodeFuture, TaxCodeProvider,
    SERVICE, TAX_CODES,
};
use bilibi_tenancy::{Authentication, Scope};
use std::{sync::Arc, time::Duration};
use tokio_postgres::GenericClient;

const STUB_MODULE: &str = "stub/tax";
const SECOND_MODULE: &str = "stub/other_tax";
const UNDECLARED_MODULE: &str = "stub/undeclared_tax";

static BASE_PORTS_MODULE: Module = Module {
    id: "base/ports",
    layer: Layer::Base,
    dependencies: &[],
    migrations: &[],
    services: &[],
};
static STUB_PROVIDER_MODULE: Module = Module {
    id: STUB_MODULE,
    layer: Layer::Domains,
    dependencies: &["base/ports"],
    migrations: &[],
    services: &[],
};
static SECOND_PROVIDER_MODULE: Module = Module {
    id: SECOND_MODULE,
    layer: Layer::Domains,
    dependencies: &["base/ports"],
    migrations: &[],
    services: &[],
};
static UNDECLARED_PROVIDER_MODULE: Module = Module {
    id: UNDECLARED_MODULE,
    layer: Layer::Domains,
    dependencies: &[],
    migrations: &[],
    services: &[],
};

struct StubTaxCodes;

async fn list_active(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: i64,
) -> Result<Vec<TaxCode>> {
    let rows = client
        .query(
            "SELECT code, rate, name \
             FROM walkthrough_tax_codes \
             WHERE tenant_id = $1 AND company_id = $2 AND active = true \
             ORDER BY code ASC",
            &[&scope.tenant(), &company_id],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| TaxCode {
            code: row.get(0),
            rate: row.get(1),
            name: row.get(2),
        })
        .collect())
}

impl TaxCodeProvider for StubTaxCodes {
    fn list<'a>(
        &'a self,
        client: PortClient<'a>,
        scope: &'a Scope,
        company_id: i64,
    ) -> TaxCodeFuture<'a> {
        Box::pin(async move { on_client!(client, |c| list_active(c, scope, company_id).await) })
    }
}

static STUB_CATALOG: TaxCodeCatalog = TaxCodeCatalog {
    provider: &StubTaxCodes,
};

fn port_consumers() -> Vec<&'static Consumer> {
    inventory::iter::<Consumer>
        .into_iter()
        .filter(|consumer| consumer.module == "base/ports")
        .collect()
}

fn prove_boot_validation() -> std::result::Result<(Ports, Ports), RegistryError> {
    let consumers = port_consumers();
    let modules = [&BASE_PORTS_MODULE, &STUB_PROVIDER_MODULE];

    // 1. Unmounted (no TAX_CODES contribution).
    let unmounted_catalog = Catalog::build(&modules, consumers.clone(), vec![])?;
    let unmounted = Ports::from_catalog(&unmounted_catalog, &modules)?;
    assert!(!unmounted.tax_codes_available());
    println!("PASS boot: unmounted Ports builds with tax_codes_available() == false");

    // 2. Mounted (one valid TAX_CODES contribution).
    let valid_contribution = Contribution::new(
        TAX_CODES,
        "stub/tax.tax_codes",
        Provenance {
            module: STUB_MODULE,
            source: file!(),
            line: line!(),
        },
        &STUB_CATALOG,
    );
    let mounted_catalog = Catalog::build(&modules, consumers.clone(), vec![&valid_contribution])?;
    let mounted = Ports::from_catalog(&mounted_catalog, &modules)?;
    assert!(mounted.tax_codes_available());
    println!(
        "PASS boot: single valid TAX_CODES provider builds with tax_codes_available() == true"
    );

    // 3. Duplicate providers refused.
    let second_contribution = Contribution::new(
        TAX_CODES,
        "stub/other_tax.tax_codes",
        Provenance {
            module: SECOND_MODULE,
            source: file!(),
            line: line!(),
        },
        &STUB_CATALOG,
    );
    let two_modules = [
        &BASE_PORTS_MODULE,
        &STUB_PROVIDER_MODULE,
        &SECOND_PROVIDER_MODULE,
    ];
    let duplicate = Catalog::build(
        &two_modules,
        consumers.clone(),
        vec![&valid_contribution, &second_contribution],
    );
    assert!(
        matches!(duplicate, Err(RegistryError::Contribution(_))),
        "duplicate TAX_CODES providers must be refused"
    );
    println!("PASS boot: duplicate TAX_CODES providers are refused");

    // 4. Out-of-namespace ID refused.
    let bad_name = Contribution::new(
        TAX_CODES,
        "other/module.tax_codes",
        Provenance {
            module: STUB_MODULE,
            source: file!(),
            line: line!(),
        },
        &STUB_CATALOG,
    );
    let wrong_name = Catalog::build(&modules, consumers.clone(), vec![&bad_name]);
    assert!(
        matches!(wrong_name, Err(RegistryError::Contribution(_))),
        "out-of-namespace TAX_CODES ID must be refused"
    );
    println!("PASS boot: out-of-namespace TAX_CODES ID is refused");

    // 5. Missing base/ports dependency refused.
    let undeclared_contribution = Contribution::new(
        TAX_CODES,
        "stub/undeclared_tax.tax_codes",
        Provenance {
            module: UNDECLARED_MODULE,
            source: file!(),
            line: line!(),
        },
        &STUB_CATALOG,
    );
    let undeclared_modules = [&BASE_PORTS_MODULE, &UNDECLARED_PROVIDER_MODULE];
    let undeclared_catalog = Catalog::build(
        &undeclared_modules,
        consumers,
        vec![&undeclared_contribution],
    )?;
    let undeclared = Ports::from_catalog(&undeclared_catalog, &undeclared_modules);
    assert!(
        matches!(undeclared, Err(RegistryError::Contribution(_))),
        "provider missing base/ports dependency must be refused"
    );
    println!("PASS boot: provider omitting base/ports dependency is refused");

    Ok((unmounted, mounted))
}

#[tokio::main]
async fn main() -> Result<()> {
    bilibi_base::link();
    bilibi_core::link();
    let (unmounted, mounted) = prove_boot_validation().map_err(|error| {
        eprintln!("boot validation failed: {error}");
        Error::Internal
    })?;

    let url = std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?;
    // Pool size 1 proves ADR 38: calling `tax_codes` inside an open
    // `MutationTransaction` never requests a second connection from the pool.
    let pool = pool_with(
        &url,
        PoolLimits {
            size: 1,
            wait: Duration::from_secs(2),
            independent: 1,
        },
    )?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let modules = bilibi_module_registry::discover()?;
    let mut services = Services::default();
    services.provide("bootstrap.independent", Arc::new(pool.independent()))?;
    services.provide("bootstrap.background", Arc::new(pool.background()))?;
    services.provide("bootstrap.composition", Arc::new(bilibi_web::composition()))?;
    services.install(&modules)?;

    // Also prove the live installed `base/ports.directory` service is unmounted in Platform.
    let installed_ports = services.get::<Ports>(SERVICE)?;
    assert!(!installed_ports.tax_codes_available());

    let client = db.get_mut().await?;
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS walkthrough_tax_codes (
                 id bigserial PRIMARY KEY,
                 tenant_id bigint NOT NULL,
                 company_id bigint NOT NULL,
                 code varchar(50) NOT NULL,
                 rate numeric(9, 4) NOT NULL,
                 name varchar(200) NOT NULL,
                 active boolean NOT NULL DEFAULT true
             );
             TRUNCATE walkthrough_tax_codes RESTART IDENTITY;
             INSERT INTO walkthrough_tax_codes (tenant_id, company_id, code, rate, name, active)
             VALUES
                 (1, 1, 'SR',   6.0000, 'Standard Rated', true),
                 (1, 1, 'ZR',   0.0000, 'Zero Rated',     true),
                 (1, 1, 'OLD', 10.0000, 'Retired Tax',    false),
                 (1, 2, 'SST8', 8.0000, 'Service Tax 8%', true),
                 (2, 1, 'OTH', 12.0000, 'Other Tenant',   true);",
        )
        .await?;

    let auth = services.get::<Authentication>("base/tenancy.authentication")?;
    // Tenant 1 viewer (user 2): holds no Finance role.
    let viewer = auth
        .authenticate(&**client, 1, 2, "ports-tax".into())
        .await?;
    // Tenant 2 manager (user 5): separate tenant.
    let other_tenant = auth
        .authenticate(&**client, 2, 5, "ports-tax".into())
        .await?;

    // Unmounted returns None on plain client and inside MutationTransaction.
    assert_eq!(
        installed_ports.tax_codes(&**client, &viewer, 1).await?,
        None
    );
    assert_eq!(unmounted.tax_codes(&**client, &viewer, 1).await?, None);
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let tx = boundary
        .begin(client, viewer.mutation_context("ports.tax_codes.unmounted"))
        .await?;
    assert_eq!(unmounted.tax_codes(&tx, &viewer, 1).await?, None);
    tx.rollback().await?;
    println!("PASS unmounted: tax_codes returns Ok(None) on plain client and MutationTransaction");

    // Mounted returns only active codes for tenant 1, company 1, even for a non-Finance viewer.
    let codes = mounted
        .tax_codes(&**client, &viewer, 1)
        .await?
        .expect("provider is mounted");
    assert_eq!(codes.len(), 2);
    assert_eq!(codes[0].code, "SR");
    assert_eq!(codes[0].rate, Decimal::from(6));
    assert_eq!(codes[0].name, "Standard Rated");
    assert_eq!(codes[1].code, "ZR");
    assert_eq!(codes[1].rate, Decimal::ZERO);
    assert_eq!(codes[1].name, "Zero Rated");
    println!(
        "PASS mounted: non-Finance viewer reads active company 1 tax codes (inactive excluded)"
    );

    // Company scoping inside the same tenant.
    let company_2 = mounted
        .tax_codes(&**client, &viewer, 2)
        .await?
        .expect("provider is mounted");
    assert_eq!(company_2.len(), 1);
    assert_eq!(company_2[0].code, "SST8");
    assert_eq!(company_2[0].rate, Decimal::from(8));
    println!("PASS company isolation: company 2 returns only its own active tax codes");

    // Mounted company with zero active codes returns Some(vec![]), distinct from None.
    let empty = mounted.tax_codes(&**client, &viewer, 3).await?;
    assert_eq!(empty, Some(vec![]));
    println!("PASS empty vs unmounted: company with no active codes returns Ok(Some([]))");

    // Tenant isolation: tenant 2 sees only tenant 2's rows for company 1, and nothing for company 2.
    let tenant_2_c1 = mounted
        .tax_codes(&**client, &other_tenant, 1)
        .await?
        .expect("provider is mounted");
    assert_eq!(tenant_2_c1.len(), 1);
    assert_eq!(tenant_2_c1[0].code, "OTH");
    assert_eq!(tenant_2_c1[0].rate, Decimal::from(12));
    assert_eq!(
        mounted.tax_codes(&**client, &other_tenant, 2).await?,
        Some(vec![])
    );
    println!("PASS tenant isolation: tenant 2 never sees tenant 1 tax codes");

    // Invalid company IDs refused when mounted.
    assert!(matches!(
        mounted.tax_codes(&**client, &viewer, 0).await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        mounted.tax_codes(&**client, &viewer, -1).await,
        Err(Error::Invalid)
    ));
    println!("PASS validation: company_id <= 0 returns Err(Error::Invalid)");

    // ADR 38: inside MutationTransaction on pool size 1, sees uncommitted writes
    // via both `&MutationTransaction` and `tx.sql()` without taking a second slot.
    let tx = boundary
        .begin(client, viewer.mutation_context("ports.tax_codes.tx"))
        .await?;
    tx.sql()
        .execute(
            "INSERT INTO walkthrough_tax_codes (tenant_id, company_id, code, rate, name, active) \
             VALUES (1, 1, 'SVC', 8.0000, 'Service Tax', true)",
            &[],
        )
        .await?;
    let via_mut_tx = mounted
        .tax_codes(&tx, &viewer, 1)
        .await?
        .expect("provider is mounted");
    let via_sql_tx = mounted
        .tax_codes(tx.sql(), &viewer, 1)
        .await?
        .expect("provider is mounted");
    assert_eq!(via_mut_tx, via_sql_tx);
    let tx_codes: Vec<&str> = via_mut_tx.iter().map(|c| c.code.as_str()).collect();
    assert_eq!(tx_codes, vec!["SR", "SVC", "ZR"]);
    tx.rollback().await?;

    // Rolled-back row is no longer visible.
    let after_rollback = mounted
        .tax_codes(&**client, &viewer, 1)
        .await?
        .expect("provider is mounted");
    let post_codes: Vec<&str> = after_rollback.iter().map(|c| c.code.as_str()).collect();
    assert_eq!(post_codes, vec!["SR", "ZR"]);
    println!(
        "PASS ADR 38 transaction: MutationTransaction on pool size 1 sees uncommitted row and cleans up on rollback"
    );

    Ok(())
}
