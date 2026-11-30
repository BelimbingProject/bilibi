//! Running proof that the Add Tenant dialog survives a remount (issue 995),
//! against an explicitly supplied disposable, migrated DATABASE_URL.
//!
//! The real host serves `/live` on a free local port. The fixture's platform
//! operator (account 6, grant-all) opens `/tenancy/tenants` on one socket and
//! opens the dialog. The socket then closes, as a proxy closes a quiet
//! WebSocket, and a second socket remounts the address the page last gave
//! the browser, as `live.js` does after a drop. Before the fix the dialog lived
//! only in the first socket's state, so the remount drew the list without it
//! and the tenant being typed was never created. The run checks that:
//!
//! - opening the dialog puts `new=1` in the page's address;
//! - remounting that address draws the dialog again;
//! - Create on the remounted page creates the tenant, lists it, closes the
//!   dialog and drops `new=1`;
//! - the bare address still opens the list without the dialog.
//!
//! Each line says what was checked; a line starting `FAIL` makes the run exit
//! non-zero.
//!
//! Environment: BILIBI_DISPOSABLE_TENANT_DIALOG_DEMO=yes and DATABASE_URL.
use bilibi_database::{Error, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const PATH: &str = "/tenancy/tenants";
/// The fixture's platform operator: ai@agent.my, grant-all in tenant 1.
const OPERATOR: i64 = 6;
const DIALOG: &str = "tenant-create-modal";
const NAME: &str = "Remount Walkthrough Tenant";

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

struct Run {
    failures: u32,
}
impl Run {
    fn expect(&mut self, label: &str, ok: bool, saw: impl std::fmt::Display) {
        if ok {
            println!("ok    {label}: {saw}");
        } else {
            self.failures += 1;
            println!("FAIL  {label}: {saw}");
        }
    }
}
fn internal<E: std::fmt::Debug>(error: E) -> Error {
    eprintln!("walkthrough: {error:?}");
    Error::Internal
}

/// A framed socket (no shell panels) on the operator's browser session.
async fn connect(addr: &str, host: &str, token: &str) -> Result<Socket> {
    let mut request = format!("ws://{addr}/live?framed=true")
        .into_client_request()
        .map_err(internal)?;
    let headers = request.headers_mut();
    headers.insert("Origin", host.parse().map_err(internal)?);
    headers.insert(
        "Cookie",
        format!("__Host-bilibi_session={token}")
            .parse()
            .map_err(internal)?,
    );
    Ok(tokio_tungstenite::connect_async(request)
        .await
        .map_err(internal)?
        .0)
}

/// Sends one intent and returns the reply that echoes its request ID.
async fn ask(socket: &mut Socket, intent: Value) -> Result<Value> {
    let id = intent["request_id"].clone();
    socket
        .send(Message::text(intent.to_string()))
        .await
        .map_err(internal)?;
    loop {
        match tokio::time::timeout(Duration::from_secs(20), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let reply: Value = serde_json::from_str(&text).map_err(internal)?;
                if reply["request_id"] == id {
                    return Ok(reply);
                }
            }
            Ok(Some(Ok(_))) => continue,
            other => {
                eprintln!("walkthrough: no reply to request {id}: {other:?}");
                return Err(Error::Internal);
            }
        }
    }
}

fn html(reply: &Value) -> &str {
    reply["html"].as_str().unwrap_or_default()
}
fn url(reply: &Value) -> &str {
    reply["url"].as_str().unwrap_or_default()
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_TENANT_DIALOG_DEMO").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_TENANT_DIALOG_DEMO=yes: this installs the walkthrough fixture."
        );
        return Err(Error::Invalid);
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    // Development leaves step-up off, so Create commits without a code.
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let addr = listener.local_addr().map_err(internal)?.to_string();
    let host = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &host)?;
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    // A browser session for the operator, as sign-in stores it.
    let token = uuid::Uuid::new_v4().simple().to_string();
    let csrf = uuid::Uuid::new_v4().simple().to_string();
    db.get().await?.execute(
        "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,$2,$3,now()+interval '24 hours','portable')",
        &[&bilibi_base::session::session_id(&token), &OPERATOR, &csrf],
    ).await?;
    db.release();
    let mut run = Run { failures: 0 };

    println!("== the operator opens Add Tenant");
    let mut first = connect(&addr, &host, &token).await?;
    let mounted = ask(
        &mut first,
        json!({"type":"mount","path":PATH,"params":{},"request_id":1}),
    )
    .await?;
    run.expect(
        "the bare address opens the list without the dialog",
        mounted["type"] == "page" && !html(&mounted).contains(DIALOG),
        format!(
            "type {}, dialog {}",
            mounted["type"],
            html(&mounted).contains(DIALOG)
        ),
    );
    let opened = ask(
        &mut first,
        json!({"type":"event","target":"page","payload":{"type":"show_create"},"request_id":2}),
    )
    .await?;
    run.expect(
        "opening the dialog puts new=1 in the page's address",
        html(&opened).contains(DIALOG) && url(&opened).contains("new=1"),
        format!(
            "dialog {}, url {:?}",
            html(&opened).contains(DIALOG),
            url(&opened)
        ),
    );
    let address = url(&opened).to_owned();

    println!("== the socket drops and the browser remounts {address:?}");
    first.close(None).await.map_err(internal)?;
    drop(first);
    let params: serde_json::Map<String, Value> = address
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_owned(), json!(value)))
        .collect();
    let mut second = connect(&addr, &host, &token).await?;
    let remounted = ask(
        &mut second,
        json!({"type":"mount","path":PATH,"params":params,"request_id":1}),
    )
    .await?;
    run.expect(
        "the remount draws the dialog again",
        html(&remounted).contains(DIALOG),
        format!("dialog {}", html(&remounted).contains(DIALOG)),
    );

    println!("== the operator presses Create on the remounted page");
    let created = ask(
        &mut second,
        json!({"type":"event","target":"page","payload":{
            "type":"create",
            "tenant[name]":NAME,
            "tenant[parent_id]":"",
            "tenant[primary_company]":format!("{NAME} Sdn Bhd"),
            "tenant[additional_companies]":"",
        },"request_id":2}),
    )
    .await?;
    let stored: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM tenants WHERE name=$1 AND deleted_at IS NULL",
            &[&NAME],
        )
        .await?
        .get(0);
    run.expect(
        "Create on the remounted page creates the tenant",
        stored == 1,
        format!("{stored} tenant(s) named {NAME:?}"),
    );
    run.expect(
        "the list shows it, the dialog closes and new=1 leaves the address",
        html(&created).contains(NAME)
            && !html(&created).contains(DIALOG)
            && !url(&created).contains("new=1"),
        format!(
            "listed {}, dialog {}, url {:?}",
            html(&created).contains(NAME),
            html(&created).contains(DIALOG),
            url(&created)
        ),
    );

    if run.failures > 0 {
        println!("{} check(s) failed", run.failures);
        std::process::exit(1);
    }
    println!("all checks passed");
    Ok(())
}
