//! Manual unit-of-work walkthrough (ADR 38) on any reachable PostgreSQL
//! database; no test harness. It leaves nothing behind: what it writes goes to
//! temporary tables.
use bilibi_database::{Db, Error, Result};
use bilibi_database_pool::{pool, pool_with, Pool, PoolLimits};
use std::future::{poll_fn, Future};
use std::process::Command;
use std::task::Poll;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(1);

fn limits(size: usize, independent: usize) -> PoolLimits {
    PoolLimits {
        size,
        wait: WAIT,
        independent,
    }
}

/// The server process behind the unit's connection.
async fn pid(db: &Db) -> Result<i32> {
    Ok(db
        .get()
        .await?
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0))
}

/// Holds a connection of its own unit in a task of its own until told to stop.
async fn holder(
    pool: &Pool,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let (held, holding) = tokio::sync::oneshot::channel();
    let pool = pool.clone();
    let task = tokio::spawn(async move {
        let db = pool.open();
        let taken = db.get().await.is_ok();
        let _ = held.send(taken);
        let _ = stopped.await;
    });
    assert!(
        holding.await.unwrap_or(false),
        "the holder took a connection"
    );
    (stop, task)
}

/// One unit: one connection, reused, released and discarded on purpose.
async fn one_connection(url: &str) -> Result<()> {
    let pool = pool_with(url, limits(4, 1))?;
    let mut db = pool.open();
    assert!(!db.holds(), "a new unit holds nothing");
    let first = pid(&db).await?;
    assert_eq!(pid(&db).await?, first);
    let tx = db.get_mut().await?.transaction().await?;
    let inside: i32 = tx.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
    tx.rollback().await?;
    assert_eq!(inside, first);
    // Futures sharing the unit share its one connection.
    let (a, b) = tokio::join!(pid(&db), pid(&db));
    assert_eq!((a?, b?), (first, first));
    println!("PASS one unit, one connection: reads, a transaction and joined reads all ran on backend {first}");

    let busy = pool.status().size - pool.status().available;
    db.release();
    assert!(!db.holds());
    assert_eq!(pool.status().size - pool.status().available, busy - 1);
    let again = pid(&db).await?;
    println!("PASS release: the connection went back to the pool; the next use took one again (backend {again})");

    db.discard();
    let fresh = pid(&db).await?;
    assert_ne!(
        fresh, again,
        "a discarded connection is closed, never reused"
    );
    db.mark_session_state();
    db.release();
    let marked = pid(&db).await?;
    assert_ne!(
        marked, fresh,
        "a connection with session state is closed when released"
    );
    db.mark_session_state();
    drop(db);
    let next = pool.open();
    assert_ne!(
        pid(&next).await?,
        marked,
        "a dropped unit with session state closed its connection"
    );
    drop(next);
    println!("PASS discard and session state: those connections are closed instead of returned");

    let mut db = pool.open();
    let before = pid(&db).await?;
    let survived = db
        .isolated(async |db: &mut Db| {
            let _ = db.get().await;
            panic!("an owner's panic");
        })
        .await;
    assert!(survived.is_none());
    assert_ne!(
        pid(&db).await?,
        before,
        "the panicking work's connection was closed"
    );
    let fine = db.isolated(async |db: &mut Db| pid(db).await).await;
    assert!(matches!(fine, Some(Ok(_))));
    println!(
        "PASS isolated: a panic in owner work is caught on the unit and its connection closed"
    );
    Ok(())
}

