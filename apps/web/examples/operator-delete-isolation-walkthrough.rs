//! End-to-end proof of platform-operator isolation when invited as a Core
//! Administrator into a customer tenant ("Cas AD") and modified or deleted
//! there. Exercises real services, database constraints, queue retention
//! sweeps and the Web HTTP login boundary against a disposable database.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_authz::grants::Grants;
use bilibi_base::{
    audit::RequestInfo,
    party_ids::{OrganisationId, PersonId},
    privacy::{setting_keys, SWEEP_SCHEDULE},
    schedule::Schedule,
    session::session_id,
    settings::{Settings, Target},
    ui::page::PageRequest,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, OAuthError};
use bilibi_database::{Error, MutationBoundary};
use bilibi_database_pool::pool;
use bilibi_mail::Mailbox;
use bilibi_person::PersonService;
use bilibi_tenancy::{prove_owner, ProofFuture, Scope};
use bilibi_user::{
    list_users, AccountError, IdentityRecovery, InvitationInput, Login, Options, Sort, TenantEntry,
    TwoFactorEmailReset, UserService,
};
use serde_json::json;
use std::{
    collections::HashMap, future::IntoFuture, net::SocketAddr, path::PathBuf, time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const OPERATOR_EMAIL: &str = "operator@platform.example.test";
const RECOVERED_EMAIL: &str = "operator-recovered@platform.example.test";
const OPERATOR_NAME: &str = "Platform Operator";
const OPERATOR_PW: &str = "operator-secret-pw-1";
const RESET_PW: &str = "operator-reset-pw-2";
const EARLY_TENANT: i64 = 1;
const CAS_AD_TENANT: i64 = 2;

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}

impl PlanAuthority for Browser<'_> {
    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

#[derive(Default)]
struct Checks {
    failed: Vec<String>,
}

impl Checks {
    fn check(&mut self, label: &str, ok: bool) {
        println!("  [{}] {label}", if ok { "ok" } else { "FAILED" });
        if !ok {
            self.failed.push(label.to_owned());
        }
    }

    fn finish(self) -> Result<()> {
        if self.failed.is_empty() {
            println!("All operator-delete-isolation checks passed.");
            Ok(())
        } else {
            Err(format!("failed checks: {}", self.failed.join("; ")).into())
        }
    }
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut data = input.to_vec();
    let bits = (data.len() as u64) * 8;
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bits.to_be_bytes());
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let n = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = n;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0; 20];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn now_step() -> i64 {
    jiff::Timestamp::now().as_second() / 30
}

