//! Manual postcode walkthrough against an explicitly supplied disposable,
//! migrated database. No test harness or assertions; prints each outcome.
//!
//! Serves the checked-in `sample/` payloads from a local GeoNames stand-in
//! and runs the importer with Malaysia's postcodes opted in, then the
//! operator corrections: the capability gate, a created row, a refused draft,
//! an inline place-name correction, a stale revision, a refresh that keeps
//! both corrections, an upstream change that appears beside the operator's
//! record, a no-valid-rows payload with the cache restored, a country not
//! imported, a malformed `--postcodes`, and the audit trail of the sidecar.
use bilibi_database::Db;
#[path = "support/fixture.rs"]
mod fixture;

use bilibi_database::{Error, Result};
use bilibi_database_pool::{pool_with, Pool, PoolLimits};
use bilibi_geonames::{
    Dataset, DownloadStatus, Geonames, ImportError, ImportFailure, ImportOptions, IndexQuery,
    PostcodeDraft, PostcodeWriteError, ReferenceImport, Target, IMPORT_SERVICE, SERVICE, UPDATE,
};
use bilibi_module_registry::Services;
use bilibi_tenancy::{Authentication, Scope};
use fixture::{describe_cache, sample, zip, Pause, Shared};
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

async fn rows(db: &Db, geo: &Geonames, label: &str) -> Result<()> {
    let page = geo
        .page_postcodes(
            db,
            &IndexQuery {
                page_size: Some(100),
                sort_by: Some("postcode".into()),
                ..IndexQuery::default()
            },
        )
        .await?;
    println!("  {label}: {} MY rows", page.total_entries);
    for entry in &page.entries {
        println!(
            "    #{} {} {:<26} admin1 {:<5} {:?} {}",
            entry.id,
            entry.postcode,
            entry.place_name,
            entry.admin1_code.as_deref().unwrap_or("-"),
            entry.provenance,
            entry.revision
        );
    }
    Ok(())
}