/// The backstop: what a task gets when it asks for a second connection.
async fn backstop(url: &str) -> Result<()> {
    let pool = pool_with(url, limits(4, 2))?;
    let db = pool.open();
    pid(&db).await?;
    for _ in 0..3 {
        let second = pool.open();
        let started = Instant::now();
        let error = match second.get().await {
            Ok(_) => return Err(Error::Internal),
            Err(error) => error.to_string(),
        };
        assert!(
            started.elapsed() < WAIT / 2,
            "the refusal waited for the pool"
        );
        assert_eq!(error.matches(concat!(file!(), ":")).count(), 2, "{error}");
        assert!(error.contains("ADR 38"), "{error}");
    }
    println!("PASS second unit: refused at once in the same task, naming both call sites");

    // Another task is another unit of work.
    let other = tokio::spawn({
        let pool = pool.clone();
        async move { pid(&pool.open()).await.is_ok() }
    });
    assert!(other.await.map_err(|_| Error::Internal)?);
    println!("PASS another task: served while this one holds its connection");

    // Pool first, then the independent connection, never the other way.
    let independent = pool.independent();
    let evidence = independent.open("the walkthrough's audited write");
    pid(&evidence).await?;
    let again = independent.open("a second independent write");
    let error = match again.get().await {
        Ok(_) => return Err(Error::Internal),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("independent"), "{error}");
    drop(again);
    drop(db);
    let late = pool.open();
    let error = match late.get().await {
        Ok(_) => return Err(Error::Internal),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("independent connection"), "{error}");
    drop(late);
    drop(evidence);
    pid(&pool.open()).await?;
    println!("PASS independent: one at a time, after the unit's own, never before it");

    // Background work runs on a fresh unit in its own task.
    let (answer, answered) = tokio::sync::oneshot::channel();
    let db = pool.open();
    pid(&db).await?;
    pool.background()
        .spawn("the walkthrough's background read", move |db| async move {
            let _ = answer.send(pid(&db).await.is_ok());
        });
    assert!(answered.await.unwrap_or(false));
    println!("PASS background: started from a unit holding a connection, served on its own");
    Ok(())
}

async fn notifications(url: &str) -> Result<()> {
    const CHANNEL: &str = "bilibi_unit_work_walkthrough";
    let pool = pool_with(url, limits(1, 1))?;
    let mut unit = pool.open();
    let client = unit.get_mut().await?;
    let notifications = pool.notifications();
    let mut listener = notifications.subscribe(CHANNEL).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.next())
            .await
            .is_err()
    );
    let payload = std::process::id().to_string();
    let pending = client.transaction().await?;
    pending
        .query_one("SELECT pg_notify($1,$2)", &[&CHANNEL, &payload])
        .await?;
    let hear = async |listener: &mut bilibi_database::Subscription| {
        while let Some(notice) = listener.next().await {
            if matches!(notice, bilibi_database::Notice::Payload(value) if value == payload) {
                return true;
            }
        }
        false
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(100), hear(&mut listener))
            .await
            .is_err()
    );
    pending.commit().await?;
    assert!(tokio::time::timeout(WAIT, hear(&mut listener))
        .await
        .map_err(|_| Error::Internal)?);
    let listener_pid: i32 = client.query_one(
        "SELECT pid FROM pg_stat_activity WHERE datname=current_database() AND query=$1 AND pid<>pg_backend_pid()",
        &[&format!("LISTEN \"{CHANNEL}\"")],
    ).await?.get(0);
    assert!(client
        .query_one("SELECT pg_terminate_backend($1)", &[&listener_pid])
        .await?
        .get::<_, bool>(0));
    assert!(matches!(
        tokio::time::timeout(WAIT, listener.next()).await,
        Ok(Some(bilibi_database::Notice::Refresh))
    ));
    client.batch_execute("CREATE TEMP TABLE notification_gap(value integer); INSERT INTO notification_gap VALUES (1)").await?;
    let active: i64 = client.query_one(
        "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND query=$1 AND pid<>pg_backend_pid()",
        &[&format!("LISTEN \"{CHANNEL}\"")],
    ).await?.get(0);
    assert_eq!(
        active, 0,
        "the write must commit during the listener outage"
    );
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(8), listener.next()).await,
        Ok(Some(bilibi_database::Notice::Refresh))
    ));
    let count: i64 = client
        .query_one("SELECT count(*) FROM notification_gap", &[])
        .await?
        .get(0);
    assert_eq!(count, 1);
    client
        .query_one("SELECT pg_notify($1,$2)", &[&CHANNEL, &payload])
        .await?;
    assert!(tokio::time::timeout(WAIT, hear(&mut listener))
        .await
        .map_err(|_| Error::Internal)?);
    println!(
        "PASS notifications: reconnect refreshes a commit missed after the disconnect refresh"
    );
    println!("PASS notifications: the dedicated listener works with the pool full and hears the write at commit");
    Ok(())
}

/// What the connection has prepared from `like`, by PostgreSQL's own count.
async fn prepared(db: &Db, like: &str) -> Result<i64> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM pg_prepared_statements WHERE statement LIKE $1",
            &[&like],
        )
        .await?
        .get(0))
}

