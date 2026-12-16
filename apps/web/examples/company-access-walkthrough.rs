//! Running proof that a tenant owner finds themself in Company access's Add
//! staff picker and adds themself to a company (issue 1341), against an
//! explicitly supplied disposable, migrated DATABASE_URL.
//!
//! The real host serves `/live` on a free local port. The fixture's platform
//! operator (account 6, grant-all) is renamed to `Kiat Owner`, and its Person
//! to `Staging Bootstrap`, as the reported tenant had one name on the account
//! and another on the contact. The picker used to search only the contact
//! name, so typing `kiat` found nothing even though the signed-in owner was
//! that account. The run checks that:
//!
//! - typing `kiat` finds the owner's Person;
//! - the pick becomes a selected chip;
//! - Add staff stores the company access row and lists the person.
//!
//! Each line says what was checked; a line starting `FAIL` makes the run exit
//! non-zero.
//!
//! Environment: BILIBI_DISPOSABLE_COMPANY_ACCESS_DEMO=yes and DATABASE_URL.
use bilibi_database::{Error, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const PATH: &str = "/companies/2";
const TAB: &str = "people";
const PANEL: &str = "company-panel-user-company-desks";
/// The fixture's platform operator: ai@agent.my, grant-all in tenant 1.
const OPERATOR: i64 = 6;
/// The operator's Person.
const OPERATOR_PERSON: i64 = 3;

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

/// Reads messages until `done` accepts one, returning it.
async fn wait_for(
    socket: &mut Socket,
    what: &str,
    mut done: impl FnMut(&Value) -> bool,
) -> Result<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let message: Value = serde_json::from_str(&text).map_err(internal)?;
                if done(&message) {
                    return Ok(message);
                }
            }
            Ok(Some(Ok(_))) => continue,
            other => {
                eprintln!("walkthrough: no {what}: {other:?}");
                return Err(Error::Internal);
            }
        }
    }
}

/// Sends one intent and returns the reply that echoes its request ID.
async fn ask(socket: &mut Socket, intent: Value) -> Result<Value> {
    let id = intent["request_id"].clone();
    socket
        .send(Message::text(intent.to_string()))
        .await
        .map_err(internal)?;
    wait_for(socket, "reply", |reply| reply["request_id"] == id).await
}

/// Mounts the page and collects its panel fragment, which arrives beside the
/// page reply and carries the same request ID.
async fn mount(socket: &mut Socket) -> Result<Value> {
    socket
        .send(Message::text(
            json!({"type":"mount","path":PATH,"params":{"tab":TAB},"request_id":1}).to_string(),
        ))
        .await
        .map_err(internal)?;
    wait_for(socket, "company access panel", |message| {
        message["type"] == "fragment" && message["target"] == PANEL
    })
    .await
}

fn html(reply: &Value) -> &str {
    reply["html"].as_str().unwrap_or_default()
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_COMPANY_ACCESS_DEMO").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_COMPANY_ACCESS_DEMO=yes: this installs the walkthrough fixture."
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
    // Development leaves step-up off, so Add staff commits without a code.
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    // The reported tenant: the account name and the contact name differ.
    db.get()
        .await?
        .batch_execute(
            "UPDATE persons SET name='Staging Bootstrap' WHERE id=3; \
         UPDATE users SET name='Kiat Owner' WHERE id=6; \
         INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,3,1); \
         UPDATE users SET last_desk_id=1 WHERE id=6;",
        )
        .await?;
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
    let mut socket = connect(&addr, &host, &token).await?;
    let mounted = mount(&mut socket).await?;
    run.expect(
        "the company page mounts the Staff panel",
        html(&mounted).contains("Staff who can work in this company."),
        format!("panel {} bytes", html(&mounted).len()),
    );

    println!("== the owner opens Add staff");
    let opened = ask(
        &mut socket,
        json!({"type":"event","target":PANEL,"payload":{"type":"desk_open_add"},"request_id":2}),
    )
    .await?;
    run.expect(
        "Add staff opens as the shared modal",
        html(&opened).contains("Add staff") && html(&opened).contains("data-hook=\"Modal\""),
        format!(
            "dialog {}, modal {}",
            html(&opened).contains("Add staff"),
            html(&opened).contains("data-hook=\"Modal\"")
        ),
    );

    println!("== the owner types their account name, not their contact name");
    let searched = ask(
        &mut socket,
        json!({"type":"event","target":PANEL,"payload":{"type":"desk_picker_search","query":"kiat"},"request_id":3}),
    )
    .await?;
    run.expect(
        "the picker finds the owner by account name",
        html(&searched).contains(&format!("data-value=\"{OPERATOR_PERSON}\"")),
        format!(
            "option {} for person {OPERATOR_PERSON}",
            html(&searched).contains(&format!("data-value=\"{OPERATOR_PERSON}\""))
        ),
    );

    println!("== the owner picks themself");
    let picked = ask(
        &mut socket,
        json!({"type":"event","target":PANEL,"payload":{"type":"desk_picker_pick","record":OPERATOR_PERSON.to_string()},"request_id":4}),
    )
    .await?;
    run.expect(
        "the pick shows as a selected chip",
        html(&picked).contains(&format!("data-selected-chip=\"{OPERATOR_PERSON}\"")),
        format!(
            "chip {}",
            html(&picked).contains(&format!("data-selected-chip=\"{OPERATOR_PERSON}\""))
        ),
    );

    println!("== the owner presses Add staff");
    socket
        .send(Message::text(
            json!({"type":"event","target":PANEL,"payload":{"type":"desk_assign_many"},"request_id":5})
                .to_string(),
        ))
        .await
        .map_err(internal)?;
    // A write that changes the signed-in company context answers with a page
    // redirect (and the transport closes); one that does not answers with the
    // panel fragment. Both mean the add was handled.
    let added = loop {
        match tokio::time::timeout(Duration::from_secs(20), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let message: Value = serde_json::from_str(&text).map_err(internal)?;
                if message["request_id"] == 5
                    || (message["type"] == "page" && !message["redirect"].is_null())
                {
                    break message;
                }
            }
            Ok(Some(Ok(Message::Close(_))) | None)
            | Ok(Some(Err(tokio_tungstenite::tungstenite::Error::Protocol(_)))) => {
                break json!({"type":"closed"});
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(error))) => return Err(internal(error)),
            Err(_) => return Err(Error::Internal),
        }
    };
    let stored: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM user_desks WHERE tenant_id=1 AND person_id=$1 AND company_id=2",
            &[&OPERATOR_PERSON],
        )
        .await?
        .get(0);
    run.expect(
        "Add staff stores the company access row",
        stored == 1,
        format!("{stored} row(s)"),
    );
    let reply = html(&added);
    run.expect(
        "the add is answered by the panel or a page redirect",
        added["type"] == "closed"
            || added["redirect"].as_str() == Some(PATH)
            || (reply.contains("Staging Bootstrap") && !reply.contains("data-hook=\"Modal\"")),
        format!(
            "type {}, redirect {:?}, listed {}, dialog {}",
            added["type"],
            added["redirect"],
            reply.contains("Staging Bootstrap"),
            reply.contains("data-hook=\"Modal\"")
        ),
    );
    let _ = socket.close(None).await;

    if run.failures > 0 {
        println!("{} check(s) failed", run.failures);
        std::process::exit(1);
    }
    println!("all checks passed");
    Ok(())
}