fn outcome(
    label: &str,
    result: std::result::Result<bilibi_geonames::PostcodeIndex, PostcodeWriteError>,
) {
    match result {
        Ok(entry) => println!(
            "  {label}: ok — #{} {} {} ({:?}, revision {})",
            entry.id, entry.postcode, entry.place_name, entry.provenance, entry.revision
        ),
        Err(PostcodeWriteError::Invalid(errors)) => {
            println!("  {label}: refused —");
            for error in errors {
                println!("    {} {}", error.field, error.message);
            }
        }
        Err(error) => println!("  {label}: refused — {error}"),
    }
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
    let client = db.get().await?;
    client
        .batch_execute("TRUNCATE address_person_subjects, address_attachments, addresses, geonames_postcode_overrides, geonames_cities, geonames_postcodes, geonames_admin1, geonames_countries RESTART IDENTITY")
        .await?;

    let (port, fixture) = fixture::start().await.map_err(|_| Error::Internal)?;
    let cache_dir = fixture::cache_dir("postcodes");
    let options = ImportOptions {
        datasets: vec![Dataset::Countries, Dataset::Admin1],
        postcodes: vec!["MY".into()],
        cache_dir: cache_dir.clone(),
        base_url: format!("http://127.0.0.1:{port}/dump"),
        postcodes_url: format!("http://127.0.0.1:{port}/zip"),
        ..ImportOptions::default()
    };
    let only_my = ImportOptions {
        datasets: Vec::new(),
        ..options.clone()
    };
    println!(
        "fixture http://127.0.0.1:{port}, cache {}",
        cache_dir.display()
    );
    println!(
        "== before: presence {:?}, MY postcodes {:?}",
        geo.presence(db).await?,
        geo.search_postcodes(db, "MY", "").await?
    );

    run(
        db,
        "countries, Admin1 and the opted-in MY postcodes download",
        &importer,
        &options,
        &fixture,
    )
    .await;
    println!(
        "  presence {:?}; postcodes per country {:?}",
        geo.presence(db).await?,
        geo.list_postcode_country_summaries(db, &IndexQuery::default())
            .await?
            .iter()
            .map(|s| (s.country_iso.clone(), s.record_count))
            .collect::<Vec<_>>()
    );
    println!(
        "  MY '5…': {:?}",
        geo.search_postcodes(db, "MY", "5").await?
    );
    println!(
        "  50000: {:?}",
        geo.lookup_postcode(db, "MY", "50000")
            .await?
            .iter()
            .map(|p| (
                p.place_name.clone(),
                p.admin_name1.clone(),
                p.admin_name2.clone()
            ))
            .collect::<Vec<_>>()
    );
    rows(db, &geo, "after the first import").await?;

    println!("== opt-in only: the default options import no postcodes at all");
    println!(
        "  default postcodes: {:?}",
        ImportOptions::default().postcodes
    );
    match ImportOptions::from_args(&["--postcodes".into(), "my, sg,M1".into()]) {
        Ok(parsed) => println!("  --postcodes my, sg,M1 parsed as {:?}", parsed.postcodes),
        Err(message) => println!("  --postcodes my, sg,M1 refused — {message}"),
    }
    match ImportOptions::from_args(&["--postcodes".into(), "my,sg".into()]) {
        Ok(parsed) => println!("  --postcodes my,sg parsed as {:?}", parsed.postcodes),
        Err(message) => println!("  --postcodes my,sg refused — {message}"),
    }
    fixture.lock().unwrap().files.insert(
        "BR.zip".into(),
        zip("BR.txt", b"BR\t01000-000\tSao Paulo\n"),
    );
    run(
        db,
        "a country that is not imported is refused before any row is written",
        &importer,
        &ImportOptions {
            postcodes: vec!["BR".into()],
            ..only_my.clone()
        },
        &fixture,
    )
    .await;

    println!("== operator corrections check admin.geonames.update (platform) on every call");
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    db.get().await?.execute("INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1) ON CONFLICT DO NOTHING", &[]).await?;
    let admin: Scope = authentication
        .authenticate(&**db.get().await?, 1, 4, "walkthrough".into())
        .await?;
    let viewer: Scope = authentication
        .authenticate(&**db.get().await?, 1, 2, "walkthrough".into())
        .await?;
    let created = PostcodeDraft {
        country_iso: Some("my".into()),
        postcode: Some("50490".into()),
        place_name: Some("Bukit Damansara".into()),
        admin1_code: Some("MY.14".into()),
        latitude: Some("3.1520".into()),
        longitude: Some("101.6610".into()),
        accuracy: Some("4".into()),
    };
    outcome(
        "viewer creates 50490",
        geo.create_postcode(db, &viewer, &created).await,
    );
    outcome(
        "operator admin creates 50490",
        geo.create_postcode(db, &admin, &created).await,
    );
    outcome(
        "a draft with every kind of mistake",
        geo.create_postcode(
            db,
            &admin,
            &PostcodeDraft {
                country_iso: Some("zz".into()),
                postcode: Some("   ".into()),
                place_name: Some("x".repeat(181)),
                admin1_code: Some("SG.01".into()),
                latitude: Some("abc".into()),
                longitude: Some("190".into()),
                accuracy: Some("9".into()),
            },
        )
        .await,
    );
    outcome(
        "a coordinate without its pair",
        geo.create_postcode(
            db,
            &admin,
            &PostcodeDraft {
                country_iso: Some("MY".into()),
                postcode: Some("50491".into()),
                place_name: Some("Half a point".into()),
                latitude: Some("3.1".into()),
                ..PostcodeDraft::default()
            },
        )
        .await,
    );
    outcome(
        "an Admin1 of another country",
        geo.create_postcode(
            db,
            &admin,
            &PostcodeDraft {
                admin1_code: Some("SG.01".into()),
                ..created.clone()
            },
        )
        .await,
    );

    let first = geo
        .page_postcodes(
            db,
            &IndexQuery {
                search: Some("50000".into()),
                ..IndexQuery::default()
            },
        )
        .await?
        .entries
        .remove(0);
    println!(
        "== inline place-name correction of upstream row #{} (revision {})",
        first.id, first.revision
    );
    let correction = PostcodeDraft {
        place_name: Some("Kuala Lumpur (corrected)".into()),
        ..PostcodeDraft::default()
    };
    outcome(
        "viewer corrects it",
        geo.update_postcode(db, &viewer, first.id, &first.revision, &correction)
            .await,
    );
    outcome(
        "operator admin corrects it",
        geo.update_postcode(db, &admin, first.id, &first.revision, &correction)
            .await,
    );
    outcome(
        "…and again with the revision the page still holds",
        geo.update_postcode(db, &admin, first.id, &first.revision, &correction)
            .await,
    );
    outcome(
        "an unknown id",
        geo.update_postcode(db, &admin, 999_999, "source:999999:0", &correction)
            .await,
    );
    println!(
        "  50000 now: {:?}",
        geo.lookup_postcode(db, "MY", "50000")
            .await?
            .iter()
            .map(|p| (
                p.place_name.clone(),
                p.admin_name1.clone(),
                p.admin_name2.clone()
            ))
            .collect::<Vec<_>>()
    );
    rows(db, &geo, "after the corrections").await?;

    run(
        db,
        "refresh MY (304): upstream rows replaced, both corrections materialized again",
        &importer,
        &only_my,
        &fixture,
    )
    .await;
    rows(db, &geo, "after the refresh").await?;

    println!("== upstream changes the 50000 row (new coordinates)");
    let changed = String::from_utf8(sample("MY.txt")).unwrap().replace(
        "MY\t50000\tKuala Lumpur\tKuala Lumpur\t14\tKuala Lumpur\tKUL\t\t\t3.1516\t101.6942\t4",
        "MY\t50000\tKuala Lumpur\tKuala Lumpur\t14\tKuala Lumpur\tKUL\t\t\t3.1500\t101.7000\t4",
    );
    fixture
        .lock()
        .unwrap()
        .files
        .insert("MY.zip".into(), zip("MY.txt", changed.as_bytes()));
    run(
        db,
        "refresh MY: the changed upstream row no longer matches the snapshot",
        &importer,
        &only_my,
        &fixture,
    )
    .await;
    println!(
        "  50000 now: {:?}",
        geo.lookup_postcode(db, "MY", "50000")
            .await?
            .iter()
            .map(|p| (p.place_name.clone(), p.latitude, p.longitude))
            .collect::<Vec<_>>()
    );
    rows(db, &geo, "after the upstream change").await?;

    println!("== upstream MY file holds only another country's line");
    describe_cache(&cache_dir, "MY.zip");
    fixture.lock().unwrap().files.insert(
        "MY.zip".into(),
        zip(
            "MY.txt",
            b"SG\t018956\tMarina Bay\tCentral Singapore\t01\t\t\t\t\t1.2816\t103.8636\t4\n",
        ),
    );
    run(
        db,
        "a payload with no valid MY rows is refused; the old rows and the cache stay",
        &importer,
        &only_my,
        &fixture,
    )
    .await;
    describe_cache(&cache_dir, "MY.zip");
    println!(
        "  extracted entry after failure exists: {}",
        cache_dir.join("MY.txt").exists()
    );
    rows(db, &geo, "after the refused refresh").await?;

    let mutations = db.get().await?
        .query(
            "SELECT event, actor_id, auditable_id, old_values->>'place_name', new_values->>'place_name' \
             FROM base_audit_mutations WHERE auditable_type='geonames_postcode_override' ORDER BY id",
            &[],
        )
        .await?;
    println!("== {} sidecar writes in the audit trail", mutations.len());
    for row in &mutations {
        println!(
            "  {} by user {} on override {}: {:?} -> {:?}",
            row.get::<_, String>(0),
            row.get::<_, i64>(1),
            row.get::<_, String>(2),
            row.get::<_, Option<String>>(3),
            row.get::<_, Option<String>>(4)
        );
    }
    let reference_writes: i64 = db.get().await?
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE auditable_type LIKE 'geonames_%' AND auditable_type <> 'geonames_postcode_override'",
            &[],
        )
        .await?
        .get(0);
    println!("  reference-table writes audited: {reference_writes}");
    db.release();
    slow_work_proof(&pool, &importer, &geo, &admin, &only_my, &fixture).await?;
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
    only_my: &ImportOptions,
    fixture: &Shared,
) -> Result<()> {
    println!("== 1-slot pool postcode slow-work proofs");

    println!("  stage: cached-postcodes-read-off-connection");
    let cached_dir = only_my.cache_dir.join("cached-only");
    std::fs::create_dir_all(&cached_dir).map_err(|_| Error::Internal)?;
    let mut cached = sample("MY.txt");
    cached.extend_from_slice(b"\nMY\t50998\tCached Place\n");
    let payload = cached_dir.join("MY.txt");
    std::fs::write(cached_dir.join("MY.zip"), zip("MY.txt", &cached))
        .map_err(|_| Error::Internal)?;
    std::fs::write(&payload, cached).map_err(|_| Error::Internal)?;
    let cached_options = ImportOptions {
        cache_dir: cached_dir.clone(),
        ..only_my.clone()
    };
    let requests_before = fixture.lock().unwrap().requests;
    let mut import_db = pool.open();
    let reports = fixture::while_cached_read_waits(
        &payload,
        importer.run(&mut import_db, &cached_options),
        async {
            let other = pool.open();
            assert!(geo.lookup_postcode(&other, "MY", "50998").await?.is_empty());
            Ok(())
        },
    )
    .await?
    .expect("valid cached data must import");
    assert_eq!(reports[0].download, DownloadStatus::Fresh);
    assert_eq!(fixture.lock().unwrap().requests, requests_before);
    let mut check_db = pool.open();
    assert!(geo
        .lookup_postcode(&check_db, "MY", "50998")
        .await?
        .iter()
        .any(|row| row.place_name == "Cached Place"));
    check_db.release();
    let _ = std::fs::remove_dir_all(&cached_dir);

    println!("  stage: paused-postcodes-concurrent-correction");
    fixture
        .lock()
        .unwrap()
        .files
        .insert("MY.zip".into(), zip("MY.txt", &sample("MY.txt")));
    let force_my = ImportOptions {
        force: true,
        ..only_my.clone()
    };
    let pause = Pause::default();
    fixture.lock().unwrap().pause = Some(pause.clone());
    let imp = importer.clone();
    let scope = admin.clone();
    let opts = force_my.clone();
    let mut import_db = pool.open();
    let mut task = tokio::spawn(async move {
        imp.import_as(
            &mut import_db,
            &scope,
            Target::Postcodes("MY".into()),
            &opts,
        )
        .await
    });
    wait_for_pause(&pause, &mut task).await?;
    {
        let mut other = pool.open();
        let existing = geo.lookup_postcode(&other, "MY", "50000").await?;
        assert!(
            !existing.is_empty(),
            "1-slot pool must serve lookups while postcode download is paused"
        );
        let concurrent = PostcodeDraft {
            country_iso: Some("MY".into()),
            postcode: Some("50499".into()),
            place_name: Some("Concurrent Hills".into()),
            admin1_code: Some("MY.14".into()),
            ..PostcodeDraft::default()
        };
        geo.create_postcode(&mut other, admin, &concurrent)
            .await
            .map_err(|_| Error::Internal)?;
    }
    pause.release.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    assert!(
        outcome.is_ok(),
        "postcode refresh must succeed with concurrent correction: {outcome:?}"
    );
    let preserved = geo.lookup_postcode(&check_db, "MY", "50499").await?;
    assert!(
        preserved.iter().any(|p| p.place_name == "Concurrent Hills"),
        "concurrent operator correction must survive postcode refresh"
    );

    println!("  stage: paused-postcodes-country-deleted");
    check_db
        .get()
        .await?
        .execute(
            "INSERT INTO geonames_countries(iso,iso3,iso_numeric,country,continent) \
             VALUES('QQ','QQQ','999','Temp Country','AS') ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    check_db.release();
    fixture
        .lock()
        .unwrap()
        .files
        .insert("QQ.zip".into(), zip("QQ.txt", b"QQ\t10000\tTemp Place\n"));
    let pause = Pause::default();
    fixture.lock().unwrap().pause = Some(pause.clone());
    let imp = importer.clone();
    let scope = admin.clone();
    let opts = force_my.clone();
    let mut import_db = pool.open();
    let mut task = tokio::spawn(async move {
        imp.import_as(
            &mut import_db,
            &scope,
            Target::Postcodes("QQ".into()),
            &opts,
        )
        .await
    });
    wait_for_pause(&pause, &mut task).await?;
    {
        let other = pool.open();
        other
            .get()
            .await?
            .execute("DELETE FROM geonames_countries WHERE iso='QQ'", &[])
            .await?;
    }
    pause.release.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Internal)?;
    assert!(
        matches!(
            outcome,
            Err(ImportError::Import(
                Target::Postcodes(ref iso),
                ImportFailure::CountryNotFound(ref missing)
            )) if iso == "QQ" && missing == "QQ"
        ),
        "country deleted during pause must fail cleanly in final tx: {outcome:?}"
    );

    println!("  stage: postcode-tail-failure-rollback");
    let before = postcode_snapshot(&check_db).await?;
    check_db.release();
    let cache_paths = ["MY.zip", "MY.zip.etag", "MY.txt"].map(|file| only_my.cache_dir.join(file));
    let before_cache = cache_paths
        .each_ref()
        .map(|path| std::fs::read(path).unwrap());
    let padding = "x".repeat(32 * 1024);
    let mut spillover = String::new();
    for n in 0..520 {
        spillover.push_str(&format!(
            "MY\t{n:05}\tNew Place\t\t\t\t\t\t\t\t\t\t{padding}\n"
        ));
    }
    spillover.push_str(&"x".repeat(128 * 1024));
    fixture
        .lock()
        .unwrap()
        .files
        .insert("MY.zip".into(), zip("MY.txt", spillover.as_bytes()));
    let mut import_db = pool.open();
    let outcome = importer
        .import_as(
            &mut import_db,
            admin,
            Target::Postcodes("MY".into()),
            &force_my,
        )
        .await;
    assert!(
        matches!(
            outcome,
            Err(ImportError::Import(
                Target::Postcodes(_),
                ImportFailure::Read(_)
            ))
        ),
        "an oversized line in the streamed tail must fail the import: {outcome:?}"
    );
    assert_eq!(postcode_snapshot(&check_db).await?, before);
    check_db.release();
    assert_eq!(
        cache_paths
            .each_ref()
            .map(|path| std::fs::read(path).unwrap()),
        before_cache
    );

    println!("  stage: paused-postcodes-revoked-permission");
    let log_before = fixture::decision_count(&check_db, false).await?;
    check_db.release();
    fixture.lock().unwrap().files.insert(
        "MY.zip".into(),
        zip("MY.txt", b"MY\t50999\tRevoked Place\n"),
    );
    let pause = Pause::default();
    fixture.lock().unwrap().pause = Some(pause.clone());
    let imp = importer.clone();
    let scope = admin.clone();
    let opts = force_my.clone();
    let mut import_db = pool.open();
    let mut task = tokio::spawn(async move {
        imp.import_as(
            &mut import_db,
            &scope,
            Target::Postcodes("MY".into()),
            &opts,
        )
        .await
    });
    wait_for_pause(&pause, &mut task).await?;
    {
        let other = pool.open();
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
        "revoking permission during postcode pause must refuse before commit: {outcome:?}"
    );
    assert_eq!(
        fixture::decision_count(&check_db, false).await?,
        log_before + 1
    );
    assert_eq!(
        cache_paths
            .each_ref()
            .map(|path| std::fs::read(path).unwrap()),
        before_cache
    );
    assert!(geo
        .lookup_postcode(&check_db, "MY", "50999")
        .await?
        .is_empty());
    assert!(geo
        .lookup_postcode(&check_db, "MY", "50499")
        .await?
        .iter()
        .any(|p| p.place_name == "Concurrent Hills"));
    check_db
        .get()
        .await?
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=4 AND capability=$1",
            &[&UPDATE],
        )
        .await?;
    println!("  all 1-slot pool postcode slow-work proofs passed");
    Ok(())
}

async fn postcode_snapshot(db: &Db) -> Result<serde_json::Value> {
    let row = db.get().await?.query_one(
        "SELECT jsonb_build_object(
            'rows', (SELECT jsonb_agg(to_jsonb(p) ORDER BY id) FROM geonames_postcodes p WHERE country_iso='MY'),
            'corrections', (SELECT jsonb_agg(to_jsonb(o) ORDER BY id) FROM geonames_postcode_overrides o WHERE country_iso='MY')
        )",
        &[],
    ).await?;
    Ok(row.get(0))
}