fn totp_at(key: &str, step: i64) -> String {
    let mut bits = 0u32;
    let mut count = 0;
    let mut decoded = Vec::new();
    for c in key.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let n = match c.to_ascii_uppercase() {
            b'A'..=b'Z' => c.to_ascii_uppercase() - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => panic!("invalid base32"),
        };
        bits = (bits << 5) | u32::from(n);
        count += 5;
        if count >= 8 {
            count -= 8;
            decoded.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    let mut inner = vec![0x36; 64];
    let mut outer = vec![0x5c; 64];
    for (i, byte) in decoded.iter().enumerate() {
        inner[i] ^= byte;
        outer[i] ^= byte;
    }
    inner.extend_from_slice(&(step as u64).to_be_bytes());
    outer.extend_from_slice(&sha1(&inner));
    let digest = sha1(&outer);
    let i = usize::from(digest[19] & 15);
    let n = u32::from_be_bytes(digest[i..i + 4].try_into().unwrap()) & 0x7fffffff;
    format!("{:06}", n % 1_000_000)
}

async fn next_step(used: i64) -> i64 {
    while now_step() <= used {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    now_step()
}

fn mailbox_dir() -> PathBuf {
    std::env::var("BILIBI_MAIL_DIR")
        .unwrap_or_else(|_| ".local/mailbox".into())
        .into()
}

fn mail_count(mailbox: &Mailbox) -> usize {
    mailbox.entries().map(|entries| entries.len()).unwrap_or(0)
}

async fn newest_mail(mailbox: &Mailbox, before: usize) -> Result<bilibi_mail::Parsed> {
    for _ in 0..80 {
        if mail_count(mailbox) > before {
            let newest = mailbox
                .entries()
                .map_err(|_| Error::Internal)?
                .into_iter()
                .next()
                .ok_or(Error::Internal)?;
            let wire = mailbox.read(&newest.id).map_err(|_| Error::Internal)?;
            return Ok(
                bilibi_mail::parse(wire.as_bytes(), &bilibi_mail::ParseLimits::default())
                    .map_err(|_| Error::Internal)?,
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("timed out waiting for email in mailbox".into())
}

async fn newest_link(mailbox: &Mailbox, before: usize) -> Result<String> {
    let parsed = newest_mail(mailbox, before).await?;
    let text = parsed.text.ok_or(Error::Internal)?;
    Ok(text
        .lines()
        .find(|line| line.starts_with("http"))
        .map(str::to_owned)
        .ok_or(Error::Internal)?)
}

async fn invitation_token(mailbox: &Mailbox, before: usize) -> Result<String> {
    Ok(newest_link(mailbox, before)
        .await?
        .rsplit('/')
        .next()
        .filter(|token| token.len() == 64)
        .map(str::to_owned)
        .ok_or(Error::Internal)?)
}

async fn reset_token(mailbox: &Mailbox, before: usize) -> Result<String> {
    Ok(newest_link(mailbox, before)
        .await?
        .split_once("/reset-password/")
        .and_then(|(_, rest)| rest.split('?').next())
        .map(str::to_owned)
        .ok_or(Error::Internal)?)
}

async fn raw_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<(u16, Vec<(String, String)>, String)> {
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).await?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    let raw = String::from_utf8_lossy(&bytes).into_owned();
    let (head, response_body) = raw.split_once("\r\n\r\n").ok_or("malformed HTTP")?;
    let mut lines = head.lines();
    let status_line = lines.next().ok_or("missing status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("missing status code")?
        .parse()?;
    let mut parsed_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            parsed_headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    Ok((status, parsed_headers, response_body.to_owned()))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_OPERATOR_DELETE_ISOLATION_DEMO").as_deref() != Ok("disposable") {
        return Err(Error::Invalid.into());
    }
    let pool = pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let origin = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &origin)?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let users = app.services.get::<UserService>("core/user.accounts")?;
    let persons = app.services.get::<PersonService>(bilibi_person::SERVICE)?;
    let agent_grants = app.services.get::<AgentAccess>("core/agent.grants")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let schedule = app.services.get::<Schedule>("base/schedule.store")?;
    let mailbox = Mailbox::new(mailbox_dir(), 200);

    let server = tokio::spawn(
        axum::serve(
            listener,
            bilibi_web::staff_router(app.clone())
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );

    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let mut checks = Checks::default();

    println!("== 1. provision Early Customer (1), Cas AD (2), and Platform Operator (3)");
    // Rename tenant 2 to Cas AD and provision Tenant 3 as the Platform Operator
    // workspace (intentionally giving platform_operator a higher numeric tenant_id
    // than both customer tenants so fallback cannot succeed by numeric ID order).
    let op_hash = bilibi_user::password::hash(OPERATOR_PW).await?;
    client
        .batch_execute(
            "UPDATE tenants SET name='Early Customer' WHERE id=1;
             UPDATE tenants SET name='Cas AD' WHERE id=2;
             UPDATE roles SET grant_all=true WHERE tenant_id=2 AND id=5;
             UPDATE user_identities SET email_verified_at=now() WHERE id IN (1,5);",
        )
        .await?;
    let cas_owner_person: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES(2,'cas_owner','Cas AD Owner','human','manager@other.example.test') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    client
        .execute(
            "UPDATE users SET person_id=$1,last_desk_id=100 WHERE tenant_id=2 AND id=5",
            &[&cas_owner_person],
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(2,$1,100)",
            &[&cas_owner_person],
        )
        .await?;
    let operator_tenant: i64 = client
        .query_one(
            "INSERT INTO tenants(name,status) VALUES('Platform Operator','active') RETURNING id",
            &[],
        )
        .await?
        .get(0);
    assert!(operator_tenant > CAS_AD_TENANT);
    let op_company: i64 = client
        .query_one(
            "INSERT INTO companies(tenant_id,code,name,status) VALUES($1,'platform_op','Platform Operator Sdn. Bhd.','active') RETURNING id",
            &[&operator_tenant],
        )
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO tenant_primary_companies(tenant_id,company_id) VALUES($1,$2)",
            &[&operator_tenant, &op_company],
        )
        .await?;
    grants.reconcile(db).await?;
    let op_person_raw: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES($1,'platform_op','Platform Operator','human',$2) RETURNING id",
            &[&operator_tenant, &OPERATOR_EMAIL],
        )
        .await?
        .get(0);
    let op_role: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='tenant_owner'",
            &[&operator_tenant],
        )
        .await?
        .get(0);
    let op_admin_role: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='core_admin'",
            &[&operator_tenant],
        )
        .await?
        .get(0);
    let cas_owner_role: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=2 AND code='tenant_owner'",
            &[],
        )
        .await?
        .get(0);
    let cas_admin_role: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=2 AND code='core_admin'",
            &[],
        )
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(2,5,$1),(2,5,$2) ON CONFLICT DO NOTHING",
            &[&cas_owner_role, &cas_admin_role],
        )
        .await?;
    let op_identity: i64 = client
        .query_one(
            "INSERT INTO user_identities(kind,email,password_hash,email_verified_at,last_tenant_id) VALUES('staff',$1,$2,now(),$3) RETURNING id",
            &[&OPERATOR_EMAIL, &op_hash, &operator_tenant],
        )
        .await?
        .get(0);
    let op_user: i64 = client
        .query_one(
            "INSERT INTO users(tenant_id,identity_id,person_id,name,kind,status,last_desk_id) VALUES($1,$2,$3,$4,'staff','active',$5) RETURNING id",
            &[&operator_tenant, &op_identity, &op_person_raw, &OPERATOR_NAME, &op_company],
        )
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES($1,$2,$3)",
            &[&operator_tenant, &op_person_raw, &op_company],
        )
        .await?;
    client
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES($1,$2,$3),($1,$2,$4)",
            &[&operator_tenant, &op_user, &op_role, &op_admin_role],
        )
        .await?;
    client
        .execute(
            "INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,$1) ON CONFLICT (singleton) DO UPDATE SET tenant_id=EXCLUDED.tenant_id",
            &[&operator_tenant],
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id,affiliation_settled_at) VALUES(1,'Platform Operator','Platform Operator Sdn. Bhd.','platform_op',$3,$1,$2,$4,now()) ON CONFLICT (id) DO UPDATE SET tenant_id=EXCLUDED.tenant_id,user_id=EXCLUDED.user_id,company_id=EXCLUDED.company_id,admin_email=EXCLUDED.admin_email,affiliation_settled_at=now()",
            &[&operator_tenant, &op_user, &OPERATOR_EMAIL, &op_company],
        )
        .await?;
    for capability in [
        "admin.user.invite",
        "admin.user.update",
        "admin.user.delete",
    ] {
        client
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,$1,true) ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
                &[&capability],
            )
            .await?;
    }

    // Sign in as platform operator in Tenant 3 and enroll confirmed TOTP 2FA.
    let op_home_session = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    let op_scope = app.security.guard(db, &op_home_session.token).await?;
    checks.check(
        "platform operator signs in to Tenant 3 and holds installation-owner proof",
        op_scope.tenant() == operator_tenant
            && op_scope.user() == op_user
            && prove_owner(&**client, &op_scope).await.is_ok(),
    );
    let mut op_step = now_step() - 1;
    let op_enrollment = users
        .begin_two_factor(db, &op_scope, OPERATOR_PW)
        .await
        .map_err(|e| format!("operator begin_two_factor: {e:?}"))?;
    users
        .confirm_two_factor(db, &op_scope, &totp_at(&op_enrollment.key, op_step))
        .await
        .map_err(|e| format!("operator confirm_two_factor: {e:?}"))?;

    // Sign in as Cas AD's dedicated Tenant Owner (user 5 in tenant 2) and enroll their own 2FA.
    let cas_ad_owner_login = users
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let cas_ad_owner = app.security.guard(db, &cas_ad_owner_login.token).await?;
    let cas_owner_step = now_step() - 1;
    let cas_owner_enrollment = users
        .begin_two_factor(db, &cas_ad_owner, bilibi_walkthrough_fixture::PASSWORD)
        .await
        .map_err(|e| format!("cas_ad_owner begin_two_factor: {e:?}"))?;
    users
        .confirm_two_factor(
            db,
            &cas_ad_owner,
            &totp_at(&cas_owner_enrollment.key, cas_owner_step),
        )
        .await
        .map_err(|e| format!("cas_ad_owner confirm_two_factor: {e:?}"))?;

    println!("== 2. invite platform operator into Early Customer (1) and Cas AD (2) as Core Admin");
    let early_inviter_login = users
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let early_inviter = app.security.guard(db, &early_inviter_login.token).await?;

    let before_early = mail_count(&mailbox);
    users
        .invite_member(
            db,
            &early_inviter,
            &InvitationInput {
                name: "Operator in Early".into(),
                email: OPERATOR_EMAIL.into(),
                roles: vec![],
            },
        )
        .await
        .map_err(|e| format!("early invite: {e:?}"))?;
    let early_token = invitation_token(&mailbox, before_early).await?;
    let op_early_user = users
        .accept_member_invitation(db, &op_scope, &early_token)
        .await
        .map_err(|e| format!("accept early invite: {e:?}"))?;
    checks.check(
        "operator accepted Early Customer membership",
        op_early_user > 0
            && client
                .query_opt(
                    "SELECT 1 FROM users WHERE tenant_id=$1 AND id=$2 AND identity_id=$3",
                    &[&EARLY_TENANT, &op_early_user, &op_identity],
                )
                .await?
                .is_some(),
    );

    let before_cas = mail_count(&mailbox);
    users
        .invite_member(
            db,
            &cas_ad_owner,
            &InvitationInput {
                name: "Operator in Cas AD".into(),
                email: OPERATOR_EMAIL.into(),
                roles: vec![cas_admin_role],
            },
        )
        .await
        .map_err(|e| format!("cas ad invite: {e:?}"))?;
    let cas_token = invitation_token(&mailbox, before_cas).await?;
    let op_cas_ad_user = users
        .accept_member_invitation(db, &op_scope, &cas_token)
        .await
        .map_err(|e| format!("accept cas ad invite: {e:?}"))?;
    checks.check(
        "operator accepted Cas AD Core Administrator membership on shared identity",
        op_cas_ad_user > 0
            && client
                .query_opt(
                    "SELECT 1 FROM users WHERE tenant_id=$1 AND id=$2 AND identity_id=$3",
                    &[&CAS_AD_TENANT, &op_cas_ad_user, &op_identity],
                )
                .await?
                .is_some(),
    );

    // Link a Person and desk in Cas AD so the Cas AD membership has full workplace standing.
    let cas_ad_person_raw: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES(2,'op_cas_ad','Operator Cas AD Person','human',$1) RETURNING id",
            &[&OPERATOR_EMAIL],
        )
        .await?
        .get(0);
    let cas_ad_person = PersonId::new(cas_ad_person_raw)?;
    client
        .execute(
            "UPDATE users SET person_id=$1,last_desk_id=100 WHERE tenant_id=2 AND id=$2",
            &[&cas_ad_person_raw, &op_cas_ad_user],
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(2,$1,100)",
            &[&cas_ad_person_raw],
        )
        .await?;

    // Switch a second operator browser session into Cas AD so last_tenant_id = 2 (Cas AD).
    let second_login = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    let op_cas_ad_session = match users
        .choose_tenant(
            db,
            &second_login.token,
            &second_login.csrf,
            CAS_AD_TENANT,
            &RequestInfo::default(),
        )
        .await?
    {
        TenantEntry::Entered(moved) => moved,
        _ => return Err("unexpected choose_tenant outcome".into()),
    };
    let switched_scope = app.security.guard(db, &op_cas_ad_session.token).await?;
    let last_tenant: Option<i64> = client
        .query_one(
            "SELECT last_tenant_id FROM user_identities WHERE id=$1",
            &[&op_identity],
        )
        .await?
        .get(0);
    checks.check(
        "second session switched into Cas AD and set last_tenant_id=2 while Tenant 3 session stays in Tenant 3",
        switched_scope.tenant() == CAS_AD_TENANT
            && last_tenant == Some(CAS_AD_TENANT)
            && app.security.guard(db, &op_home_session.token).await?.tenant() == operator_tenant,
    );

    println!("== 3. customer-tenant admin actions in Cas AD cannot reset 2FA, overwrite recovery links, or cross-contaminate via impersonation");
    let cas_users = list_users(
        &**client,
        &cas_ad_owner,
        &[100],
        &Options {
            search: None,
            role_ids: vec![],
            membership: None,
            reset_requested: false,
            sort: Sort::CreatedAt,
            descending: true,
            page: 1,
            page_size: 25,
        },
    )
    .await?;
    let listed_op = cas_users
        .entries
        .iter()
        .find(|entry| entry.id == op_cas_ad_user)
        .ok_or("operator missing from Cas AD /users list")?;
    checks.check(
        "Cas AD /users hides 2FA reset controls for shared platform-operator identity",
        !listed_op.can_reset && listed_op.reset_requested_at.is_none(),
    );

    let cas_step_next = next_step(cas_owner_step).await;
    let cas_owner_stepped = cas_ad_owner
        .clone()
        .presenting_step_up(&totp_at(&cas_owner_enrollment.key, cas_step_next));
    let two_factor_reset_attempt = plans
        .submit(
            db,
            &cas_owner_stepped,
            &Browser {
                app: &app,
                token: &cas_ad_owner_login.token,
            },
            &PlannedOperation {
                key: "core.user.two_factor.reset".into(),
                input: json!({"user_id": op_cas_ad_user}),
            },
        )
        .await;
    checks.check(
        "Cas AD Tenant Owner is forbidden from resetting platform operator's shared 2FA",
        matches!(
            two_factor_reset_attempt,
            Err(bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden))
        ),
    );

    // Issue a real password reset token for the operator and age created_at past 60s throttle.
    let before_op_reset = mail_count(&mailbox);
    users.request_password_reset(db, OPERATOR_EMAIL).await?;
    let _ = reset_token(&mailbox, before_op_reset).await?;
    let saved_token_hash: Vec<u8> = client
        .query_one(
            "UPDATE password_reset_tokens SET created_at=now()-interval '2 minutes' WHERE identity_id=$1 RETURNING token_hash",
            &[&op_identity],
        )
        .await?
        .get(0);
    let cas_identity_before_recovery: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=2 AND auditable_type='user_identity'",
            &[],
        )
        .await?
        .get(0);

    let send_recovery_attempt = users
        .send_password_recovery(db, &cas_ad_owner, op_cas_ad_user)
        .await;
    let after_token_hash: Vec<u8> = client
        .query_one(
            "SELECT token_hash FROM password_reset_tokens WHERE identity_id=$1",
            &[&op_identity],
        )
        .await?
        .get(0);
    let cas_identity_after_recovery: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=2 AND auditable_type='user_identity'",
            &[],
        )
        .await?
        .get(0);
    checks.check(
        "Cas AD Tenant Owner cannot send_password_recovery or overwrite operator's reset token",
        matches!(
            send_recovery_attempt,
            Err(AccountError::Access(Error::Forbidden))
        ) && saved_token_hash == after_token_hash
            && cas_identity_before_recovery == cas_identity_after_recovery,
    );

    let user_pages = app
        .services
        .get::<bilibi_base::ui::page::PageService<Scope, Error>>("core/user.pages")?;
    let detail_path = HashMap::from([("id".to_owned(), op_cas_ad_user.to_string())]);
    let empty_params = HashMap::new();
    let detail_html = user_pages
        .0
        .render(PageRequest {
            db,
            operation: "detail",
            scope: Some(&cas_ad_owner),
            path: &detail_path,
            query: &empty_params,
            body: &[],
            framed: false,
        })
        .await?
        .html;
    checks.check(
        "Cas AD /users/{id} hides Send recovery email button for shared platform-operator identity",
        !detail_html.contains("user-send-recovery") && !detail_html.contains("Send recovery email"),
    );

    // Impersonation inside Cas AD cannot switch tenants or touch shared credentials/2FA/email.
    let imp_csrf = users
        .impersonate(
            db,
            &cas_ad_owner_login.token,
            &cas_ad_owner.csrf,
            op_cas_ad_user,
            &RequestInfo::default(),
        )
        .await?;
    let imp_scope = app.security.guard(db, &cas_ad_owner_login.token).await?;
    checks.check(
        "impersonated Cas AD session cannot switch into Platform Operator tenant or mutate shared identity",
        users
            .choose_tenant(
                db,
                &cas_ad_owner_login.token,
                &imp_csrf,
                operator_tenant,
                &RequestInfo::default(),
            )
            .await
            .is_err()
            && users
                .change_password(
                    db,
                    &cas_ad_owner_login.token,
                    &imp_csrf,
                    OPERATOR_PW,
                    "hijacked-pw-1",
                )
                .await
                .is_err()
            && users
                .begin_two_factor(db, &imp_scope, OPERATOR_PW)
                .await
                .is_err()
            && users
                .update_profile(
                    db,
                    &cas_ad_owner_login.token,
                    &imp_csrf,
                    "Hijacked",
                    "hijacked@example.test",
                )
                .await
                .is_err(),
    );
    users
        .leave_impersonation(
            db,
            &cas_ad_owner_login.token,
            &imp_csrf,
            &RequestInfo::default(),
        )
        .await?;
    let cas_ad_owner = app.security.guard(db, &cas_ad_owner_login.token).await?;

    println!("== 4. Cas AD Person retirement, SCIM deactivation, and Company SSO enforcement never lock out operator sign-in or password reset");
    // (a) Retire linked Person in Cas AD while last_tenant_id = 2.
    client
        .execute(
            "UPDATE user_identities SET last_tenant_id=2 WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let cas_person_record = persons.read(db, &cas_ad_owner, cas_ad_person).await?;
    persons
        .retire(db, &cas_ad_owner, cas_ad_person, cas_person_record.version)
        .await?;
    let retired_login = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    let retired_scope = app.security.guard(db, &retired_login.token).await?;
    checks.check(
        "retiring Cas AD Person while last_tenant_id=2 falls back to Platform Operator (3), not Early Customer (1)",
        retired_scope.tenant() == operator_tenant && retired_scope.user() == op_user,
    );

    // Password reset while last_tenant_id = 2 and Cas AD Person is retired.
    client
        .execute(
            "DELETE FROM password_reset_tokens WHERE identity_id=$1",
            &[&op_identity],
        )
        .await?;
    client
        .execute(
            "UPDATE user_identities SET last_tenant_id=2 WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let before_frozen_reset = mail_count(&mailbox);
    users.request_password_reset(db, OPERATOR_EMAIL).await?;
    let frozen_reset_tok = reset_token(&mailbox, before_frozen_reset).await?;
    users
        .reset_password(db, OPERATOR_EMAIL, &frozen_reset_tok, RESET_PW)
        .await?;
    // Restore original password so subsequent checks use OPERATOR_PW.
    let temp_login = users.login(db, OPERATOR_EMAIL, RESET_PW).await?;
    users
        .change_password(
            db,
            &temp_login.token,
            &temp_login.csrf,
            RESET_PW,
            OPERATOR_PW,
        )
        .await?;
    checks.check(
        "password reset request and redemption succeed via Platform Operator (3) when Cas AD Person is retired",
        app.security.guard(db, &temp_login.token).await?.tenant() == operator_tenant,
    );
    // Restore retired_at = NULL on Cas AD Person for the next sub-checks.
    client
        .execute(
            "UPDATE persons SET retired_at=NULL WHERE tenant_id=2 AND id=$1",
            &[&cas_ad_person_raw],
        )
        .await?;

    // (b) SCIM deactivation in Cas AD while last_tenant_id = 2.
    let sso_provider: i64 = client
        .query_one(
            "INSERT INTO user_identity_providers(tenant_id,company_id,public_id,configured_by,method,enabled,enforce_sso,version) VALUES(2,100,'cas-ad-sso',$1,'oidc',true,true,1) RETURNING id",
            &[&cas_ad_owner.user()],
        )
        .await?
        .get(0);
    let cas_ad_affiliation: i64 = client
        .query_one(
            "INSERT INTO person_affiliations(tenant_id,person_id,organisation_id,title) VALUES(2,$1,100,'Core Admin') RETURNING id",
            &[&cas_ad_person_raw],
        )
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO user_scim_users(tenant_id,provider_id,resource_id,user_id,person_id,affiliation_id,document,active) VALUES(2,$1,'res-op',$2,$3,$4,'{\"userName\":\"op@cas.invalid\"}'::jsonb,false)",
            &[&sso_provider, &op_cas_ad_user, &cas_ad_person_raw, &cas_ad_affiliation],
        )
        .await?;
    client
        .execute(
            "UPDATE user_identities SET last_tenant_id=2 WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let scim_fallback_login = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    checks.check(
        "SCIM deactivation in Cas AD while last_tenant_id=2 falls back to Platform Operator (3)",
        app.security
            .guard(db, &scim_fallback_login.token)
            .await?
            .tenant()
            == operator_tenant,
    );
    client
        .execute(
            "DELETE FROM user_scim_users WHERE tenant_id=2 AND provider_id=$1",
            &[&sso_provider],
        )
        .await?;

    // (c) Company SSO enforcement in Cas AD while last_tenant_id = 2.
    client
        .execute(
            "INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) VALUES(2,$1,100,$2,'https://sso.cas-ad.test','op-sub')",
            &[&sso_provider, &op_cas_ad_user],
        )
        .await?;
    client
        .execute(
            "UPDATE user_identities SET last_tenant_id=2 WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let sso_fallback_login = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    checks.check(
        "enforcing Company SSO in Cas AD while last_tenant_id=2 skips Cas AD and signs in to Platform Operator (3)",
        app.security
            .guard(db, &sso_fallback_login.token)
            .await?
            .tenant()
            == operator_tenant,
    );
    client
        .execute(
            "DELETE FROM user_external_identities WHERE tenant_id=2 AND provider_id=$1",
            &[&sso_provider],
        )
        .await?;
    client
        .execute(
            "DELETE FROM user_identity_providers WHERE tenant_id=2 AND id=$1",
            &[&sso_provider],
        )
        .await?;

    println!("== 5. Cas AD deletes platform operator's membership while sessions, AI connections, and a 2FA reset request are active");
    // Re-establish clean sessions in Tenant 3 and Cas AD (password reset earlier ended old sessions).
    let op_home_session = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    let op_scope = app.security.guard(db, &op_home_session.token).await?;
    let to_switch = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    let op_cas_ad_session: Login = match users
        .choose_tenant(
            db,
            &to_switch.token,
            &to_switch.csrf,
            CAS_AD_TENANT,
            &RequestInfo::default(),
        )
        .await?
    {
        TenantEntry::Entered(moved) => moved,
        _ => return Err("unexpected choose_tenant".into()),
    };

    // Re-authenticate Cas AD owner (password reset only ended operator sessions, verify Cas AD owner stands).
    let cas_ad_owner = app.security.guard(db, &cas_ad_owner_login.token).await?;

    // Approve two AI Connect connections in Tenant 3 held by op_home_session:
    // one working in Tenant 3, one switched into Cas AD.
    let op_holder_id = session_id(&op_home_session.token);
    let op_person_id = PersonId::new(op_person_raw)?;
    let home_ai_id: i64 = client
        .query_one(
            "INSERT INTO core_agent_connections(tenant_id,user_id,person_id,agent_id,enabled_session_id,permission_level) VALUES($1,$2,$3,'Operator Home AI',$4,'review') RETURNING id",
            &[&operator_tenant, &op_user, &op_person_raw, &op_holder_id],
        )
        .await?
        .get(0);
    let switched_ai_id: i64 = client
        .query_one(
            "INSERT INTO core_agent_connections(tenant_id,user_id,person_id,agent_id,enabled_session_id,acting_tenant_id,acting_user_id,permission_level) VALUES($1,$2,$3,'Operator Switched AI',$4,2,$5,'review') RETURNING id",
            &[&operator_tenant, &op_user, &op_person_raw, &op_holder_id, &op_cas_ad_user],
        )
        .await?
        .get(0);
    let home_claims = AgentClaims {
        connection: home_ai_id,
        tenant: operator_tenant,
        user: op_user,
        organisation: None,
        person: Some(op_person_id),
        enabled_session: Some(op_holder_id.clone()),
    };
    let switched_claims = AgentClaims {
        connection: switched_ai_id,
        tenant: operator_tenant,
        user: op_user,
        organisation: None,
        person: Some(op_person_id),
        enabled_session: Some(op_holder_id.clone()),
    };
    checks.check(
        "before deletion: home AI seals in Tenant 3 and switched AI seals in Cas AD (2)",
        agent_grants
            .seal(db, &home_claims, "pre-home", None)
            .await?
            .tenant()
            == operator_tenant
            && agent_grants
                .seal(db, &switched_claims, "pre-cas", None)
                .await?
                .tenant()
                == CAS_AD_TENANT,
    );

    // File an open 2FA reset request while pending sign-in targets Cas AD (last_tenant_id = 2).
    client
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES
               ('step_up.policy',2,'tenant',2,'{\"core.user.sign_in\":\"on\"}'::jsonb,false),
               ('step_up.policy',$1,'tenant',$1,'{\"core.user.sign_in\":\"on\"}'::jsonb,false)
             ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
            &[&operator_tenant],
        )
        .await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "production").await?;
    client
        .execute(
            "UPDATE user_identities SET last_tenant_id=2 WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let cas_pending = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    let cas_reset_req = users
        .request_sign_in_two_factor_reset(db, &cas_pending.token, &cas_pending.csrf)
        .await?;
    checks.check(
        "open 2FA reset request recorded in Cas AD before deletion",
        cas_pending.pending && cas_reset_req.created,
    );

    // Snapshot operator identity row before Cas AD deletes op_cas_ad_user.
    let pre_identity = client
        .query_one(
            "SELECT email,password_hash,password_version,status,deleted_at IS NULL,orphaned_at IS NULL FROM user_identities WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let cas_identity_changes_before: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=2 AND auditable_type='user_identity'",
            &[],
        )
        .await?
        .get(0);

    // Cas AD Tenant Owner deletes the platform operator's Cas AD membership!
    users
        .remove_membership(db, &cas_ad_owner, op_cas_ad_user)
        .await?;

    let post_identity = client
        .query_one(
            "SELECT email,password_hash,password_version,status,deleted_at IS NULL,orphaned_at IS NULL,last_tenant_id FROM user_identities WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let cas_user_deleted: bool = client
        .query_one(
            "SELECT status='deleted' AND deleted_at IS NOT NULL FROM users WHERE tenant_id=2 AND id=$1",
            &[&op_cas_ad_user],
        )
        .await?
        .get(0);
    let cas_identity_changes_after: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=2 AND auditable_type='user_identity'",
            &[],
        )
        .await?
        .get(0);
    checks.check(
        "remove_membership deletes only Cas AD users row and leaves user_identities completely untouched",
        cas_user_deleted
            && pre_identity.get::<_, String>(0) == post_identity.get::<_, String>(0)
            && pre_identity.get::<_, String>(1) == post_identity.get::<_, String>(1)
            && pre_identity.get::<_, i64>(2) == post_identity.get::<_, i64>(2)
            && post_identity.get::<_, String>(3) == "active"
            && post_identity.get::<_, bool>(4)
            && post_identity.get::<_, bool>(5)
            && post_identity.get::<_, Option<i64>>(6) == Some(CAS_AD_TENANT)
            && cas_identity_changes_before == cas_identity_changes_after,
    );

    // Cas AD session is revoked; Platform Operator Tenant 3 session, owner proof, and home AI remain live!
    let cas_session_after = app.security.guard(db, &op_cas_ad_session.token).await;
    let op_scope_after = app.security.guard(db, &op_home_session.token).await?;
    let home_ai_after = agent_grants
        .seal(db, &home_claims, "post-home", None)
        .await?;
    let switched_ai_after = agent_grants
        .seal(db, &switched_claims, "post-cas", None)
        .await;
    let ai_revoked_count: i64 = client
        .query_one(
            "SELECT count(*) FROM core_agent_connections WHERE id=ANY($1) AND revoked_at IS NOT NULL",
            &[&vec![home_ai_id, switched_ai_id]],
        )
        .await?
        .get(0);
    checks.check(
        "Cas AD session ends while Tenant 3 session, installation-owner standing, and Tenant 3 AI connection stay live",
        cas_session_after.is_err()
            && op_scope_after.tenant() == operator_tenant
            && op_scope_after.user() == op_user
            && prove_owner(&**client, &op_scope_after).await.is_ok()
            && home_ai_after.tenant() == operator_tenant
            && matches!(switched_ai_after, Err(OAuthError::TenantUnavailable))
            && ai_revoked_count == 0,
    );

    // Open 2FA reset request in Cas AD was closed on membership removal, so operator is NOT locked out for 24h!
    let cas_open_requests: i64 = client
        .query_one(
            "SELECT count(*) FROM user_two_factor_reset_requests WHERE tenant_id=2 AND user_id=$1 AND closed_at IS NULL",
            &[&op_cas_ad_user],
        )
        .await?
        .get(0);
    let op_pending_after = users.login(db, OPERATOR_EMAIL, OPERATOR_PW).await?;
    let op_reset_req_after = users
        .request_sign_in_two_factor_reset(db, &op_pending_after.token, &op_pending_after.csrf)
        .await?;
    let pending_info = users.pending_sign_in(db, &op_pending_after.token).await?;
    let method_id = pending_info
        .methods
        .first()
        .ok_or("no enrolled 2FA method on pending sign-in")?
        .id;
    op_step = next_step(op_step).await;
    let completed_after = users
        .complete_sign_in(
            db,
            &op_pending_after.token,
            &op_pending_after.csrf,
            method_id,
            &totp_at(&op_enrollment.key, op_step),
        )
        .await?
        .ok_or("2FA code refused on complete_sign_in")?;
    let completed_scope = app.security.guard(db, &completed_after.token).await?;
    checks.check(
        "deleted Cas AD 2FA reset request closed; operator signs in with 2FA to Tenant 3 and can file fresh reset request",
        cas_open_requests == 0
            && op_reset_req_after.created
            && completed_scope.tenant() == operator_tenant,
    );
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    println!("== 6. Cas AD closed-account privacy erasure anonymises only Cas AD and leaves Platform Operator intact");
    let executor = bilibi_base::queue::Executor::from_services(
        &app.services,
        &pool,
        bilibi_base::queue::Config::default(),
    )?;
    let (stop_workers, stopped_rx) = tokio::sync::watch::channel(false);
    let worker_handle = tokio::spawn(executor.run(stopped_rx));

    // Platform operator enables the retention sweep schedule; Cas AD turns on closed-account retention.
    schedule
        .review(&mut client, &op_scope, SWEEP_SCHEDULE, true)
        .await?;
    grants
        .set_system(
            db,
            &op_scope,
            bilibi_base::schedule::PRINCIPAL,
            bilibi_base::schedule::EXECUTE,
            Some(true),
        )
        .await?;
    let [accounts_on, accounts_days, _] = setting_keys("core/user.closed_accounts");
    let cas_company = OrganisationId::new(100)?;
    {
        let mut tx = boundary
            .begin(
                &mut client,
                cas_ad_owner.mutation_context("settings.company.save"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &cas_ad_owner,
                Target::Company(cas_company),
                &accounts_days,
                json!(30),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &cas_ad_owner,
                Target::Company(cas_company),
                &accounts_on,
                json!(true),
            )
            .await?;
        tx.commit().await?;
    }
    client
        .execute(
            "UPDATE users SET deleted_at=now()-interval '45 days' WHERE tenant_id=2 AND id=$1",
            &[&op_cas_ad_user],
        )
        .await?;
    schedule
        .run_now(
            &mut client,
            &op_scope,
            SWEEP_SCHEDULE,
            jiff::Timestamp::now(),
        )
        .await?
        .map_err(|e| format!("schedule run_now refused: {e:?}"))?;
    for _ in 0..60 {
        let open: i64 = client
            .query_one(
                "SELECT count(*) FROM base_queue_jobs WHERE worker_id='base/privacy-retention-sweep' AND state NOT IN ('completed','cancelled','discarded')",
                &[],
            )
            .await?
            .get(0);
        if open == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let _ = stop_workers.send(true);
    let _ = worker_handle.await;

    let cas_erased_row = client
        .query_one(
            "SELECT name, anonymised_at IS NOT NULL FROM users WHERE tenant_id=2 AND id=$1",
            &[&op_cas_ad_user],
        )
        .await?;
    let op_intact_row = client
        .query_one(
            "SELECT u.name, u.status, u.deleted_at IS NULL, u.anonymised_at IS NULL, i.email, i.status, i.deleted_at IS NULL, i.orphaned_at IS NULL FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2",
            &[&operator_tenant, &op_user],
        )
        .await?;
    checks.check(
        "Cas AD retention sweep erases Cas AD membership to [erased] while Tenant 3 membership and shared identity stay intact",
        cas_erased_row.get::<_, String>(0) == "[erased]"
            && cas_erased_row.get::<_, bool>(1)
            && op_intact_row.get::<_, String>(0) == OPERATOR_NAME
            && op_intact_row.get::<_, String>(1) == "active"
            && op_intact_row.get::<_, bool>(2)
            && op_intact_row.get::<_, bool>(3)
            && op_intact_row.get::<_, String>(4) == OPERATOR_EMAIL
            && op_intact_row.get::<_, String>(5) == "active"
            && op_intact_row.get::<_, bool>(6)
            && op_intact_row.get::<_, bool>(7),
    );

    println!("== 7. HTTP /login with stale bilibi_tenant_entry=2 cookie and deleted last_tenant_id=2 recovers cleanly into Tenant 3");
    client
        .execute(
            "UPDATE user_identities SET last_tenant_id=2 WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let (get_status, get_headers, get_body) = raw_http(
        addr,
        "GET",
        "/login",
        &[("Cookie", "bilibi_tenant_entry=2")],
        "",
    )
    .await?;
    let get_cleared_cookie = get_headers.iter().any(|(k, v)| {
        k == "set-cookie" && v.starts_with("bilibi_tenant_entry=;") && v.contains("Max-Age=0")
    });
    checks.check(
        "GET /login while signed out ignores and clears stale bilibi_tenant_entry cookie",
        get_status == 200 && get_cleared_cookie && !get_body.contains("Cancel workspace switch"),
    );

    let form_body = format!(
        "login%5Bemail%5D={}&login%5Bpassword%5D={}",
        OPERATOR_EMAIL.replace('@', "%40"),
        OPERATOR_PW
    );
    let (post_status, post_headers, _) = raw_http(
        addr,
        "POST",
        "/login",
        &[
            ("Origin", &origin),
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Cookie", "bilibi_tenant_entry=2"),
        ],
        &form_body,
    )
    .await?;
    let post_cleared_entry = post_headers.iter().any(|(k, v)| {
        k == "set-cookie" && v.starts_with("bilibi_tenant_entry=;") && v.contains("Max-Age=0")
    });
    let session_cookie = post_headers
        .iter()
        .find_map(|(k, v)| {
            (k == "set-cookie").then(|| {
                v.strip_prefix("__Host-bilibi_session=")
                    .and_then(|rest| rest.split(';').next())
                    .filter(|val| !val.is_empty())
                    .map(str::to_owned)
            })?
        })
        .ok_or("POST /login did not issue __Host-bilibi_session")?;
    let http_scope = app.security.guard(db, &session_cookie).await?;
    let updated_last_tenant: Option<i64> = client
        .query_one(
            "SELECT last_tenant_id FROM user_identities WHERE id=$1",
            &[&op_identity],
        )
        .await?
        .get(0);
    checks.check(
        "POST /login with stale bilibi_tenant_entry=2 admits Platform Operator into Tenant 3 and updates last_tenant_id=3",
        post_status == 303
            && post_cleared_entry
            && http_scope.tenant() == operator_tenant
            && updated_last_tenant == Some(operator_tenant),
    );

    println!("== 8. server recovery commands attribute audit and notices to Platform Operator (3), never erased Cas AD (2)");
    client
        .execute(
            "UPDATE user_identities SET last_tenant_id=2 WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let before_recover_mail = mail_count(&mailbox);
    let recovered = users
        .recover_identity_email(db, OPERATOR_EMAIL, RECOVERED_EMAIL)
        .await?;
    let recover_mail = newest_mail(&mailbox, before_recover_mail).await?;
    let cas_recover_audits: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=2 AND event='user.identity.email_recovered'",
            &[],
        )
        .await?
        .get(0);
    let op_recover_audits: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=$1 AND event='user.identity.email_recovered'",
            &[&operator_tenant],
        )
        .await?
        .get(0);
    checks.check(
        "recover_identity_email audits in Tenant 3 (never Cas AD) and addresses mail to real operator name (never [erased])",
        recovered == IdentityRecovery::Recovered
            && cas_recover_audits == 0
            && op_recover_audits == 1
            && recover_mail
                .to
                .iter()
                .all(|addr| addr.name.as_deref() == Some(OPERATOR_NAME)),
    );

    client
        .execute(
            "UPDATE user_identities SET last_tenant_id=2 WHERE id=$1",
            &[&op_identity],
        )
        .await?;
    let cli_reset = users.reset_two_factor_by_email(db, RECOVERED_EMAIL).await?;
    let cas_2fa_audits: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=2 AND event='user.two_factor.reset'",
            &[],
        )
        .await?
        .get(0);
    let op_2fa_audits: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=$1 AND event='user.two_factor.reset'",
            &[&operator_tenant],
        )
        .await?
        .get(0);
    checks.check(
        "reset_two_factor_by_email audits in Tenant 3 and never leaks into Cas AD",
        cli_reset == TwoFactorEmailReset::Reset && cas_2fa_audits == 0 && op_2fa_audits == 1,
    );

    server.abort();
    checks.finish()
}
