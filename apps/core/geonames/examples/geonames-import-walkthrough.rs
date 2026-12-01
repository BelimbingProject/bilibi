//! Manual importer walkthrough against an explicitly supplied disposable,
//! migrated database. No test harness or assertions; prints each outcome.
//!
//! Serves the checked-in `sample/` payloads from a local HTTP fixture with
//! ETags (cities zipped on the fly, as GeoNames ships them) and runs the real
//! importer through: first import, 304 revalidation, local-name preservation
//! across an upstream change, an Admin1 division moved to another code, 503
//! and unreachable fallbacks, `force` refusing fallback, a payload with no valid rows, a database failure in a late batch,
//! the ETag-less cache lifetime and the capability-gated screen entry point.
use bilibi_database::Db;
#[path = "support/fixture.rs"]
mod fixture;

use bilibi_database::{Error, Result};
use bilibi_database_pool::{pool_with, Pool, PoolLimits};
use bilibi_geonames::{
    Dataset, DownloadStatus, Geonames, ImportError, ImportFailure, ImportOptions, ReferenceImport,
    Target, IMPORT_SERVICE, SERVICE, UPDATE,
};
use bilibi_module_registry::Services;
use bilibi_tenancy::{Authentication, Scope};
use fixture::{describe_cache, sample, sample_files, zip, Pause, Shared};
use std::{sync::Arc, time::Duration};

async fn run(
    db: &mut Db,
    label: &str,
    importer: &ReferenceImport,
    options: &ImportOptions,
    fixture: &Shared,
) {
    let before = fixture.lock().unwrap().requests;
    println!("== {label}");
    match importer.run(db, options).await {
        Ok(reports) => reports.iter().for_each(|report| println!("  {report}")),
        Err(error) => println!("  refused — {error}"),
    }
    println!(
        "  requests made: {}",
        fixture.lock().unwrap().requests - before
    );
}

fn cache(options: &ImportOptions, file: &str) {
    describe_cache(&options.cache_dir, file);
}

async fn counts(db: &bilibi_database::Db) -> Result<()> {
    let row = db.get().await?.query_one(
        "SELECT (SELECT count(*) FROM geonames_countries) c, (SELECT count(*) FROM geonames_admin1) a, (SELECT count(*) FROM geonames_cities) t",
        &[],
    ).await?;
    let (c, a, t): (i64, i64, i64) = (row.get(0), row.get(1), row.get(2));
    println!("  rows: countries {c}, admin1 {a}, cities {t}");
    Ok(())
}

fn main() -> Result<()> {
    fixture::walkthrough_runtime()
        .map_err(|_| Error::Internal)?
        .block_on(walkthrough())
}

