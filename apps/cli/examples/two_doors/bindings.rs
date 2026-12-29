use super::{mcp, Cli, Db, Outcome};
use serde_json::{json, Value};

#[path = "rate.rs"]
mod rate;
use rate::KEY;

async fn state(db: &Db) -> Outcome<(i64, i64)> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT value,version FROM base_agent_api_reference WHERE tenant_id=1",
            &[],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

pub(super) async fn prove(
    db: &Db,
    cli: &mut Cli,
    addr: &str,
    token: &str,
    viewer: &str,
) -> Outcome {
    db.get()
        .await?
        .execute(
            "INSERT INTO base_agent_api_reference(tenant_id,value,version) VALUES(1,10,1)",
            &[],
        )
        .await?;
    let (denied, failed) = mcp(
        addr,
        viewer,
        "plan",
        json!({"operations":[{"key":KEY,"input":{"rate":20}}]}),
    )
    .await?;
    assert!(failed || denied["valid"] == false);
    assert!(denied["results"][0].get("preview").is_none());
    assert_eq!(state(db).await?, (10, 1));
    println!("ok   a viewer cannot see or change the hourly rate through a plan");

    let (first, _) = cli.json(&["plan", KEY, "rate=20"]).await?;
    assert_eq!(first["operations"][0]["input"], json!({"rate":20}));
    assert_eq!(
        first["results"][0]["preview"]["result"],
        json!({"current_rate":10,"new_rate":20})
    );
    let reference = first["ref"].as_str().ok_or("no CLI plan")?;
    assert_eq!(cli.json(&["commit", reference]).await?.1, 0);
    assert_eq!(state(db).await?, (20, 2));
    println!("ok   CLI saves the reviewed rate without asking for a version");

    let (stale, _) = cli.json(&["plan", KEY, "rate=25"]).await?;
    let operations = json!([{"key":KEY,"input":{"rate":30}},{"key":KEY,"input":{"rate":40}}]);
    let (plan, failed) = mcp(addr, token, "plan", json!({"operations":operations})).await?;
    assert!(!failed && plan["valid"] == true && plan["operations"] == operations);
    assert_eq!(plan["results"][1]["preview"]["result"]["current_rate"], 30);
    assert_eq!(state(db).await?, (20, 2));
    let commit = json!({"operations":operations,"request_key":plan["request_key"]});
    assert!(!mcp(addr, token, "commit", commit.clone()).await?.1);
    assert_eq!(
        mcp(addr, token, "commit", commit).await?.0["replayed"],
        true
    );
    assert_eq!(state(db).await?, (40, 4));
    let (refused, exit) = cli
        .json(&["commit", stale["ref"].as_str().ok_or("missing stale ref")?])
        .await?;
    assert_eq!(exit, 1);
    assert_eq!(refused["code"], "PLAN_REJECTED");
    println!("ok   repeated MCP steps use separate versions and a stale CLI review stops");

    let (forged, failed) = mcp(
        addr,
        token,
        "plan",
        json!({"operations":[{"key":KEY,"input":{"rate":60,"expected":{"rate":40,"version":4}}}]}),
    )
    .await?;
    assert!(failed || forged["valid"] == false);

    let (described, failed) = mcp(addr, token, "describe", json!({"key":KEY})).await?;
    assert!(!failed && described["input"]["properties"]["rate"].is_object());
    assert!(described["accepts_links"].is_null());
    let (card, failed) = mcp(
        addr,
        token,
        "review_entries",
        json!({"key":KEY,"entries":[{"rate":60},{"rate":60}]}),
    )
    .await?;
    assert!(!failed && card["review_id"].is_string());
    let fields = &card["operation"]["input"]["properties"];
    assert!(fields["rate"].is_object() && fields.get("expected").is_none());
    assert!(card["operation"]["accepts_links"].is_null());
    let mut rowless = json!({"review_id":card["review_id"],
        "operations":[{"key":KEY,"input":{"rate":60}}]});
    let (refused, failed) = mcp(addr, token, "plan", rowless.clone()).await?;
    assert!(failed && refused.get("submission").is_none());
    let mut request = rowless.clone();
    request["review_rows"] = json!([0]);
    let mut out_of_range = request.clone();
    out_of_range["review_rows"] = json!([2]);
    let mut duplicate = request.clone();
    duplicate["review_rows"] = json!([0, 0]);
    duplicate["operations"] = json!([request["operations"][0], request["operations"][0]]);
    for args in [out_of_range, duplicate] {
        let (refused, failed) = mcp(addr, token, "plan", args).await?;
        assert!(failed && refused.get("submission").is_none());
    }
    let check = async || -> Outcome<(Value, Value)> {
        let (checked, failed) = mcp(addr, token, "plan", request.clone()).await?;
        assert!(!failed && checked["valid"] == true && checked["submission"]["check"].is_string());
        assert_eq!(checked["submission"]["rows"], json!([0]));
        let mut commit = request.clone();
        commit["review_check"] = checked["submission"]["check"].clone();
        Ok((commit, checked["submission"].clone()))
    };
    let (old_card, old_submission) = check().await?;
    let (pending, _) = mcp(addr, token, "plan", json!({"operations":operations})).await?;
    let stale_request = json!({"operations":operations,"request_key":pending["request_key"]});
    let (edit, _) = cli.json(&["plan", KEY, "rate=50"]).await?;
    assert_eq!(
        cli.json(&["commit", edit["ref"].as_str().ok_or("no intervening plan")?])
            .await?
            .1,
        0
    );
    let (current_card, submission) = check().await?;
    let (rechecked, _) = mcp(addr, token, "plan", stale_request.clone()).await?;
    assert_eq!(rechecked["valid"], false);
    for args in [old_card, stale_request] {
        let (refusal, failed) = mcp(addr, token, "commit", args).await?;
        assert!(failed && refusal["error"] == "plan_rejected");
        assert_eq!(refusal["results"][0]["valid"], false);
    }
    assert_eq!(state(db).await?, (50, 5));
    println!("ok   a changed rate stops both the original plan and the older card");

    let mut edited = current_card.clone();
    edited["operations"][0]["input"]["rate"] = json!(70);
    let mut moved = current_card.clone();
    moved["review_rows"] = json!([1]);
    rowless["review_check"] = current_card["review_check"].clone();
    for args in [request.clone(), edited, moved, rowless] {
        assert!(mcp(addr, token, "commit", args).await?.1);
    }
    assert_eq!(state(db).await?, (50, 5));
    let (status, failed) = mcp(
        addr,
        token,
        "review_status",
        json!({"review_id":card["review_id"]}),
    )
    .await?;
    assert!(!failed && status["saved_rows"] == json!([]));
    assert!(!mcp(addr, token, "commit", current_card.clone()).await?.1);
    assert_eq!(
        mcp(addr, token, "commit", current_card).await?.0["replayed"],
        true
    );
    assert_eq!(state(db).await?, (60, 6));
    let (refused, failed) = mcp(addr, token, "plan", request).await?;
    assert!(failed && refused.get("submission").is_none());
    let outcome = |proof: Value| {
        json!({"review_id":card["review_id"],"status":"uncertain",
        "outcome":{"final_rows":[0],"total":2,"excluded":1,"submission":proof}})
    };
    let (other, _) = mcp(addr, token, "review_outcome", outcome(old_submission)).await?;
    assert_eq!(other["stale_submission"], true);
    let (saved, failed) = mcp(addr, token, "review_outcome", outcome(submission)).await?;
    assert!(!failed && saved["status"] == "edited_and_saved" && saved["saved_rows"] == json!([0]));
    println!("ok   only the checked card batch saves and recovers its own lost reply");
    Ok(())
}
