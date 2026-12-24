//! Running proof of the two-person installation ownership transfer on a disposable database.
//! The last part drives `/settings/ownership` over the live socket, so the page's offer and
//! accept events reach their contracts through the page writes it declares (#1388).
use bilibi_database::{Db, Error};
use bilibi_security::Authentication;
use bilibi_system_instance::Instances;
use bilibi_tenancy::{prove_owner, Scope};
use bilibi_user::OwnershipError;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{future::IntoFuture, time::Duration};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn ensure(ok: bool, message: &str) -> Result<()> {
    if ok {
        println!("ok: {message}");
        Ok(())
    } else {
        Err(format!("contract violated: {message}").into())
    }
}

fn now_step() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64
        / 30
}

fn code(key: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for character in key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
    {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(character.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = buffer << 5 | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.push((buffer >> bits) as u8);
        }
    }
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&(now_step() as u64).to_be_bytes());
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

struct Account {
    scope: Scope,
    token: String,
    key: String,
    used: i64,
}

impl Account {
    async fn enroll(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Self> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        let enrollment = app
            .user
            .begin_two_factor(db, &scope, bilibi_walkthrough_fixture::PASSWORD)
            .await
            .map_err(|error| format!("begin 2FA: {error:?}"))?;
        let first = code(&enrollment.key);
        app.user
            .confirm_two_factor(db, &scope, &first)
            .await
            .map_err(|error| format!("confirm 2FA: {error:?}"))?;
        Ok(Self {
            scope,
            token: login.token,
            key: enrollment.key,
            used: now_step(),
        })
    }

    /// A code from a time step this account has not spent yet.
    async fn fresh_code(&mut self) -> String {
        while now_step() <= self.used {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.used = now_step();
        code(&self.key)
    }

    async fn step_up(&mut self) -> Scope {
        let code = self.fresh_code().await;
        self.scope.clone().presenting_step_up(&code)
    }

    /// The account's browser session on the staff live socket, mounted on
    /// `/settings/ownership`. Returns the socket and the mounted page HTML.
    async fn ownership_page(&self, port: u16, host: &str) -> Result<(Socket, String)> {
        let mut request = format!("ws://127.0.0.1:{port}/live").into_client_request()?;
        let headers = request.headers_mut();
        headers.insert("Host", host.parse()?);
        headers.insert("Origin", format!("http://{host}").parse()?);
        headers.insert(
            "Cookie",
            format!("{}={}", bilibi_web::STAFF_COOKIE, self.token).parse()?,
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
        let mounted = send(
            &mut socket,
            json!({"type": "mount", "path": "/settings/ownership", "params": {}}),
        )
        .await?;
        if mounted["type"] != "page" {
            return Err(format!("mount /settings/ownership: {mounted}").into());
        }
        Ok((socket, html(&mounted)))
    }
}

/// Sends one live message and returns the reply that answers it.
async fn send(socket: &mut Socket, mut message: Value) -> Result<Value> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    message["request_id"] = json!(id);
    socket.send(Message::text(message.to_string())).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(message) = socket.next().await {
            if let Message::Text(text) = message? {
                let reply: Value = serde_json::from_str(&text)?;
                if reply["request_id"] == id {
                    return Ok(reply);
                }
            }
        }
        Err("the live socket closed without a reply".into())
    })
    .await?
}

/// Raises one page event and returns the page HTML it answers with.
async fn event(socket: &mut Socket, payload: Value) -> Result<String> {
    let reply = send(
        socket,
        json!({"type": "event", "target": "page", "payload": payload}),
    )
    .await?;
    Ok(html(&reply))
}