async fn walkthrough() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_GEONAMES_DEMO").as_deref() != Ok("yes") {
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = pool_with(
        &std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?,
        PoolLimits {
            size: 1,
            wait: Duration::from_secs(2),
            independent: 2,
        },
    )?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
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
    let importer = services.get::<ReferenceImport>(IMPORT_SERVICE)?;
    let geo = services.get::<Geonames>(SERVICE)?;
    db.get().await?
        .batch_execute("TRUNCATE address_person_subjects, address_attachments, addresses, geonames_postcode_overrides, geonames_cities, geonames_postcodes, geonames_admin1, geonames_countries RESTART IDENTITY")
        .await?;

    let (port, fixture) = fixture::start().await.map_err(|_| Error::Internal)?;
    let cache_dir = fixture::cache_dir("walkthrough");
    let options = ImportOptions {
        cache_dir: cache_dir.clone(),
        base_url: format!("http://127.0.0.1:{port}/dump"),
        ..ImportOptions::default()
    };
    println!(
        "fixture http://127.0.0.1:{port}/dump, cache {}",
        cache_dir.display()
    );
    counts(db).await?;

    run(
        db,
        "first import: every dataset downloads",
        &importer,
        &options,
        &fixture,
    )
    .await;
    counts(db).await?;
    cache(&options, "countryInfo.txt");
    println!(
        "  MY: {:?}",
        geo.get_country(db, "MY")
            .await?
            .map(|c| (c.country, c.capital, c.population))
    );
    println!(
        "  MY Admin1: {:?}",
        geo.list_admin1(db, "MY")
            .await?
            .iter()
            .map(|a| (a.code.clone(), a.name.clone()))
            .collect::<Vec<_>>()
    );
    println!(
        "  MY cities 'K': {:?}",
        geo.search_city_names(db, "MY", "K", None).await?
    );
    println!(
        "  Osaka (impossible date): {:?}",
        geo.get_city_by_geoname_id(db, 1853909)
            .await?
            .map(|c| c.modification_date)
    );

    run(
        db,
        "second run: the server confirms every cached file (304)",
        &importer,
        &options,
        &fixture,
    )
    .await;

    println!("== an operator renames MY and MY.14 locally");
    db.get()
        .await?
        .batch_execute(
            "UPDATE geonames_countries SET country='Malaysia (local)' WHERE iso='MY';
         UPDATE geonames_admin1 SET name='Wilayah Persekutuan Kuala Lumpur' WHERE code='MY.14';",
        )
        .await?;
    {
        let mut f = fixture.lock().unwrap();
        let countries = String::from_utf8(sample("countryInfo.txt"))
            .unwrap()
            .replace(
                "Malaysia\tKuala Lumpur\t329750\t31528585",
                "Malaysia (upstream)\tPutrajaya\t329750\t33000000",
            );
        f.files
            .insert("countryInfo.txt".into(), countries.into_bytes());
        let admin1 = String::from_utf8(sample("admin1CodesASCII.txt"))
            .unwrap()
            .replace(
                "MY.14\tKuala Lumpur\tKuala Lumpur",
                "MY.14\tKL (upstream)\tKL upstream ASCII",
            );
        f.files
            .insert("admin1CodesASCII.txt".into(), admin1.into_bytes());
    }
    run(
        db,
        "upstream changed MY and MY.14: a re-import refreshes facts, keeps local names",
        &importer,
        &options,
        &fixture,
    )
    .await;
    println!(
        "  MY: {:?}",
        geo.get_country(db, "MY")
            .await?
            .map(|c| (c.country, c.capital, c.population))
    );
    println!(
        "  MY.14: {:?}",
        geo.get_admin1(db, "MY.14")
            .await?
            .map(|a| (a.name, a.alt_name))
    );

    println!("== upstream moves Penang from MY.09 to MY.15, keeping its GeoNames ID");
    {
        let mut f = fixture.lock().unwrap();
        let admin1 = String::from_utf8(f.files["admin1CodesASCII.txt"].clone())
            .unwrap()
            .replace("MY.09\tPenang", "MY.15\tPenang");
        f.files
            .insert("admin1CodesASCII.txt".into(), admin1.into_bytes());
    }
    run(
        db,
        "a re-import adds the new code; the old code stays and gives up the ID",
        &importer,
        &ImportOptions {
            datasets: vec![Dataset::Admin1],
            ..options.clone()
        },
        &fixture,
    )
    .await;
    println!(
        "  MY Admin1: {:?}",
        geo.list_admin1(db, "MY")
            .await?
            .iter()
            .map(|a| (a.code.clone(), a.name.clone(), a.geoname_id))
            .collect::<Vec<_>>()
    );

    fixture.lock().unwrap().status = Some(503);
    run(
        db,
        "the server answers 503: imports continue from the cache",
        &importer,
        &options,
        &fixture,
    )
    .await;
    run(
        db,
        "…but --force refuses to fall back",
        &importer,
        &ImportOptions {
            force: true,
            ..options.clone()
        },
        &fixture,
    )
    .await;
    fixture.lock().unwrap().status = None;

    let unreachable = ImportOptions {
        base_url: "http://127.0.0.1:9/dump".into(),
        datasets: vec![Dataset::Countries],
        ..options.clone()
    };
    run(
        db,
        "the server is unreachable: countries continue from the cache",
        &importer,
        &unreachable,
        &fixture,
    )
    .await;

    println!("== upstream countries file is now only comments");
    cache(&options, "countryInfo.txt");
    fixture.lock().unwrap().files.insert(
        "countryInfo.txt".into(),
        b"# maintenance\n# nothing here\n".to_vec(),
    );
    run(
        db,
        "a payload with no valid rows is refused and the existing cache kept",
        &importer,
        &ImportOptions {
            datasets: vec![Dataset::Countries],
            ..options.clone()
        },
        &fixture,
    )
    .await;
    cache(&options, "countryInfo.txt");
    counts(db).await?;

    println!("== upstream cities: 1,200 valid rows, then one naming an unknown country (row 1,201, third batch)");
    let mut big = String::new();
    for n in 0..1200 {
        big.push_str(&format!("{}\tTown {n}\tTown {n}\t\t3.{n}\t101.{n}\tP\tPPL\tMY\t\t14\t\t\t\t{n}\t\t1\tAsia/Kuala_Lumpur\t2024-01-01\n", 5_000_000 + n));
    }
    big.push_str(
        "5999999\tNowhere\tNowhere\t\t1.0\t1.0\tP\tPPL\tZZ\t\t\t\t\t\t1\t\t1\tUTC\t2024-01-01\n",
    );
    fixture.lock().unwrap().files.insert(
        "cities15000.zip".into(),
        zip("cities15000.txt", big.as_bytes()),
    );
    cache(&options, "cities15000.zip");
    run(
        db,
        "the database refuses one row: the whole dataset rolls back",
        &importer,
        &ImportOptions {
            datasets: vec![Dataset::Cities],
            ..options.clone()
        },
        &fixture,
    )
    .await;
    counts(db).await?;
    cache(&options, "cities15000.zip");
    println!(
        "  extracted entry after failure exists: {}",
        options.cache_dir.join("cities15000.txt").exists()
    );

    println!("== the server is restored to the sample payloads");
    fixture.lock().unwrap().files = sample_files();
    run(
        db,
        "the existing cache is revalidated (304)",
        &importer,
        &ImportOptions {
            datasets: vec![Dataset::Cities],
            ..options.clone()
        },
        &fixture,
    )
    .await;

    std::fs::remove_file(options.cache_dir.join("admin1CodesASCII.txt.etag"))
        .map_err(|_| Error::Internal)?;
    run(
        db,
        "an Admin1 cache without an ETag is trusted for 7 days: no request",
        &importer,
        &ImportOptions {
            datasets: vec![Dataset::Admin1],
            ..options.clone()
        },
        &fixture,
    )
    .await;
    run(
        db,
        "…unless forced",
        &importer,
        &ImportOptions {
            datasets: vec![Dataset::Admin1],
            force: true,
            ..options.clone()
        },
        &fixture,
    )
    .await;

    println!("== the screen entry point checks admin.geonames.update (platform) on every call");
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let client = db.get().await?;
    client.execute("INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING", &[]).await?;
    let admin = authentication
        .authenticate(&**client, 1, 4, "walkthrough".into())
        .await?;
    let viewer = authentication
        .authenticate(&**client, 1, 2, "walkthrough".into())
        .await?;
    let countries = ImportOptions {
        datasets: vec![Dataset::Countries],
        ..options.clone()
    };
    for (label, scope) in [("operator admin", &admin), ("viewer", &viewer)] {
        match importer.run_as(db, scope, &countries).await {
            Ok(reports) => reports
                .iter()
                .for_each(|report| println!("  {label}: {report}")),
            Err(error) => println!("  {label}: refused — {error}"),
        }
    }

    let exchanges: i64 = db.get().await?
        .query_one("SELECT count(*) FROM base_integration_exchanges WHERE system='geonames' AND tenant_id IS NULL", &[])
        .await?
        .get(0);
    println!("== {exchanges} GeoNames downloads recorded as system exchanges");
    db.release();
    slow_work_proof(&pool, &importer, &geo, &admin, &options, &fixture).await?;
    let _ = std::fs::remove_dir_all(&cache_dir);
    Ok(())
}

