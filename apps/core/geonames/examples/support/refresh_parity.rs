//! Test both GeoNames doors against a disposable cache of upstream sample files.
use super::{
    AgentError, Db, Doors, Error, LiveInput, LiveRequest, LiveState, PlannedOperation, Result,
    Scope, UPDATE,
};
use serde_json::json;
use std::{io::Write, time::Duration};

struct Case {
    page: &'static str,
    event: &'static str,
    key: &'static str,
    target: &'static str,
    ready: &'static str,
    reset: &'static str,
    query: &'static str,
}

const CASES: &[Case] = &[
    Case {
        page: "countries",
        event: "update-countries",
        key: "core.geonames.countries.refresh",
        target: "countries",
        ready: "Countries updated from",
        reset: "UPDATE geonames_countries SET capital='Old capital' WHERE iso='JP'",
        query: "SELECT capital FROM geonames_countries WHERE iso='JP' AND capital='Tokyo'",
    },
    Case {
        page: "admin1",
        event: "update-admin1",
        key: "core.geonames.admin1.refresh",
        target: "admin1",
        ready: "First-level divisions updated from",
        reset: "UPDATE geonames_admin1 SET alt_name='Old division' WHERE code='JP.40'",
        query: "SELECT alt_name FROM geonames_admin1 WHERE code='JP.40' AND alt_name='Tokyo'",
    },
    Case {
        page: "postcodes",
        event: "import-postcodes",
        key: "core.geonames.postcodes.refresh",
        target: "postcodes JP",
        ready: "Postcodes imported for Japan",
        reset: "DELETE FROM geonames_postcodes WHERE country_iso='JP'",
        query: "SELECT place_name FROM geonames_postcodes WHERE country_iso='JP' AND postcode='1000001' AND place_name='Chiyoda'",
    },
    Case {
        page: "postcodes",
        event: "update-postcodes",
        key: "core.geonames.postcodes.refresh",
        target: "postcodes JP",
        ready: "Postcodes updated for Japan",
        reset: "UPDATE geonames_postcodes SET place_name='Old place' WHERE country_iso='JP' AND postcode='1000001'",
        query: "SELECT place_name FROM geonames_postcodes WHERE country_iso='JP' AND postcode='1000001' AND place_name='Chiyoda'",
    },
];

fn fixture_cache() -> Result<()> {
    let cache = std::path::PathBuf::from(std::env::var("GEONAMES_CACHE_DIR")?);
    std::fs::write(
        cache.join("countryInfo.txt"),
        include_bytes!("../../sample/countryInfo.txt"),
    )?;
    std::fs::write(
        cache.join("admin1CodesASCII.txt"),
        include_bytes!("../../sample/admin1CodesASCII.txt"),
    )?;
    let file = std::fs::File::create(cache.join("JP.zip"))?;
    let mut zip = zip::ZipWriter::new(file);
    zip.start_file("JP.txt", zip::write::SimpleFileOptions::default())?;
    zip.write_all(
        b"JP	1000001	Chiyoda	Tokyo	40					35.68	139.76	4
",
    )?;
    zip.finish()?;
    Ok(())
}

async fn imported(db: &Db, case: &Case) -> Result<Option<String>> {
    Ok(db
        .get()
        .await?
        .query_opt(case.query, &[])
        .await?
        .map(|row| row.get(0)))
}

async fn mutation_count(db: &Db, doors: &Doors<'_>) -> Result<i64> {
    Ok(db.get().await?.query_one(
        "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type LIKE 'geonames%'",
        &[&doors.browser.tenant()],
    ).await?.get(0))
}