fn html(reply: &Value) -> String {
    reply["html"].as_str().unwrap_or_default().to_owned()
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_OWNERSHIP_DEMO").as_deref() != Ok("disposable") {
        return Err("requires BILIBI_OWNERSHIP_DEMO=disposable".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let client = db.get().await?;
    client
        .execute(
            "INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id,affiliation_settled_at)
             SELECT 1,t.name,c.name,c.code,i.email,t.id,u.id,c.id,now()
             FROM tenants t JOIN platform_operator o ON o.tenant_id=t.id AND o.singleton
             JOIN tenant_primary_companies pc ON pc.tenant_id=t.id
             JOIN companies c ON c.tenant_id=t.id AND c.id=pc.company_id
             JOIN users u ON u.tenant_id=t.id AND u.id=1
             JOIN user_identities i ON i.id=u.identity_id",
            &[],
        )
        .await?;
    db.release();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let host = format!("staff.localhost:{port}");
    let app = bilibi_web::App::new(&pool, &format!("http://{host}"))?;
    let mut owner = Account::enroll(db, &app, "manager@example.test").await?;
    let mut next = Account::enroll(db, &app, "contractor@example.test").await?;

    let before_roles: Vec<(i64, i64)> = db
        .get()
        .await?
        .query(
            "SELECT user_id,role_id FROM principal_roles WHERE tenant_id=1 AND user_id=ANY($1) ORDER BY user_id,role_id",
            &[&vec![1_i64, 7]],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();

    let agent_owner = owner
        .scope
        .clone()
        .for_agent(901, None, "ownership-proof".into(), None);
    ensure(
        matches!(
            app.user.offer_ownership(db, &agent_owner, 7).await,
            Err(OwnershipError::Access(Error::StepUpRequired { .. }))
        ),
        "an agent must present the owner's live step-up proof to start a transfer",
    )?;
    let authentication = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let client = db.get().await?;
    let impersonated_owner = authentication
        .authenticate_session(&**client, 1, 1, Some(4), None, String::new())
        .await?;
    db.release();
    ensure(
        matches!(
            app.user.offer_ownership(db, &impersonated_owner, 7).await,
            Err(OwnershipError::BrowserOnly)
        ),
        "an impersonated session cannot start a transfer",
    )?;
    let owner_code = owner.step_up().await;
    match app.user.offer_ownership(db, &owner_code, 5).await {
        Err(OwnershipError::Target) => {
            println!("ok: an account in another tenant cannot be offered ownership")
        }
        outcome => {
            return Err(format!(
                "contract violated: an account in another tenant cannot be offered ownership ({outcome:?})"
            )
            .into());
        }
    }

    let owner_code = owner.step_up().await;
    let expired = app.user.offer_ownership(db, &owner_code, 7).await?;
    db.get()
        .await?
        .execute(
            "UPDATE user_ownership_transfers SET expires_at=now()-interval '1 second' WHERE id=$1",
            &[&expired],
        )
        .await?;
    let next_code = next.step_up().await;
    ensure(
        matches!(
            app.user.accept_ownership(db, &next_code, expired).await,
            Err(OwnershipError::Expired)
        ),
        "an expired offer leaves the owner unchanged",
    )?;

    let owner_code = owner.step_up().await;
    let accepted = app.user.offer_ownership(db, &owner_code, 7).await?;
    let agent_next = next
        .scope
        .clone()
        .for_agent(902, None, "ownership-proof".into(), None);
    ensure(
        matches!(
            app.user.accept_ownership(db, &agent_next, accepted).await,
            Err(OwnershipError::Access(Error::StepUpRequired { .. }))
        ),
        "an agent must present the recipient's live step-up proof to accept a transfer",
    )?;
    let client = db.get().await?;
    let impersonated_next = authentication
        .authenticate_session(&**client, 1, 7, Some(4), None, String::new())
        .await?;
    db.release();
    ensure(
        matches!(
            app.user
                .accept_ownership(db, &impersonated_next, accepted)
                .await,
            Err(OwnershipError::BrowserOnly)
        ),
        "an impersonated session cannot accept a transfer",
    )?;
    use bilibi_base::software::{MANAGE, VIEW};
    let client = db.get().await?;
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
             VALUES(1,1,$1,true),(1,7,$2,false)",
            &[&VIEW, &MANAGE],
        )
        .await?;
    db.release();
    let next_code = next.step_up().await;
    app.user.accept_ownership(db, &next_code, accepted).await?;

    let client = db.get().await?;
    ensure(
        prove_owner(&**client, &next.scope).await.is_ok(),
        "the new owner holds owner standing",
    )?;
    ensure(
        prove_owner(&**client, &owner.scope).await.is_err(),
        "the previous owner no longer holds owner standing",
    )?;
    db.release();
    let instances = app
        .services
        .get::<Instances>(bilibi_base::system::SERVICE)?;
    let mode = instances.installation_mode(db).await?;
    ensure(
        instances
            .change_installation_mode(db, &next.scope, mode, mode)
            .await
            .is_ok(),
        "the new owner can use the existing owner-only installation policy action",
    )?;
    ensure(
        instances
            .change_installation_mode(db, &owner.scope, mode, mode)
            .await
            .is_err(),
        "the previous owner cannot use the existing owner-only installation policy action",
    )?;

    let software = app
        .services
        .get::<bilibi_base::software::Software>(bilibi_base::software::SERVICE)?;
    ensure(
        software.status(db, &next.scope).await.is_ok(),
        "the owner can open Software without a role grant",
    )?;
    ensure(
        software.status(db, &owner.scope).await.is_ok(),
        "the former owner's ordinary Software read grant still works",
    )?;

    let client = db.get().await?;
    for (account, reason) in [
        (&next, "denied_explicitly"),
        (&owner, "denied_owner_standing"),
    ] {
        let decision = bilibi_authz::decide(&**client, &account.scope, MANAGE).await?;
        ensure(
            !decision.allowed && decision.reason == reason,
            "Software management requires owner standing with no direct deny",
        )?;
        let effective = bilibi_authz::effective_capabilities(&**client, &account.scope).await?;
        ensure(
            !effective.contains(MANAGE) && effective.contains(VIEW),
            "effective Software capabilities agree with the decisions",
        )?;
    }
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=7 AND capability=$1",
            &[&MANAGE],
        )
        .await?;
    ensure(
        bilibi_authz::decide(&**client, &next.scope, MANAGE)
            .await?
            .allowed,
        "clearing the deny restores the new owner's Software management",
    )?;
    let after_roles: Vec<(i64, i64)> = client
        .query(
            "SELECT user_id,role_id FROM principal_roles WHERE tenant_id=1 AND user_id=ANY($1) ORDER BY user_id,role_id",
            &[&vec![1_i64, 7]],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    ensure(
        before_roles == after_roles,
        "both accounts keep exactly their existing roles",
    )?;
    let owner_changes: i64 = client.query_one(
        "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='user.bootstrap' AND old_values->>'user_id'='1' AND new_values->>'user_id'='7'",
        &[],
    ).await?.get(0);
    ensure(
        owner_changes == 1,
        "one audited owner-record change moved the receipt",
    )?;
    db.release();

    // The same handover through the page: the new owner offers ownership back
    // on /settings/ownership and the former owner accepts it there.
    let server = tokio::spawn(
        axum::serve(
            listener,
            bilibi_web::staff_router(app.clone())
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let former: String = db
        .get()
        .await?
        .query_one("SELECT name FROM users WHERE tenant_id=1 AND id=1", &[])
        .await?
        .get(0);
    db.release();
    let (mut offering, page) = next.ownership_page(port, &host).await?;
    ensure(
        page.contains("id=\"ownership-offer-form\""),
        "the owner's ownership page shows the offer form",
    )?;
    event(
        &mut offering,
        json!({"type": "search_ownership_target", "ownership[target_search]": former}),
    )
    .await?;
    event(
        &mut offering,
        json!({"type": "pick_ownership_target", "record": "account:1"}),
    )
    .await?;
    let offer_code = next.fresh_code().await;
    let offered = event(
        &mut offering,
        json!({"type": "request_offer_ownership", "step_up_code": offer_code}),
    )
    .await?;
    ensure(
        offered.contains("Ownership offered."),
        "Offer ownership on the page saves the offer and says so",
    )?;
    let offer_id: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM user_ownership_transfers WHERE tenant_id=1 AND status='pending' AND from_user_id=7 AND to_user_id=1",
            &[],
        )
        .await?
        .get(0);
    db.release();

    let (mut accepting, page) = owner.ownership_page(port, &host).await?;
    ensure(
        page.contains("id=\"ownership-response-form\""),
        "the named person's ownership page shows the accept form",
    )?;
    let accept_code = owner.fresh_code().await;
    let accepted = event(
        &mut accepting,
        json!({
            "type": "request_accept_ownership",
            "ownership_id": offer_id.to_string(),
            "step_up_code": accept_code,
        }),
    )
    .await?;
    ensure(
        accepted.contains("You are now the installation owner."),
        "Accept ownership on the page moves ownership and says so",
    )?;
    let client = db.get().await?;
    ensure(
        prove_owner(&**client, &owner.scope).await.is_ok()
            && prove_owner(&**client, &next.scope).await.is_err(),
        "the page handover moved owner standing back",
    )?;
    db.release();
    let (_, page) = next.ownership_page(port, &host).await?;
    ensure(
        page.contains("Only the installation owner can offer ownership."),
        "a person who is not the owner sees why the card has no actions",
    )?;
    server.abort();
    println!("Ownership transfer proof passed.");
    Ok(())
}
