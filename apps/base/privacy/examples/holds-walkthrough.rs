//! Manual running-service walkthrough of legal holds (ADR 05). Explicit
//! disposable DB only; prints real outcomes and durable state for inspection.
//! No assertions or test harness. Run once, then again with `report` from a
//! fresh process. It also races two placements of one hold and places a hold
//! while an erasure's hold guard is open.
use bilibi_database::Db;
use bilibi_module_registry::Services;
use bilibi_party_ids::PersonId;
use bilibi_privacy::{HoldTarget, Privacy, SERVICE};
use bilibi_tenancy::Authentication;
use bilibi_tenancy::Scope;
use std::sync::Arc;
use tokio_postgres::Client;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn show<T: std::fmt::Debug, E: std::fmt::Display>(label: &str, result: std::result::Result<T, E>) {
    match result {
        Ok(value) => println!("{label}: ok {value:?}"),
        Err(error) => println!("{label}: refused — {error}"),
    }
}
/// Places a hold on its own connection, so two can run at once.
async fn place(
    privacy: &Privacy,
    db: &mut Db,
    scope: &Scope,
    target: HoldTarget,
    reason: &str,
) -> String {
    let client = match db.get_mut().await {
        Ok(client) => client,
        Err(error) => return format!("no connection — {error}"),
    };
    match privacy.place_hold(client, scope, target, reason).await {
        Ok(hold) => format!("placed hold {}", hold.id),
        Err(error) => format!("refused — {error}"),
    }
}
/// Raw SQL from "another client": the database guards must hold without the facade.
async fn raw(client: &Client, label: &str, sql: &str) {
    match client.batch_execute(sql).await {
        Ok(()) => println!("{label}: ok (changed)"),
        Err(error) => println!(
            "{label}: refused by database — {}",
            error.as_db_error().map_or("unavailable", |d| d.message())
        ),
    }
}
async fn report(client: &Client) -> Result<()> {
    for row in client
        .query(
            "SELECT id,tenant_id,person_id,record_kind,record_id,reason,placed_by,released_at IS NOT NULL,released_by,release_reason \
             FROM base_privacy_holds ORDER BY id",
            &[],
        )
        .await?
    {
        println!(
            "hold {} tenant={} person={:?} record={:?}:{:?} reason={:?} placed_by={} released={} released_by={:?} release_reason={:?}",
            row.get::<_, i64>(0), row.get::<_, i64>(1), row.get::<_, Option<i64>>(2), row.get::<_, Option<String>>(3),
            row.get::<_, Option<i64>>(4), row.get::<_, String>(5), row.get::<_, i64>(6), row.get::<_, bool>(7),
            row.get::<_, Option<i64>>(8), row.get::<_, Option<String>>(9)
        );
    }
    for row in client
        .query(
            "SELECT hold_id,event,reason,actor_id,recorded_at IS NOT NULL FROM base_privacy_hold_events ORDER BY id",
            &[],
        )
        .await?
    {
        println!(
            "event hold={} {:<8} reason={:?} actor={} stamped={}",
            row.get::<_, i64>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, i64>(3),
            row.get::<_, bool>(4)
        );
    }
    for row in client
        .query(
            "SELECT auditable_id,event,actor_type||':'||actor_id FROM base_audit_mutations WHERE auditable_type='base/privacy.hold' ORDER BY id",
            &[],
        )
        .await?
    {
        println!(
            "audit mutation hold={} {} actor={}",
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2)
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_PRIVACY_DEMO").as_deref() != Ok("yes") {
        return Err("explicit disposable DB opt-in required".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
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
    services.provide("bootstrap.composition", Arc::new(bilibi_web::composition()))?;
    services.install(&modules)?;
    let privacy = services.get::<Privacy>(SERVICE)?;
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    if std::env::args().nth(1).as_deref() == Some("report") {
        println!("== separate-process report: holds, events and audit");
        return report(&client).await;
    }
    // The tenant 2 manager may read and manage holds, so isolation shows as an
    // empty list and a missing hold rather than a refusal.
    client
        .batch_execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,5,'privacy.hold.view'),(2,5,'privacy.hold.manage') ON CONFLICT DO NOTHING",
        )
        .await?;
    let admin = authentication
        .authenticate(&**client, 1, 4, "walkthrough".into())
        .await?;
    let viewer = authentication
        .authenticate(&**client, 1, 2, "walkthrough".into())
        .await?;
    let other = authentication
        .authenticate(&**client, 2, 5, "walkthrough".into())
        .await?;
    let person = PersonId::new(1).map_err(|_| "invalid person")?;

    println!("== mounted stores");
    println!("stores: {:?}", privacy.stores().collect::<Vec<_>>());

    println!("== place: person hold, record hold, duplicate, bad reason, no capability");
    let on_person = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Person { person },
            "Litigation case 12",
        )
        .await?;
    println!("placed {on_person:?}");
    let on_record = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "person".into(),
                id: 2,
            },
            "Regulator inquiry",
        )
        .await?;
    println!("placed {on_record:?}");
    let pool_size = pool.status().max_size;
    pool.resize(1);
    let (holds, mut guard) = bilibi_personal_data::RecordHolds::acquire(&mut client, 1).await?;
    let tx = guard.client().transaction().await?;
    assert_eq!(
        holds.records(&tx, "person", &[2]).await?.get(&2),
        Some(&on_record.id)
    );
    tx.commit().await?;
    let held = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='advisory' AND mode='ShareLock')";
    assert!(guard.client().query_one(held, &[]).await?.get::<_, bool>(0));
    guard.release().await?;
    assert!(!client.query_one(held, &[]).await?.get::<_, bool>(0));
    pool.resize(pool_size);
    println!("PASS a one-slot pool serves hold reads and keeps the guard through commit");
    show(
        "second hold on the same person",
        privacy
            .place_hold(&mut client, &admin, HoldTarget::Person { person }, "again")
            .await,
    );
    show(
        "empty reason",
        privacy
            .place_hold(
                &mut client,
                &admin,
                HoldTarget::Record {
                    kind: "person".into(),
                    id: 3,
                },
                "   ",
            )
            .await,
    );
    show(
        "viewer places a hold",
        privacy
            .place_hold(
                &mut client,
                &viewer,
                HoldTarget::Record {
                    kind: "person".into(),
                    id: 3,
                },
                "no capability",
            )
            .await,
    );

    show(
        "record that does not exist",
        privacy
            .place_hold(
                &mut client,
                &admin,
                HoldTarget::Record {
                    kind: "person".into(),
                    id: 999_999,
                },
                "Regulator inquiry 7",
            )
            .await,
    );

    println!("== a hold manager who may not see the record, and a merged record");
    client
        .batch_execute(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,2,'privacy.hold.manage') ON CONFLICT DO NOTHING; \
             DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=2 AND capability='admin.person.view'",
        )
        .await?;
    let unseen = privacy
        .place_hold(
            &mut client,
            &viewer,
            HoldTarget::Record {
                kind: "person".into(),
                id: 3,
            },
            "Regulator inquiry 8",
        )
        .await;
    assert!(matches!(unseen, Err(bilibi_database::Error::NotFound)));
    client
        .batch_execute(
            "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id=2 AND capability='privacy.hold.manage'; \
             INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) VALUES(1,'person','777777','1') ON CONFLICT DO NOTHING",
        )
        .await?;
    println!("PASS a hold manager who may not view an existing person is refused with NotFound");
    let merged = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "person".into(),
                id: 777_777,
            },
            "Regulator inquiry 9",
        )
        .await?;
    assert_eq!(
        merged.target,
        HoldTarget::Record {
            kind: "person".into(),
            id: 1,
        }
    );
    println!("PASS a hold on a merged-away person is stored on its survivor");
    let company: i64 = client
        .query_one(
            "UPDATE companies SET deleted_at=now() WHERE tenant_id=1 AND id=(SELECT min(id) FROM companies WHERE tenant_id=1 AND deleted_at IS NULL) RETURNING id",
            &[],
        )
        .await?
        .get(0);
    let deleted = privacy
        .place_hold(
            &mut client,
            &admin,
            HoldTarget::Record {
                kind: "company".into(),
                id: company,
            },
            "Regulator inquiry 10",
        )
        .await?;
    assert_eq!(
        deleted.target,
        HoldTarget::Record {
            kind: "company".into(),
            id: company,
        }
    );
    privacy
        .release_hold(&mut client, &admin, deleted.id, "Inquiry closed")
        .await?;
    client
        .execute(
            "UPDATE companies SET deleted_at=NULL WHERE tenant_id=1 AND id=$1",
            &[&company],
        )
        .await?;
    println!("PASS a hold on a soft-deleted company is stored as given");

    println!("== two placements of the same hold at once");
    let target = HoldTarget::Record {
        kind: "person".into(),
        id: 3,
    };
    // Two people placing at once, each its own unit in its own task.
    let racer = |reason: &'static str| {
        let (privacy, admin, target) = (privacy.clone(), admin.clone(), target.clone());
        move |mut db: Db| async move { place(&privacy, &mut db, &admin, target, reason).await }
    };
    let (first, second) =
        bilibi_walkthrough_fixture::race(&pool, racer("Race A"), racer("Race B")).await?;
    println!("first: {first}; second: {second}");

    // An erasure's or sweep's hold session can be opened only by Privacy,
    // from its own sealed grant (`Holds::acquire(client, scope, &grant)`), so this
    // walkthrough holds the same shared tenant guard on its own connection
    // to stand in for one; the failures walkthrough runs real erasures and
    // sweeps against holds.
    println!("== a hold placed while an erasure holds the guard waits for it");
    let guard = db.get().await?;
    guard
        .batch_execute("BEGIN; SELECT pg_advisory_xact_lock_shared(841330, 1)")
        .await?;
    println!("erasure guard open on tenant 1");
    let started = std::time::Instant::now();
    let placing = {
        // The placement is another request: its own unit in its own task.
        let (privacy, mut db, admin) = (privacy.clone(), pool.open(), admin.clone());
        tokio::spawn(async move {
            let outcome = place(
                &privacy,
                &mut db,
                &admin,
                HoldTarget::Person {
                    person: PersonId::new(3).expect("person"),
                },
                "Placed during erasure",
            )
            .await;
            (outcome, std::time::Instant::now())
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    println!(
        "after 1.5 s the placement finished: {}",
        placing.is_finished()
    );
    guard.batch_execute("COMMIT").await?;
    let released = std::time::Instant::now();
    let (outcome, done) = placing.await?;
    println!(
        "erasure committed and released its guard; placement: {outcome}, finished {} ms after the release (waited {} ms)",
        done.saturating_duration_since(released).as_millis(),
        done.saturating_duration_since(started).as_millis()
    );

    println!("== release, release twice, list, history");
    show(
        "release person hold",
        privacy
            .release_hold(&mut client, &admin, on_person.id, "Case closed")
            .await
            .map(|h| (h.id, h.released_at.is_some())),
    );
    show(
        "release it again",
        privacy
            .release_hold(&mut client, &admin, on_person.id, "again")
            .await
            .map(|h| h.id),
    );
    let page = privacy.holds(&**client, &admin, "", 0, 2).await?;
    println!("list tenant 1, first page of 2: total {}", page.total);
    for hold in page.holds {
        println!(
            "  hold {} {:?} released={}",
            hold.id,
            hold.target,
            hold.released_at.is_some()
        );
    }
    let page = privacy.holds(&**client, &admin, "person", 2, 2).await?;
    println!(
        "list tenant 1 searching person, second page: total {}, ids {:?}",
        page.total,
        page.holds.iter().map(|h| h.id).collect::<Vec<_>>()
    );
    println!(
        "history {}: {:?}",
        on_person.id,
        privacy
            .hold_history(&**client, &admin, on_person.id)
            .await?
            .iter()
            .map(|e| (e.event.as_str(), e.reason.as_str(), e.actor))
            .collect::<Vec<_>>()
    );

    println!("== tenant isolation");
    show(
        "tenant 2 lists holds",
        privacy
            .holds(&**client, &other, "", 0, 50)
            .await
            .map(|h| h.total),
    );
    show(
        "tenant 2 releases a tenant 1 hold",
        privacy
            .release_hold(&mut client, &other, on_record.id, "not mine")
            .await
            .map(|h| h.id),
    );
    show(
        "viewer lists holds",
        privacy
            .holds(&**client, &viewer, "", 0, 50)
            .await
            .map(|h| h.total),
    );

    println!("== database guards without the facade");
    let id = on_record.id;
    raw(
        &client,
        "change a hold's reason",
        &format!("UPDATE base_privacy_holds SET reason='edited' WHERE id={id}"),
    )
    .await;
    raw(
        &client,
        "delete a hold",
        &format!("DELETE FROM base_privacy_holds WHERE id={id}"),
    )
    .await;
    raw(
        &client,
        "un-release a hold",
        &format!(
            "UPDATE base_privacy_holds SET released_at=NULL,released_by=NULL,release_reason=NULL WHERE id={}",
            on_person.id
        ),
    )
    .await;
    raw(
        &client,
        "edit a hold event",
        "UPDATE base_privacy_hold_events SET reason='edited'",
    )
    .await;
    raw(
        &client,
        "delete hold events",
        "DELETE FROM base_privacy_hold_events",
    )
    .await;
    raw(
        &client,
        "truncate hold events",
        "TRUNCATE base_privacy_hold_events",
    )
    .await;
    raw(
        &client,
        "hold with two targets",
        "INSERT INTO base_privacy_holds(tenant_id,person_id,record_kind,record_id,reason,placed_by,placed_at) VALUES(1,5,'x',1,'r',4,now())",
    )
    .await;
    Ok(())
}
