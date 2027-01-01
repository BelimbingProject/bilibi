//! A request that cannot finish names why when the operator can fix it in
//! Settings (#715), on a disposable database (`seed` first, same variables as
//! `requests-walkthrough`). One approved erasure of person 1 runs while its
//! erasure certificate cannot be printed: first with no Chromium at the
//! configured path, then with a browser that never answers (1 s start limit),
//! then with the real browser. Each failed finish must be recorded as
//! `pdf_engine_unavailable` and then `pdf_render_timed_out` on the request,
//! its audit row and its finish job, never the generic `finish_failed`; the
//! real browser must then complete it and clear the reason. Then whoever
//! approves or runs a request again needs a desk in its company: without one
//! they are told so, nothing starts, and a rejection still works; a request
//! whose approver loses the desk later finishes once they have it back, or
//! once someone with a desk runs it again. In an archived company no desk is
//! asked for: the approval goes through and the request page says it waits for
//! the company. Once the company is active again the person who started it may
//! also need a desk there; with one it finishes. In a two-step approval only
//! the final approver needs a desk. Exits non-zero when a check fails. `BILIBI_FINISH_REASONS_KEEP_FAILING=yes` stops after
//! the timeout, leaving the request failing for a look at its page.
use bilibi_authz::grants::Grants;
use bilibi_database::Db;
use bilibi_database::MutationBoundary;
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_privacy::{NewRequest, Privacy, RequestKind, RequestView, FINISH_WORKER, SERVICE};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_postgres::Client;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[expect(
    dead_code,
    reason = "the shared erasure support module serves several walkthroughs, and each uses a different part of it"
)]
#[path = "support/erasure.rs"]
mod erasure_approval;

fn ensure(ok: bool, message: &str) -> Result<()> {
    if ok {
        println!("  ok: {message}");
        Ok(())
    } else {
        Err(format!("contract violated: {message}").into())
    }
}