async fn wait_for_pause<T>(
    pause: &Pause,
    task: &mut tokio::task::JoinHandle<T>,
) -> std::result::Result<(), Error> {
    let entered = pause.entered.notified();
    tokio::pin!(entered);
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(5), &mut entered) => {
            result.map_err(|_| Error::Internal)
        }
        finished = &mut *task => {
            let _ = finished;
            Err(Error::Internal)
        }
    }
}

async fn slow_work_proof(
    pool: &Pool,
    importer: &Arc<ReferenceImport>,
    geo: &Arc<Geonames>,
    admin: &Scope,
    options: &ImportOptions,
    fixture: &Shared,
) -> Result<()> {
    println!("== 1-slot pool slow-work proofs");

    println!("  stage: cached-read-off-connection");
    let cached_dir = options.cache_dir.join("cached-only");
    std::fs::create_dir_all(&cached_dir).map_err(|_| Error::Internal)?;
    let payload = cached_dir.join("countryInfo.txt");
    let cached = String::from_utf8(sample("countryInfo.txt"))
        .unwrap()
        .replace("Kuala Lumpur", "CachedCapital");
    std::fs::write(&payload, cached).map_err(|_| Error::Internal)?;
    let cached_options = ImportOptions {
        datasets: vec![Dataset::Countries],
        cache_dir: cached_dir.clone(),
        ..options.clone()
    };
    let requests_before = fixture.lock().unwrap().requests;
    let mut import_db = pool.open();
    let reports = fixture::while_cached_read_waits(
        &payload,
        importer.run(&mut import_db, &cached_options),
        async {
            let other = pool.open();
            let during = geo
                .get_country(&other, "MY")
                .await?
                .and_then(|row| row.capital);
            assert_ne!(during.as_deref(), Some("CachedCapital"));
            Ok(())
        },
    )
    .await?
    .expect("valid cached data must import");
    assert_eq!(reports[0].download, DownloadStatus::Fresh);
    assert_eq!(fixture.lock().unwrap().requests, requests_before);
    let mut check_db = pool.open();
    let updated = geo
        .get_country(&check_db, "MY")
        .await?
        .and_then(|row| row.capital);
    assert_eq!(updated.as_deref(), Some("CachedCapital"));
    check_db.release();
    let _ = std::fs::remove_dir_all(&cached_dir);

    println!("  stage: paused-download-revoked-permission");
    let force_countries = ImportOptions {
        datasets: vec![Dataset::Countries],
        force: true,
        ..options.clone()
    };
    let force_two = ImportOptions {
        datasets: vec![Dataset::Countries, Dataset::Admin1],
        force: true,
        ..options.clone()
    };
    let before_capital = geo
        .get_country(&check_db, "MY")
        .await?
        .and_then(|c| c.capital);
    let before_etag = std::fs::read(options.cache_dir.join("countryInfo.txt.etag"))
        .map_err(|_| Error::Internal)?;
    let before_cache =
        std::fs::read(options.cache_dir.join("countryInfo.txt")).map_err(|_| Error::Internal)?;
    let log_before = fixture::decision_count(&check_db, false).await?;
    let allows_before = fixture::decision_count(&check_db, true).await?;
    check_db.release();
    {
        let mut f = fixture.lock().unwrap();
        let countries = String::from_utf8(sample("countryInfo.txt"))
            .unwrap()
            .replace("Kuala Lumpur", "RevokedCapital");
        f.files
            .insert("countryInfo.txt".into(), countries.into_bytes());
    }
    let requests_before = fixture.lock().unwrap().requests;
    let pause = Pause::default();
    fixture.lock().unwrap().pause = Some(pause.clone());
    let imp = importer.clone();
    let scope = admin.clone();
    let opts = force_two;
    let pool_for_import = pool.clone();
    let mut task = tokio::spawn(async move {
        let mut db = pool_for_import.open();
        imp.run_as(&mut db, &scope, &opts).await
    });
    wait_for_pause(&pause, &mut task).await?;
    {
        let other = pool.open();
        let during = geo.get_country(&other, "MY").await?.and_then(|c| c.capital);
        assert_eq!(
            during, before_capital,
            "1-slot pool must serve unrelated reads while download is paused"
        );
        other
            .get()
            .await?
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) \
                 VALUES(1,4,$1,false,'all')",
                &[&UPDATE],
            )
            .await?;
    }
    pause.release.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    assert!(
        matches!(outcome, Err(ImportError::Access(Error::Forbidden))),
        "revoking admin.geonames.update during pause must refuse before commit: {outcome:?}"
    );
    assert_eq!(
        fixture.lock().unwrap().requests - requests_before,
        1,
        "revoked run_as must stop before downloading the second dataset"
    );
    let after_capital = geo
        .get_country(&check_db, "MY")
        .await?
        .and_then(|c| c.capital);
    assert_eq!(after_capital, before_capital);
    assert_eq!(
        fixture::decision_count(&check_db, false).await?,
        log_before + 1
    );
    assert_eq!(
        fixture::decision_count(&check_db, true).await?,
        allows_before + 1
    );
    assert_eq!(
        std::fs::read(options.cache_dir.join("countryInfo.txt.etag"))
            .map_err(|_| Error::Internal)?,
        before_etag,
    );
    assert_eq!(
        std::fs::read(options.cache_dir.join("countryInfo.txt")).map_err(|_| Error::Internal)?,
        before_cache,
        "refused import must preserve the approved cache"
    );
    check_db
        .get()
        .await?
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=4 AND capability=$1",
            &[&UPDATE],
        )
        .await?;
    check_db.release();

    println!("  stage: paused-download-positive-control");
    {
        let mut f = fixture.lock().unwrap();
        let countries = String::from_utf8(sample("countryInfo.txt"))
            .unwrap()
            .replace("Kuala Lumpur", "ConcurrentCapital");
        f.files
            .insert("countryInfo.txt".into(), countries.into_bytes());
    }
    let pause = Pause::default();
    fixture.lock().unwrap().pause = Some(pause.clone());
    let imp = importer.clone();
    let scope = admin.clone();
    let opts = force_countries.clone();
    let mut import_db = pool.open();
    let mut task = tokio::spawn(async move {
        imp.import_as(
            &mut import_db,
            &scope,
            Target::Dataset(Dataset::Countries),
            &opts,
        )
        .await
    });
    wait_for_pause(&pause, &mut task).await?;
    {
        let other = pool.open();
        let during = geo.get_country(&other, "MY").await?.and_then(|c| c.capital);
        assert_eq!(during, before_capital);
    }
    pause.release.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    assert!(
        outcome.is_ok(),
        "positive control must commit when permission stays intact: {outcome:?}"
    );
    let updated = geo
        .get_country(&check_db, "MY")
        .await?
        .and_then(|c| c.capital);
    assert_eq!(updated.as_deref(), Some("ConcurrentCapital"));
    check_db.release();

    println!("  stage: spillover-late-failure-rollback");
    let cities_before: i64 = check_db
        .get()
        .await?
        .query_one("SELECT count(*) FROM geonames_cities", &[])
        .await?
        .get(0);
    let before_zip =
        std::fs::read(options.cache_dir.join("cities15000.zip")).map_err(|_| Error::Internal)?;
    let before_entry =
        std::fs::read(options.cache_dir.join("cities15000.txt")).map_err(|_| Error::Internal)?;
    check_db.release();
    let pad = "a".repeat(16 * 1024);
    let mut spillover = String::with_capacity(18 << 20);
    for n in 0..1100 {
        spillover.push_str(&format!(
            "{}\tSpill {n}\tSpill {n}\t{pad}\t3.1\t101.6\tP\tPPL\tMY\t\t14\t\t\t\t{n}\t\t1\tAsia/Kuala_Lumpur\t2024-01-01\n",
            6_000_000 + n
        ));
    }
    spillover.push_str(
        "6999999\tTailFail\tTailFail\t\t1.0\t1.0\tP\tPPL\tZZ\t\t\t\t\t\t1\t\t1\tUTC\t2024-01-01\n",
    );
    fixture.lock().unwrap().files.insert(
        "cities15000.zip".into(),
        zip("cities15000.txt", spillover.as_bytes()),
    );
    let mut import_db = pool.open();
    let outcome = importer
        .run(
            &mut import_db,
            &ImportOptions {
                datasets: vec![Dataset::Cities],
                ..options.clone()
            },
        )
        .await;
    assert!(
        matches!(
            outcome,
            Err(ImportError::Import(
                Target::Dataset(Dataset::Cities),
                ImportFailure::Database(_)
            ))
        ),
        "late failure in streamed tail must fail import: {outcome:?}"
    );
    let cities_after: i64 = check_db
        .get()
        .await?
        .query_one("SELECT count(*) FROM geonames_cities", &[])
        .await?
        .get(0);
    assert_eq!(
        cities_after, cities_before,
        "every prefetched and streamed batch must roll back atomically"
    );
    assert_eq!(
        std::fs::read(options.cache_dir.join("cities15000.txt")).map_err(|_| Error::Internal)?,
        before_entry,
    );
    assert_eq!(
        std::fs::read(options.cache_dir.join("cities15000.zip")).map_err(|_| Error::Internal)?,
        before_zip
    );
    check_db.release();

    println!("  stage: duplicate-city-across-prefetch-cutoff");
    let padding = "a".repeat(16 * 1024);
    let mut cities = String::new();
    let mut rows = 0;
    while cities.len() < (16 << 20) - (32 << 10) {
        cities.push_str(&format!(
            "{}\tBatch Town\tBatch Town\t{padding}\t3.1\t101.6\tP\tPPL\tMY\t\t14\t\t\t\t1\t\t1\tUTC\t2024-01-01\n",
            7_000_000 + rows,
        ));
        rows += 1;
    }
    assert!(rows % 500 < 499);
    cities.push_str(&format!(
        "7999999\tWrong City\tWrong City\t{padding}{padding}\t1.0\t1.0\tP\tPPL\tZZ\t\t\t\t\t\t1\t\t1\tUTC\t2024-01-01\n"
    ));
    cities.push_str(
        "7999999\tCorrected City\tCorrected City\t\t3.1\t101.6\tP\tPPL\tMY\t\t14\t\t\t\t1\t\t1\tUTC\t2024-01-01\n",
    );
    fixture.lock().unwrap().files.insert(
        "cities15000.zip".into(),
        zip("cities15000.txt", cities.as_bytes()),
    );
    let mut import_db = pool.open();
    importer
        .run(
            &mut import_db,
            &ImportOptions {
                datasets: vec![Dataset::Cities],
                ..options.clone()
            },
        )
        .await
        .expect("the later city must replace the invalid duplicate in the same batch");
    let name: String = check_db
        .get()
        .await?
        .query_one(
            "SELECT name FROM geonames_cities WHERE geoname_id=7999999",
            &[],
        )
        .await?
        .get(0);
    assert_eq!(name, "Corrected City");
    println!("  all 1-slot pool slow-work proofs passed");
    Ok(())
}