async fn owner_decisions(db: &Db, doors: &Doors<'_>) -> Result<Vec<(bool, String)>> {
    let rows = db
        .get()
        .await?
        .query(
            "SELECT allowed, reason FROM authz_decision_log
         WHERE tenant_id=$1 AND user_id=$2 AND capability=$3
         ORDER BY id DESC LIMIT 2",
            &[&doors.browser.tenant(), &doors.browser.user(), &UPDATE],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

pub(super) async fn pick(
    db: &mut Db,
    doors: &Doors<'_>,
    iso: &str,
) -> Result<Box<dyn LiveState<Scope, Error>>> {
    let mut page = doors.mount(db, "postcodes").await?;
    page.update(LiveRequest {
        db,
        scope: doors.browser,
        credential: doors.credential,
        input: LiveInput::Refresh,
    })
    .await?;
    doors
        .browser_event(db, &mut *page, &json!({"type":"open-country-picker"}))
        .await?;
    doors
        .browser_event(
            db,
            &mut *page,
            &json!({"type":"pick-countries", (format!("country[{iso}]")): "true"}),
        )
        .await?;
    Ok(page)
}

pub(super) async fn run(db: &mut Db, doors: &Doors<'_>) -> Result<Vec<PlannedOperation>> {
    fixture_cache()?;
    let original_history = mutation_count(db, doors).await?;
    let mut refused = Vec::new();
    for case in CASES {
        let input = if case.page == "postcodes" {
            json!({"country_isos": ["JP"]})
        } else {
            json!({})
        };
        db.get().await?.execute(case.reset, &[]).await?;
        let review = doors.propose(db, case.key, input.clone()).await?;
        assert_eq!(imported(db, case).await?, None, "preview ran the import");

        let mut page = if case.event == "import-postcodes" {
            pick(db, doors, "JP").await?
        } else {
            doors.mount(db, case.page).await?
        };
        page.update(LiveRequest {
            db,
            scope: doors.browser,
            credential: doors.credential,
            input: LiveInput::Refresh,
        })
        .await?;
        let mut subscriptions = page.subscriptions();
        let subscription = subscriptions
            .first_mut()
            .ok_or("missing GeoNames progress subscription")?;
        let event = json!({"type": case.event});
        doors.browser_event(db, &mut *page, &event).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                subscription.receiver.recv().await?;
                let html = page
                    .update(LiveRequest {
                        db,
                        scope: doors.browser,
                        credential: doors.credential,
                        input: LiveInput::Refresh,
                    })
                    .await?
                    .html;
                if html.contains(case.ready) && imported(db, case).await?.is_some() {
                    return Ok::<_, Box<dyn std::error::Error>>(());
                }
            }
        })
        .await
        .map_err(|_| format!("{} did not report a completed browser update", case.event))??;
        let browser_result = imported(db, case).await?;
        let browser_decisions = owner_decisions(db, doors).await?;
        assert_eq!(browser_decisions.len(), 2);
        assert!(browser_decisions.iter().all(|(allowed, _)| *allowed));
        assert_eq!(mutation_count(db, doors).await?, original_history);

        db.get().await?.execute(case.reset, &[]).await?;
        let receipt = doors.commit(db, review).await?;
        assert_eq!(
            receipt,
            json!({"status": "started", "targets": [case.target]})
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while imported(db, case).await? != browser_result {
                db.release();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        })
        .await
        .map_err(|_| format!("{} did not finish the AI Connect update", case.key))??;
        assert_eq!(owner_decisions(db, doors).await?, browser_decisions);
        assert_eq!(
            mutation_count(db, doors).await?,
            original_history,
            "global reference imports stay outside tenant mutation history"
        );
        refused.push(doors.propose(db, case.key, input).await?);
    }
    Ok(refused)
}

pub(super) async fn refused(
    db: &mut Db,
    doors: &Doors<'_>,
    reviews: Vec<PlannedOperation>,
    mut picker: Box<dyn LiveState<Scope, Error>>,
) -> Result<()> {
    db.get()
        .await?
        .execute(
            "UPDATE geonames_countries SET capital='Denied capital' WHERE iso='JP'",
            &[],
        )
        .await?;
    for (case, review) in CASES.iter().zip(reviews) {
        assert!(matches!(
            doors.pages.permit(super::PAGES_SERVICE, case.event),
            bilibi_database::page_write::Permit::Contracts(keys) if keys == [case.key]
        ));
        assert!(matches!(
            doors.commit(db, review).await,
            Err(AgentError::PlanRejected(_))
        ));
        let event = json!({"type": case.event});
        let html = if case.event == "import-postcodes" {
            doors.browser_event(db, &mut *picker, &event).await?
        } else {
            doors.browser(db, case.page, &[event]).await?
        };
        assert!(html.contains("do not have permission"), "{}", case.event);
    }
    let capital: String = db
        .get()
        .await?
        .query_one("SELECT capital FROM geonames_countries WHERE iso='JP'", &[])
        .await?
        .get(0);
    assert_eq!(
        capital, "Denied capital",
        "a refused GeoNames update still imported countries"
    );
    println!("PASS: each GeoNames update uses the same result and history through browser and AI Connect, and refuses revoked permission");
    Ok(())
}