/// The driver keeps what a connection prepared (`tokio-postgres/README.md`).
async fn statements(url: &str) -> Result<()> {
    const SAME: &str = "SELECT 'kept', $1::int";
    let pool = pool_with(url, limits(2, 1))?;
    let mut db = pool.open();
    for value in 0..3 {
        db.get().await?.query_one(SAME, &[&value]).await?;
    }
    let tx = db.get_mut().await?.transaction().await?;
    let value: i32 = tx.query_one(SAME, &[&7]).await?.get(1);
    assert_eq!(value, 7);
    assert!(tx.query_one("SELECT 1/0", &[]).await.is_err());
    tx.rollback().await?;
    let backend = pid(&db).await?;
    drop(db);
    let mut db = pool.open();
    assert_eq!(
        pid(&db).await?,
        backend,
        "the connection used last is taken next"
    );
    db.get().await?.query_one(SAME, &[&1]).await?;
    assert_eq!(prepared(&db, "SELECT 'kept'%").await?, 1);
    println!("PASS statements: one text is prepared once, across reads, a failed transaction and two units");

    for number in 0..600 {
        let text = format!("SELECT 'one of many', {number}");
        db.get().await?.query_one(&text, &[]).await?;
        db.get().await?.query_one(SAME, &[&1]).await?;
    }
    let many = prepared(&db, "SELECT 'one of many'%").await?;
    assert!((400..=512).contains(&many), "{many} are kept");
    assert_eq!(prepared(&db, "SELECT 'kept'%").await?, 1);
    println!("PASS statements: 600 different texts leave {many}, and one in use throughout stays");

    let client = db.get_mut().await?;
    client
        .batch_execute("CREATE TEMP TABLE changing(first integer)")
        .await?;
    let read = "SELECT * FROM changing";
    client.query(read, &[]).await?;
    client
        .batch_execute(
            "ALTER TABLE changing ADD COLUMN second integer; INSERT INTO changing VALUES (1, 2)",
        )
        .await?;
    let refused = client.query(read, &[]).await.err();
    assert_eq!(
        refused.as_ref().and_then(|error| error.code()),
        Some(&tokio_postgres::error::SqlState::FEATURE_NOT_SUPPORTED)
    );
    let second: i32 = client.query_one(read, &[]).await?.get("second");
    assert_eq!(second, 2);
    println!(
        "PASS statements: after a table changes shape one read is refused and the next sees it"
    );
    db.discard();
    Ok(())
}

/// The limits a child process reads from its environment, as it prints them.
fn limits_of(url: &str, vars: &[(&str, &str)]) -> Result<Option<String>> {
    let mut child = Command::new(std::env::current_exe().map_err(|_| Error::Internal)?);
    child
        .arg("limits")
        .env("DATABASE_URL", url)
        .env_remove(PoolLimits::SIZE_ENV)
        .env_remove(PoolLimits::WAIT_ENV)
        .env_remove(PoolLimits::INDEPENDENT_ENV);
    for (name, value) in vars {
        child.env(name, value);
    }
    let output = child.output().map_err(|_| Error::Internal)?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
}