/// The body of `path` as the browser holding `token` is served it.
async fn page(addr: std::net::SocketAddr, token: &str, path: &str) -> Result<String> {
    let mut stream = TcpStream::connect(addr).await?;
    stream
        .write_all(
            format!(
                "GET {path} HTTP/1.1\r\nHost: localhost:35579\r\nConnection: close\r\nCookie: __Host-bilibi_session={token}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

fn now_step() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        / 30
}

/// The authenticator code for `key` (base32) at the given 30-second step.
fn code(key: &str, step: u64) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for c in key.chars().filter(|c| c.is_ascii_alphanumeric()) {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(c.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = buffer << 5 | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.push((buffer >> bits) as u8);
        }
    }
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[at] & 0x7f,
        digest[at + 1],
        digest[at + 2],
        digest[at + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
}
async fn enroll(db: &mut Db, app: &bilibi_web::App, scope: &Scope) -> Result<String> {
    let enrollment = app
        .user
        .begin_two_factor(db, scope, bilibi_walkthrough_fixture::PASSWORD)
        .await
        .map_err(|e| format!("begin two-factor: {e:?}"))?;
    app.user
        .confirm_two_factor(db, scope, &code(&enrollment.key, now_step()))
        .await
        .map_err(|e| format!("confirm two-factor: {e:?}"))?;
    Ok(enrollment.key)
}
/// The request once `done` holds for it, within 90 seconds.
async fn wait(
    privacy: &Privacy,
    client: &Client,
    scope: &Scope,
    id: i64,
    done: impl Fn(&RequestView) -> bool,
) -> Result<RequestView> {
    for _ in 0..180 {
        let request = privacy.request(client, scope, id).await?;
        if done(&request) {
            return Ok(request);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(privacy.request(client, scope, id).await?)
}
/// The finish job's failure code and the request's audit rows recording `code`.
/// The queue records the job's code after the attempt has already named it on
/// the request, so this waits for the job, within 90 seconds.
async fn recorded(client: &Client, id: i64, code: &str) -> Result<(Option<String>, i64)> {
    let mut job: Option<String> = None;
    for _ in 0..180 {
        job = client
            .query_one(
                "SELECT failure_code FROM base_queue_jobs WHERE worker_id=$1 AND (args->>'request_id')::bigint=$2 ORDER BY id DESC LIMIT 1",
                &[&FINISH_WORKER, &id],
            )
            .await?
            .get(0);
        if job.as_deref() == Some(code) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let audit: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='base/privacy.request' \
             AND auditable_id=$1::bigint::text AND new_values->>'finish_failed'=$2",
            &[&id, &code],
        )
        .await?
        .get(0);
    Ok((job, audit))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_PRIVACY_DEMO").as_deref() != Ok("yes") {
        return Err("explicit disposable DB opt-in required".into());
    }
    let root = std::env::var("BILIBI_PRIVACY_DEMO_ROOT")?;
    std::fs::create_dir_all(&root)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    if std::env::args().nth(1).as_deref() == Some("seed") {
        // The seeds open a unit of their own: this one's connection goes back first.
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }
    // Background work needs real desks (ADR 19).
    db.get().await?.batch_execute("INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human') ON CONFLICT DO NOTHING; \
        UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
        INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,6,1) ON CONFLICT DO NOTHING; \
        SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35579")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<(String, Scope)> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        Ok((login.token, scope))
    }
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let (admin_token, admin) = login(db, &app, "admin@example.test").await?;
    let (second_token, second) = login(db, &app, "ai@agent.my").await?;
    let privacy = app.services.get::<Privacy>(SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let second_key = enroll(db, &app, &second).await?;
    // Enrollment can also accept the next step if the six digits coincide.
    let last_possible_enrollment_step = now_step() + 1;
    erasure_approval::publish_rules(db, &app, &admin, 1).await?;
    let chromium =
        std::env::var("BILIBI_PRIVACY_DEMO_CHROMIUM").unwrap_or_else(|_| "chromium".into());
    let hang = std::path::Path::new(&root).join("never-answers.sh");
    std::fs::write(&hang, "#!/bin/sh\nsleep 60\n")?;
    std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o700))?;
    let configure = async |db: &mut Db, pairs: Vec<(&'static str, Value)>| {
        let (boundary, settings, admin) = (boundary.clone(), settings.clone(), admin.clone());

        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("privacy.walkthrough.configure"),
            )
            .await?;
        for (key, value) in pairs {
            println!("  setting {key} = {value}");
            settings
                .put(&mut tx, &admin, Target::Global, key, value.clone())
                .await
                .map_err(|e| format!("{key}={value}: {e:?}"))?;
        }
        tx.commit().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    println!("== no Chromium at the configured path");
    configure(
        db,
        vec![
            ("artifacts.storage_root", json!(root)),
            ("pdf.chromium.binary", json!("/nonexistent/chromium")),
        ],
    )
    .await?;
    let executor = bilibi_base::queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_base::queue::Config::default(),
    )?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let workers = tokio::spawn(executor.run(stopped));

    let received = privacy
        .receive(
            &mut client,
            &admin,
            NewRequest {
                kind: RequestKind::Erasure,
                person: PersonId::new(1)?,
                identifiers: Vec::new(),
                company: OrganisationId::new(1)?,
            },
        )
        .await?;
    let verified = privacy
        .verify(
            &mut client,
            &admin,
            received.id,
            received.version,
            "Signed request, ID checked",
            &[],
        )
        .await?;
    let sent = privacy
        .submit_erasure(&mut client, &admin, verified.id, verified.version)
        .await?;
    while now_step() <= last_possible_enrollment_step {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let approver = second
        .clone()
        .presenting_step_up(&code(&second_key, now_step()));
    erasure_approval::vote(db, &app, &approver, &sent, true).await?;
    let id = sent.id;
    let missing = wait(&privacy, &client, &admin, id, |r| {
        r.finish_error.is_some() || r.status != "running"
    })
    .await?;
    println!(
        "  request {id} status={} finish_attempts={} finish_error={:?}",
        missing.status, missing.finish_attempts, missing.finish_error
    );
    let (job, audit) = recorded(&client, id, "pdf_engine_unavailable").await?;
    println!("  finish job failure_code={job:?}, audit rows naming it: {audit}");
    ensure(
        missing.status == "running"
            && missing.finish_error.as_deref() == Some("pdf_engine_unavailable"),
        "a missing Chromium is recorded on the request as pdf_engine_unavailable",
    )?;
    ensure(
        job.as_deref() == Some("pdf_engine_unavailable") && audit == 1,
        "the finish job and the request's audit row name pdf_engine_unavailable",
    )?;

    println!("== a browser that never answers (1 s start limit)");
    configure(
        db,
        vec![
            ("pdf.chromium.binary", json!(hang.display().to_string())),
            ("pdf.launch_timeout_seconds", json!(1)),
        ],
    )
    .await?;
    let timed_out = wait(&privacy, &client, &admin, id, |r| {
        r.finish_error.as_deref() != Some("pdf_engine_unavailable") || r.status != "running"
    })
    .await?;
    println!(
        "  request {id} status={} finish_attempts={} finish_error={:?}",
        timed_out.status, timed_out.finish_attempts, timed_out.finish_error
    );
    let (job, audit) = recorded(&client, id, "pdf_render_timed_out").await?;
    println!("  finish job failure_code={job:?}, audit rows naming it: {audit}");
    ensure(
        timed_out.status == "running"
            && timed_out.finish_error.as_deref() == Some("pdf_render_timed_out")
            && timed_out.finish_attempts >= 2,
        "a timed-out render is recorded on the request as pdf_render_timed_out",
    )?;
    ensure(
        job.as_deref() == Some("pdf_render_timed_out") && audit == 1,
        "the finish job and the request's audit row name pdf_render_timed_out",
    )?;
    if std::env::var("BILIBI_FINISH_REASONS_KEEP_FAILING").as_deref() == Ok("yes") {
        println!("request {id} left failing: open /privacy/requests/{id}");
        stop.send(true)?;
        let _ = workers.await;
        return Ok(());
    }

    println!("== the real browser");
    configure(
        db,
        vec![
            ("pdf.chromium.binary", json!(chromium)),
            ("pdf.launch_timeout_seconds", json!(60)),
        ],
    )
    .await?;
    let done = wait(&privacy, &client, &admin, id, |r| r.status != "running").await?;
    println!(
        "  request {id} status={} finish_error={:?}",
        done.status, done.finish_error
    );
    ensure(
        done.status == "completed" && done.finish_error.is_none(),
        "with a working browser the erasure completes and the reason is cleared",
    )?;

    println!("== approving and running again need a desk in the request's company");
    let desk = async |db: &mut Db, user: i64, give: bool| {
        let sql = if give {
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,$1,1) ON CONFLICT DO NOTHING"
        } else {
            "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=$1 AND company_id=1"
        };
        db.get().await?.execute(sql, &[&user]).await?;
        db.release();
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let told = |outcome: bilibi_database::Result<()>| {
        println!("  answer: {outcome:?}");
        matches!(outcome, Err(bilibi_database::Error::Refused(why)) if why.starts_with("You need a desk in "))
    };
    let new_code = async |key: &str| {
        let used = now_step();
        while now_step() <= used {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        code(key, now_step())
    };
    let verified = async |client: &mut Client, kind: RequestKind, person: i64, company: i64| {
        let new = NewRequest {
            kind,
            person: PersonId::new(person)?,
            identifiers: Vec::new(),
            company: OrganisationId::new(company)?,
        };
        let received = privacy.receive(client, &admin, new).await?;
        let verified = privacy
            .verify(
                client,
                &admin,
                received.id,
                received.version,
                "Signed request, ID checked",
                &[],
            )
            .await?;
        Ok::<RequestView, Box<dyn std::error::Error>>(verified)
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = bilibi_web::staff_router(app.clone())
        .into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let request = verified(&mut client, RequestKind::Erasure, 2, 1).await?;
    let sent = privacy
        .submit_erasure(&mut client, &admin, request.id, request.version)
        .await?;
    let id = sent.id;
    desk(db, 6, false).await?;
    let approver = second
        .clone()
        .presenting_step_up(&new_code(&second_key).await);
    let refused = erasure_approval::vote(db, &app, &approver, &sent, true).await;
    ensure(
        told(refused),
        "without a desk the approval is refused and says why",
    )?;
    let after = privacy.request(&**client, &admin, id).await?;
    ensure(
        after.status == "verified" && after.stores.is_empty(),
        "nothing was approved and no store was asked",
    )?;
    erasure_approval::vote(db, &app, &approver, &sent, false).await?;
    ensure(
        true,
        "rejecting needs no desk, and the refusal had not spent the 2FA code",
    )?;

    let back = privacy.request(&**client, &admin, id).await?;
    let sent = privacy
        .submit_erasure(&mut client, &admin, id, back.version)
        .await?;
    // They work from company 2's desk, and also have one here.
    desk(db, 6, true).await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,6,2) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    let elsewhere = app
        .services
        .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?
        .choose_work_company(&**db.get().await?, &second, OrganisationId::new(2)?)
        .await?;
    let approver = elsewhere.presenting_step_up(&new_code(&second_key).await);
    erasure_approval::vote(db, &app, &approver, &sent, true).await?;
    desk(db, 6, false).await?;
    let waiting = wait(&privacy, &client, &admin, id, |r| {
        r.finish_error.is_some() || r.status != "running"
    })
    .await?;
    ensure(
        waiting.status == "running" && waiting.finish_error.as_deref() == Some("forbidden"),
        "with that desk taken away after approval, finishing waits and says forbidden",
    )?;
    let shown = page(addr, &admin_token, &format!("/privacy/requests/{id}")).await?;
    ensure(
        shown.contains("AI Agent")
            && shown.contains("/users/6")
            && shown.contains("retries automatically")
            && shown.contains("Run results")
            && shown.contains("user identity")
            && shown.contains("shared with another party")
            && shown.contains("This request still holds its identity-check note")
            && shown.contains("earlier exports exist is unknown")
            && shown.contains("When finishing succeeds")
            && shown.contains("certificate has not been filed"),
        "the waiting page names the runner, retry, kept identity and remaining request details",
    )?;
    desk(db, 6, true).await?;
    let done = wait(&privacy, &client, &admin, id, |r| r.status != "running").await?;
    ensure(
        done.status == "completed" && done.finish_error.is_none(),
        "with the desk given back the next try finishes it",
    )?;

    // Let the finish retry budget run out, without waiting for the backoff.
    // This also proves that the page names the run's actor, not its reader.
    let request = verified(&mut client, RequestKind::Access, 3, 1).await?;
    let elsewhere = app
        .services
        .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?
        .choose_work_company(&**db.get().await?, &second, OrganisationId::new(2)?)
        .await?;
    privacy
        .approve(&mut client, &elsewhere, request.id, request.version)
        .await?;
    desk(db, 6, false).await?;
    let waiting = wait(&privacy, &client, &admin, request.id, |r| {
        r.finish_error.is_some()
    })
    .await?;
    ensure(
        waiting.finish_error.as_deref() == Some("forbidden"),
        "access filing waits for the desk",
    )?;
    let (job, _) = recorded(&client, request.id, "forbidden").await?;
    ensure(
        job.as_deref() == Some("forbidden"),
        "the finish job is ready to retry",
    )?;
    client.execute(
        "UPDATE base_queue_jobs SET max_attempts=attempt+1,available_at=clock_timestamp() WHERE id=(SELECT finish_job_id FROM base_privacy_requests WHERE tenant_id=1 AND id=$1) AND state='retryable'",
        &[&request.id],
    ).await?;
    let failed = wait(&privacy, &client, &admin, request.id, |r| {
        r.status == "failed"
    })
    .await?;
    ensure(
        failed.status == "failed",
        "the finish job stops after its retries",
    )?;
    let shown = page(
        addr,
        &admin_token,
        &format!("/privacy/requests/{}", request.id),
    )
    .await?;
    ensure(
        shown.contains("AI Agent")
            && shown.contains("/users/6")
            && shown.contains("must select Run again")
            && shown.contains("staged copy was discarded")
            && shown.contains("export has not been filed"),
        "the stopped page names the runner, manual retry and discarded export",
    )?;
    privacy
        .run_again(&mut client, &admin, request.id, failed.version)
        .await?;
    let done = wait(&privacy, &client, &admin, request.id, |r| {
        r.status != "running"
    })
    .await?;
    ensure(
        done.status == "completed",
        "another person runs the stopped request again",
    )?;

    let request = verified(&mut client, RequestKind::Access, 3, 1).await?;
    let (id, version) = (request.id, request.version);
    desk(db, 4, false).await?;
    let refused = privacy.approve(&mut client, &admin, id, version).await;
    ensure(
        told(refused.map(|_| ())),
        "an access request says the same, and stays verified",
    )?;
    desk(db, 4, true).await?;
    privacy.approve(&mut client, &admin, id, version).await?;
    desk(db, 4, false).await?;
    let failed = wait(&privacy, &client, &admin, id, |r| r.status != "running").await?;
    ensure(
        failed.status == "failed",
        "losing the desk they approved from stops the request as failed",
    )?;
    let refused = privacy
        .run_again(&mut client, &admin, id, failed.version)
        .await;
    ensure(
        told(refused.map(|_| ())),
        "running it again needs a desk too",
    )?;
    desk(db, 4, true).await?;
    privacy
        .run_again(&mut client, &admin, id, failed.version)
        .await?;
    let done = wait(&privacy, &client, &admin, id, |r| r.status != "running").await?;
    ensure(
        done.status == "completed",
        "someone with a desk runs it again and it finishes",
    )?;

    println!("== an archived company asks for no desk");
    let request = verified(&mut client, RequestKind::Access, 3, 2).await?;
    let (id, version) = (request.id, request.version);
    let status = async |db: &mut Db, status: &str| {
        db.get()
            .await?
            .execute(
                "UPDATE companies SET status=$1 WHERE tenant_id=1 AND id=2",
                &[&status],
            )
            .await?;
        db.release();
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    status(db, "archived").await?;
    privacy.approve(&mut client, &admin, id, version).await?;
    ensure(true, "without a desk there the approval is accepted")?;
    let waiting = wait(&privacy, &client, &admin, id, |r| {
        r.finish_error.is_some() || r.status != "running"
    })
    .await?;
    ensure(
        waiting.status == "running" && waiting.finish_error.as_deref() == Some("forbidden"),
        "finishing waits while the company is archived",
    )?;
    let shown = page(addr, &admin_token, &format!("/privacy/requests/{id}")).await?;
    ensure(
        shown.contains("is archived. Make it active again")
            && shown.contains("may need a desk in")
            && shown.contains("retries automatically"),
        "the request page names the archived company and the desk it may also need",
    )?;
    status(db, "active").await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,2)",
            &[],
        )
        .await?;
    db.release();
    let done = wait(&privacy, &client, &admin, id, |r| r.status != "running").await?;
    ensure(
        done.status == "completed" && done.finish_error.is_none(),
        "with the company active again and a desk there the next try finishes it",
    )?;

    println!("== in a two-step approval only the final approver needs a desk");
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,3,4) ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    db.release();
    desk(db, 3, false).await?;
    desk(db, 6, false).await?;
    let (third_token, third) = login(db, &app, "staff@example.test").await?;
    let third_key = enroll(db, &app, &third).await?;
    let engine = app
        .services
        .get::<bilibi_workflow::Engine>(bilibi_workflow::SERVICE)?;
    let mut rules = bilibi_privacy::erasure_rules();
    let mut last = rules.stages[0].clone();
    last.key = "final".into();
    last.label = "Final approval".into();
    last.seats[0].key = "final_approver".into();
    rules.stages.push(last);
    let (current, _) = engine
        .approval_policy(db, &admin, bilibi_privacy::ERASURE_CASE, 1)
        .await?;
    let mut tx = boundary
        .begin(
            &mut **db.get_mut().await?,
            admin.mutation_context("privacy.walkthrough.rules"),
        )
        .await?;
    engine
        .publish_approval_policy_in(
            &mut tx,
            &admin,
            bilibi_workflow::ApprovalPolicyChange {
                case: bilibi_privacy::ERASURE_CASE,
                company: 1,
                expected: Some(current),
                policy: rules,
                reason: "Two-step erasure approval for the walkthrough",
            },
        )
        .await?;
    tx.commit().await?;
    db.release();
    // Someone who is nobody's account: neither approver is excluded as the
    // data subject.
    let subject: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind) VALUES(1,'two_step','Tan Two Step','human') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    db.release();
    let request = verified(&mut client, RequestKind::Erasure, subject, 1).await?;
    let sent = privacy
        .submit_erasure(&mut client, &admin, request.id, request.version)
        .await?;
    let round = sent.approval_request.ok_or("no approval round")?;
    let path = format!("/workflow/approvals/{round}");
    let shown = page(addr, &second_token, &path).await?;
    ensure(
        shown.contains("data-event=\"decision\"") && !shown.contains("You need a desk in "),
        "the first step offers Approve without a desk",
    )?;
    let first = second
        .clone()
        .presenting_step_up(&new_code(&second_key).await);
    erasure_approval::vote(db, &app, &first, &sent, true).await?;
    let shown = page(addr, &third_token, &path).await?;
    ensure(
        shown.contains("You need a desk in ") && !shown.contains("data-event=\"decision\""),
        "the final step shows the reason in place of Approve",
    )?;
    let last = third
        .clone()
        .presenting_step_up(&new_code(&third_key).await);
    let refused = erasure_approval::vote(db, &app, &last, &sent, true).await;
    ensure(
        told(refused),
        "the final approval is refused without a desk",
    )?;
    desk(db, 3, true).await?;
    erasure_approval::vote(db, &app, &last, &sent, true).await?;
    let done = wait(&privacy, &client, &admin, sent.id, |r| {
        r.status != "running"
    })
    .await?;
    ensure(
        done.status == "completed",
        "with a desk the final approval goes through and the erasure finishes",
    )?;

    stop.send(true)?;
    let _ = workers.await;
    println!("finish reasons walkthrough passed");
    Ok(())
}
