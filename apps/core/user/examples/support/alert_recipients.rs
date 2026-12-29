//! Look up, review and alert one account among colleagues with the same name.
use super::*;

pub(super) async fn run(
    db: &mut Db,
    contracts: &PageContracts,
    plans: &Plans,
    colleague_agent: &Agent<'_>,
    checker: &tokio_postgres::Client,
) -> Result<()> {
    let staff = colleague_agent.request(None).scope(db).await?;
    let own_matches = contracts
        .read(db, &staff, COLLEAGUES, &json!({"name":"Contractor"}))
        .await?;
    let self_alert = [PlannedOperation {
        key: ALERT_COLLEAGUE.into(),
        input: json!({"user_id":staff.user(),"title":"Visitor at reception"}),
    }];
    let request = colleague_agent.request(None);
    let review = plans.preview(db, &request, &self_alert).await?;
    ensure(
        own_matches["result"]["colleagues"] == json!([])
            && review["valid"] == false
            && review["results"][0].to_string().contains(ALERT_ME)
            && plans
                .commit(db, &staff, &request, &self_alert)
                .await
                .is_err(),
        "colleague alerts exclude the sender and point to Alert me",
    )?;

    // Namesakes straddle the page boundary and have no desks or delivery channels.
    checker.batch_execute(
        "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE
         SELECT 100+n,'staff','sam'||n||'@example.test','x',1 FROM generate_series(1,21) n;
         INSERT INTO users(id,tenant_id,identity_id,name) SELECT 100+n,1,100+n,'Sam Lee' FROM generate_series(1,21) n",
    ).await?;
    let first = contracts
        .read(db, &staff, COLLEAGUES, &json!({"name":"sam lee"}))
        .await?;
    let first = &first["result"];
    ensure(
        first["colleagues"]
            .as_array()
            .is_some_and(|rows| rows.len() == 20)
            && first["colleagues"][19]["label"] == "Sam Lee (account #120)"
            && first["next_page"] == 2,
        "a name search offers the next page of accounts",
    )?;
    let last = contracts
        .read(
            db,
            &staff,
            COLLEAGUES,
            &json!({"name":"sam lee","page":first["next_page"]}),
        )
        .await?;
    let last = &last["result"];
    let label = "Sam Lee (account #121)";
    ensure(
        last["colleagues"] == json!([{"name":"Sam Lee","label":label,"user_id":121}])
            && last["next_page"].is_null(),
        "the last namesake is identifiable without an email address",
    )?;
    let alert = [PlannedOperation {
        key: ALERT_COLLEAGUE.into(),
        input: json!({"user_id":last["colleagues"][0]["user_id"],"title":"Visitor at reception"}),
    }];
    let review = plans
        .preview(db, &colleague_agent.request(None), &alert)
        .await?;
    let preview = &review["results"][0]["preview"]["result"];
    ensure(
        preview["to"] == label
            && preview["summary"]
                .as_str()
                .is_some_and(|s| s.contains(label)),
        "the review identifies the selected account",
    )?;
    let request = colleague_agent.request(None);
    let committing = request.scope(db).await?;
    let saved = plans.commit(db, &committing, &request, &alert).await?;
    let receipt = &saved["results"][0]["result"]["result"];
    let rows = checker.query(
        "SELECT user_id FROM notifications WHERE tenant_id=1 AND sent_by=$1 AND title='Kim Contractor: Visitor at reception'",
        &[&staff.user()],
    ).await?;
    ensure(
        receipt["added"] == true
            && receipt["to"] == label
            && receipt["summary"] == format!("Recorded a notification for {label}.")
            && rows.len() == 1
            && rows[0].get::<_, i64>(0) == 121,
        "only the selected namesake has a notification and the receipt confirms that entry",
    )?;
    Ok(())
}

/// Moving from the picker into the title dismisses only the picker.
pub(super) async fn draft(db: &mut Db, app: &bilibi_web::App, sender: &Account) -> Result<()> {
    let page = app
        .services
        .get::<PageService<Scope, Error>>("core/user.pages")?;
    let mut live = page
        .0
        .mount(PageRequest {
            db,
            operation: "notifications",
            scope: Some(&sender.scope),
            path: &Default::default(),
            query: &Default::default(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("mounted notifications page")?;
    for event in [
        json!({"type":"open_alert"}),
        json!({"type":"cancel_recipient"}),
        json!({"type":"send_alert","title":"Late delivery","details":"Due on Friday","path":"/activities"}),
    ] {
        let reply = live
            .update(LiveRequest {
                db,
                scope: &sender.scope,
                credential: &sender.token,
                input: LiveInput::Event(&event),
            })
            .await?;
        ensure(reply.html.contains("alert-dialog"), "the alert stays open")?;
        if event["type"] == "send_alert" {
            ensure(
                [
                    "Choose a colleague.",
                    "Late delivery",
                    "Due on Friday",
                    "value=\"/activities\"",
                ]
                .iter()
                .all(|text| reply.html.contains(*text)),
                "a missing recipient leaves all three alert fields intact",
            )?;
        }
    }
    Ok(())
}