#[tokio::main]
async fn main() -> Result<()> {
    let url = std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?;
    if std::env::args().nth(1).as_deref() == Some("limits") {
        let limits = PoolLimits::from_env()?;
        let pool = pool(&url)?;
        println!(
            "size={} wait={} independent={}",
            pool.status().max_size,
            pool.timeouts().wait.map_or(0, |wait| wait.as_secs()),
            limits.independent
        );
        return Ok(());
    }

    // An empty pool refuses the next unit after its wait.
    let pool = pool_with(&url, limits(2, 1))?;
    let (stop_a, held_a) = holder(&pool).await;
    let (stop_b, held_b) = holder(&pool).await;
    // Both slots are busy. Poll a checkout until it queues, then prove that
    // another unit in the same task cannot join the queue. Leaving this scope
    // cancels the pending checkout and must let the next unit try.
    {
        let first = pool.open();
        let second = pool.open();
        let independent = pool.independent().open("proof of checkout order");
        let mut waiting = std::pin::pin!(first.get());
        let mut other = std::pin::pin!(second.get());
        let mut evidence = std::pin::pin!(independent.get());
        poll_fn(|cx| {
            assert!(waiting.as_mut().poll(cx).is_pending());
            assert!(matches!(
                other.as_mut().poll(cx),
                Poll::Ready(Err(error)) if error.to_string().contains("ADR 38")
            ));
            assert!(matches!(
                evidence.as_mut().poll(cx),
                Poll::Ready(Err(error)) if error.to_string().contains("still waiting")
            ));
            Poll::Ready(())
        })
        .await;
    }
    println!("PASS pending checkout: a second unit is refused before the pool serves the first");
    let started = Instant::now();
    let refused = pid(&pool.open()).await;
    let waited = started.elapsed();
    assert!(matches!(&refused, Err(error) if error.is_pool_exhausted()));
    assert!(waited >= WAIT && waited < WAIT * 3);
    println!("PASS empty pool: the third unit is refused after {waited:.1?}, not left waiting");
    let waiter = tokio::spawn({
        let pool = pool.clone();
        async move { pid(&pool.open()).await.is_ok() }
    });
    tokio::time::sleep(WAIT / 4).await;
    let _ = stop_a.send(());
    held_a.await.map_err(|_| Error::Internal)?;
    assert!(waiter.await.map_err(|_| Error::Internal)?);
    println!("PASS a unit that waits less than the limit is served by a returned connection");
    let _ = stop_b.send(());
    held_b.await.map_err(|_| Error::Internal)?;

    // The shape that used to lock a process for good: more callers than
    // connections, each holding one and asking for a second.
    let started = Instant::now();
    let occupied = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut callers = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let (pool, occupied) = (pool.clone(), occupied.clone());
        callers.spawn(async move {
            let db = pool.open();
            pid(&db).await?;
            occupied.wait().await;
            let started = Instant::now();
            let nested = pool.open();
            let asked = nested.get().await.map(|_| ());
            let elapsed = started.elapsed();
            occupied.wait().await;
            assert!(elapsed < WAIT / 2, "the nested ask waited");
            assert!(asked.is_err(), "a second unit in the task was served");
            pid(&db).await?;
            Ok::<_, Error>(())
        });
    }
    tokio::time::timeout(WAIT * 10, async {
        while let Some(caller) = callers.join_next().await {
            caller.map_err(|_| Error::Internal)??;
        }
        Ok::<_, Error>(())
    })
    .await
    .map_err(|_| Error::Internal)??;
    println!(
        "PASS nested asks: 6 callers on 2 connections all refused a second unit in {:.1?}",
        started.elapsed()
    );
    pid(&pool.open()).await?;
    println!("PASS the pool serves again afterwards");

    one_connection(&url).await?;
    backstop(&url).await?;
    notifications(&url).await?;
    statements(&url).await?;

    for bad in [limits(0, 1), limits(1, 0)] {
        assert!(matches!(pool_with(&url, bad), Err(Error::Invalid)));
    }
    assert_eq!(
        limits_of(&url, &[])?.as_deref(),
        Some("size=16 wait=5 independent=4")
    );
    assert_eq!(
        limits_of(
            &url,
            &[
                (PoolLimits::SIZE_ENV, "3"),
                (PoolLimits::WAIT_ENV, "2"),
                (PoolLimits::INDEPENDENT_ENV, "2"),
            ]
        )?
        .as_deref(),
        Some("size=3 wait=2 independent=2")
    );
    assert_eq!(
        limits_of(&url, &[(PoolLimits::SIZE_ENV, "")])?.as_deref(),
        Some("size=16 wait=5 independent=4")
    );
    for (name, value) in [
        (PoolLimits::SIZE_ENV, "0"),
        (PoolLimits::SIZE_ENV, "1001"),
        (PoolLimits::SIZE_ENV, "many"),
        (PoolLimits::WAIT_ENV, "0"),
        (PoolLimits::WAIT_ENV, "301"),
        (PoolLimits::INDEPENDENT_ENV, "0"),
        (PoolLimits::INDEPENDENT_ENV, "101"),
    ] {
        assert_eq!(limits_of(&url, &[(name, value)])?, None);
    }
    println!("PASS environment: defaults 16, 5 s and 4; set values are used; values outside the range refuse the start");
    Ok(())
}
