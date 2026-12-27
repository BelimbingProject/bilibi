//! The one-company tenant has no bulk picker in the header. Its missing
//! desks must still be visible and fixable without a contact or a dialog.
use super::{users_page, Error, Pages};
use bilibi_agent_api::page::PageContracts;
use serde_json::json;
use tokio_postgres::Client;

pub(super) async fn verify(
    db: &mut bilibi_database::Db,
    sql: &Client,
    pages: &Pages,
    contracts: &PageContracts,
    app: &bilibi_web::App,
    token: &str,
) -> Result<(), Error> {
    sql.batch_execute(
        "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE
         SELECT n,kind,concat('repair-',n,'@example.test'),password_hash,2
         FROM user_identities CROSS JOIN generate_series(930,932) n WHERE id=4;
         INSERT INTO users(id,tenant_id,identity_id,name,status) VALUES
         (930,2,930,'Repair Alpha','active'),(931,2,931,'Repair Beta','active'),
         (932,2,932,'Repair Disabled','disabled');"
    ).await?;
    let scope = &app.security.guard(db, token).await?;
    let filter = json!({"without_desk":true,"search":"Repair "});
    let result = contracts
        .read(db, scope, "core.user.desk.list", &filter)
        .await?;
    let entries = result["result"].as_array().ok_or("missing desk list")?;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["user_id"], 930);
    assert_eq!(entries[1]["user_id"], 931);
    let html = users_page(
        db,
        pages,
        contracts,
        scope,
        token,
        &[json!({"type":"filters","filters[resetRequested]":"without_desk"})],
    )
    .await?;
    assert!(html.contains("Repair Alpha") && html.contains("Repair Beta"));
    assert!(!html.contains("Repair Disabled") && !html.contains("One Click Staff"));
    assert!(html.contains("users-missing-desks") && html.contains("100:930"));
    assert!(!html.contains("users-open-add-desks"));
    assert!(html.contains("Add my desk in"));
    let repaired = users_page(
        db,
        pages,
        contracts,
        scope,
        token,
        &[json!({"type":"repair_desk","key":"100:all"})],
    )
    .await?;
    assert!(
        repaired.contains("1 user now has a desk")
            && repaired.contains("2 active users have no desk")
    );
    let scope = &app.security.guard(db, token).await?;
    let html = users_page(
        db,
        pages,
        contracts,
        scope,
        token,
        &[json!({"type":"repair_desk","key":"100:all"})],
    )
    .await?;
    assert!(html.contains("now have a desk in"));
    let assigned: Vec<i64> = sql.query_one(
        "SELECT ARRAY(SELECT d.user_id FROM user_desks d JOIN users u ON u.id=d.user_id AND u.tenant_id=d.tenant_id
        WHERE d.tenant_id=2 AND d.company_id=100 AND u.person_id IS NULL AND d.user_id BETWEEN 930 AND 932 ORDER BY d.user_id)", &[]
    ).await?.get(0);
    assert_eq!(assigned, [930, 931]);
    let result = contracts
        .read(db, scope, "core.user.desk.list", &filter)
        .await?;
    assert_eq!(result["result"], json!([]));
    println!(
        "PASS: Users and the AI filter agree and the one-click repair seats only active staff"
    );
    Ok(())
}
