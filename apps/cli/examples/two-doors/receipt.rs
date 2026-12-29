//! Follow an HTTP-only draft through the standalone review page's own bridge.
use super::{Checks, Cli, Db, Outcome, Scope};
use bilibi_base::ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::json;
use std::collections::HashMap;

pub(super) async fn check(
    db: &mut Db,
    app: &bilibi_web::App,
    admin: &Scope,
    cli: &mut Cli,
    checks: &mut Checks,
    id: &str,
) -> Outcome {
    let (open, exit) = cli.text(&["review-status", id]).await;
    checks.expect(
        "an open review gives the CLI a read-only next step",
        exit == 0
            && open.contains("status: open")
            && open.contains(&format!("review-status {id} --wait 25"))
            && !open.contains("Scheduled Supplier"),
        open,
    );

    let pages = app
        .services
        .get::<PageService<Scope, bilibi_database::Error>>("core/agent.pages")?;
    let mut page = pages
        .0
        .mount(PageRequest {
            db,
            operation: "review",
            scope: Some(admin),
            path: &HashMap::from([("review".into(), id.into())]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("review page did not mount")?;
    let mut receipt = json!(null);
    for (name, arguments) in [
        (
            "commit",
            json!({"review_id":id, "review_rows":[0], "operations":[
                {"key":"core.company.create","input":{"name":"Receipt Orchard Trading","status":"active"}}
            ]}),
        ),
        (
            "review_outcome",
            json!({"review_id":id,"status":"saved",
            "outcome":{"final_rows":[0],"total":1,"excluded":0}}),
        ),
        ("review_status", json!({"review_id":id})),
    ] {
        let message = json!({"jsonrpc":"2.0","id":name,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        let reply = page
            .update(LiveRequest {
                db,
                scope: admin,
                credential: "walkthrough",
                input: LiveInput::Event(&json!({"type":"app-frame","bridge":message.to_string()})),
            })
            .await?;
        let (_, event) = reply.events.first().ok_or("missing review frame reply")?;
        let result = &event["message"]["result"];
        receipt = result["structuredContent"].clone();
        checks.expect(name, result["isError"] == false, &receipt);
    }

    for wait in ["25", "0"] {
        let (answer, exit) = cli.json(&["review-status", id, "--wait", wait]).await?;
        checks.expect(
            "the CLI reads the same edited receipt and company link without another save",
            exit == 0
                && answer["status"] == "edited_and_saved"
                && answer["review_id"] == id
                && answer["saved_rows"] == json!([0])
                && answer["links"][0]["path"]
                    .as_str()
                    .is_some_and(|p| p.starts_with("/companies/"))
                && answer["next"].is_string()
                && !answer.to_string().contains("Receipt Orchard")
                && receipt
                    .as_object()
                    .is_some_and(|fields| fields.iter().all(|(k, v)| answer.get(k) == Some(v))),
            &answer,
        );
    }
    Ok(())
}
