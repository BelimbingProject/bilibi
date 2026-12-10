//! A missing desk is not a grant and not a refusal.
//!
//! A role reaches the tenant's operating companies. A trading partner, another
//! tenant's company, a soft-deleted company and company 0 do not. A browser
//! session still has to satisfy a company that enforces SSO.
use bilibi_database::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn exchange(address: &str, token: &str, path: &str) -> Result<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nCookie: {}={token}\r\nAccept: text/html\r\nConnection: close\r\n\r\n",
        bilibi_web::STAFF_COOKIE
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("no response head")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or("no response status")?;
    Ok((status, body.to_owned()))
}

fn require(ok: bool, detail: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(detail.into().into())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_OPERATING_COMPANY").as_deref() != Ok("disposable") {
        return Err("set BILIBI_OPERATING_COMPANY=disposable for this walkthrough".into());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &format!("http://{address}"))?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let key = "admin.import.view";
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT 91, kind, 'one-company@example.test', password_hash, last_tenant_id FROM user_identities WHERE id = 4",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(91,1,91,'One company')",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT 92, kind, 'tenant-wide@example.test', password_hash, last_tenant_id FROM user_identities WHERE id = 4",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(92,1,92,'Tenant wide')",
                &[],
            )
            .await?;
        let role: i64 = client
            .query_one(
                "INSERT INTO roles(tenant_id,name,code,is_system,grant_all,description) VALUES(1,'One company','one-company',false,false,'') RETURNING id",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,$1,$2)",
                &[&role, &key],
            )
            .await?;
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(1,91,$1,2)",
                &[&role],
            )
            .await?;
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1, 92, id FROM roles WHERE tenant_id = 1 AND grant_all AND name = 'admin'",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO companies(id,tenant_id,name,code,status) VALUES(9001,1,'Walkthrough partner','wt_partner','active'),(9002,1,'Walkthrough deleted','wt_deleted','active')",
                &[],
            )
            .await?;
        client
            .execute(
                "UPDATE companies SET deleted_at = now() WHERE tenant_id = 1 AND id = 9002",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) SELECT 1, 1, 9001, id FROM company_relationship_roles WHERE tenant_id = 1 AND code = 'customer'",
                &[],
            )
            .await?;
    }
    let password = bilibi_walkthrough_fixture::PASSWORD;
    let one = app
        .user
        .login(db, "one-company@example.test", password)
        .await?
        .token;
    let wide = app
        .user
        .login(db, "tenant-wide@example.test", password)
        .await?
        .token;
    let client = db.get().await?;
    let one_scope = app.security.sessions.check(&**client, &one).await?;
    let wide_scope = app.security.sessions.check(&**client, &wide).await?;
    require(
        one_scope.current_company().is_none() && wide_scope.current_company().is_none(),
        "neither account has a desk",
    )?;
    let one_companies = bilibi_company::work_companies(&**client, &one_scope, &[key]).await?;
    require(
        one_companies.len() == 1 && one_companies[0].id.get() == 2,
        format!("one-company role reaches {one_companies:?}"),
    )?;
    require(
        bilibi_company::authorize_work_target(&**client, &one_scope, 2, key)
            .await
            .is_ok(),
        "the one-company role can work in its company with no desk",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &one_scope, 1, key).await,
            Err(Error::Forbidden)
        ),
        "the one-company role does not reach another operating company",
    )?;
    let wide_companies = bilibi_company::work_companies(&**client, &wide_scope, &[key]).await?;
    require(
        wide_companies.iter().any(|company| company.id.get() == 1)
            && wide_companies.iter().any(|company| company.id.get() == 2)
            && wide_companies
                .iter()
                .all(|company| company.id.get() != 9001),
        "a tenant-wide role reaches operating companies and not the trading partner",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 9001, key).await,
            Err(Error::Forbidden)
        ),
        "a trading partner is refused",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 100, key).await,
            Err(Error::NotFound)
        ),
        "another tenant's company is not found",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 9002, key).await,
            Err(Error::NotFound)
        ),
        "a soft-deleted company is not found",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 0, key).await,
            Err(Error::Invalid)
        ),
        "company 0 is invalid",
    )?;
    let provider: i64 = client
        .query_one(
            "INSERT INTO user_identity_providers(tenant_id,company_id,public_id,configured_by,method,enabled,enforce_sso) VALUES(1,2,'wt-sso',92,'oidc',true,true) RETURNING id",
            &[],
        )
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) VALUES(1,$1,2,92,'https://example.test','wide')",
            &[&provider],
        )
        .await?;
    let company = bilibi_party_ids::OrganisationId::new(2)?;
    let hash = b"walkthrough-session".to_vec();
    let refused = bilibi_tenancy::enforce_sso(&**client, &wide_scope, company, &hash).await?;
    require(
        !refused,
        "enforce_sso refuses a session the provider does not know",
    )?;
    if wide_scope.browser_session_fingerprint().is_some() {
        require(
            matches!(
                bilibi_company::authorize_work_target(&**client, &wide_scope, 2, key).await,
                Err(Error::Forbidden)
            ),
            "a browser session is refused when the company enforces SSO",
        )?;
    }
    client
        .execute(
            "INSERT INTO user_external_sessions(tenant_id,provider_id,user_id,subject,session_hash) VALUES(1,$1,92,'wide',$2)",
            &[&provider, &hash],
        )
        .await?;
    let allowed = bilibi_tenancy::enforce_sso(&**client, &wide_scope, company, &hash).await?;
    require(allowed, "enforce_sso allows the provider's session")?;
    db.release();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let (status, html) = exchange(&address, &one, "/imports").await?;
    require(
        status != 403
            && html.contains("id=\"app-sidebar\"")
            && !html.contains("id=\"error-forbidden\""),
        format!("a one-company role with no desk was refused at /imports ({status})"),
    )?;
    println!(
        "operating companies: no desk, one company, tenant-wide, partner, other tenant, deleted, company 0, sso"
    );
    Ok(())
}
