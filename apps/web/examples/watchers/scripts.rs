//! Run with the watcher_cases fixture mounted and --scripts on a disposable database.
use super::{check, Proof, DELIVER, DELIVERY_PRINCIPAL, OPENED, WATCHER_CAPABILITIES};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use serde_json::{json, Value};
use std::time::Duration;

// A retry can be scheduled beyond the queue's short readiness window.
async fn wait_for_terminal_run(db: &Db, proof: &Proof, case: i64, watcher: i64) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if proof.receipts(db, case).await?.iter().any(|receipt| {
                receipt.0 == watcher && !matches!(receipt.1.as_str(), "queued" | "matched")
            }) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| {
        println!("Timed out waiting for watcher {watcher} on case {case}");
        Error::Internal
    })?
}

pub(super) async fn walkthrough(db: &mut Db, proof: &Proof) -> Result<()> {
    let one = &proof.one;
    // This proof exercises script outcomes under CI load, including database
    // operations within the script budget. The infinite loop still times out.
    proof
        .setting(db, one, "watchers.script_milliseconds", json!(1000))
        .await?;
    proof
        .grant(db, one, DELIVERY_PRINCIPAL, DELIVER, Some(true))
        .await?;
    for key in WATCHER_CAPABILITIES
        .into_iter()
        .chain(["watchers.script.execute"])
    {
        proof.grant(db, one, "watchers", key, Some(true)).await?;
    }
    proof
        .setting(db, one, "watchers.script_heap_mib", json!(1))
        .await?;
    let foreign = proof
        .open(
            db,
            &proof.two,
            100,
            "Separate company's case",
            "normal",
            "10",
        )
        .await?;
    let foreign_target = format!("return [{{operation:'watcher_cases.cases.route',input:{{queue:'priority',case_id:{foreign}}}}}];");
    let call = json!({"operation":"watcher_cases.cases.route","input":{"queue":"priority"}});
    let foreign_call = json!({"operation":"watcher_cases.cases.route","input":{"queue":"priority","case_id":foreign}});
    let review = proof
        .review(
            db,
            one,
            "base.watchers.draft",
            json!({
                "name":"Declare a foreign subject", "watch":OPENED, "do":[{"script":{
                    "name":"Foreign subject", "source":foreign_target, "fields":[],
                    "calls":[foreign_call], "examples":[{"facts":{},"expect":[foreign_call]}]
                }}]
            }),
        )
        .await;
    check(
        review["valid"] == false
            && review["error"]["code"] == "invalid_input"
            && review["error"]["fields"]["do.0.input"][0]
                == "case_id is the trigger's record; leave it out",
        "the draft contract refuses a foreign subject even when declared",
    );
    let configuration = proof.open(db, one, 1, "priority", "normal", "10").await?;
    let lookup =
        json!({"operation":"watcher_cases.cases.lookup","input":{"case_id":configuration}});
    let lookup_reply = json!({"operation":"watcher_cases.cases.lookup","input":{"case_id":configuration},"reply":{"title":"priority","queue":null}});
    let (lookup_id, lookup_version) = proof
        .draft(db,
            one,
            json!({"name":"Route from a lookup","watch":OPENED,"do":[{"script":{
                "name":"Lookup route","fields":["priority"],"lookups":[lookup],"calls":[call],
                "source":format!("if (facts.priority !== 'urgent') return []; const target=lookup('watcher_cases.cases.lookup',{{case_id:{configuration}}}); return [{{operation:'watcher_cases.cases.route',input:{{queue:target.title}}}}];"),
                "examples":[
                    {"facts":{"priority":"normal"},"lookup_fixtures":[lookup_reply],"expect":[]},
                    {"facts":{"priority":"urgent"},"lookup_fixtures":[lookup_reply],"expect":[call]}
                ]
            }}]}),
        )
        .await?;
    proof
        .approve(db, one, lookup_id, lookup_version)
        .await
        .map_err(|_| Error::Invalid)?;
    let looked_up = proof
        .open(db, one, 1, "Lookup-driven case", "urgent", "10")
        .await?;
    wait_for_terminal_run(db, proof, looked_up, lookup_id).await?;
    let looked_up_state = proof.case(db, looked_up).await?;
    if looked_up_state.0.as_deref() != Some("priority") {
        proof.show(db, looked_up).await?;
        println!("     lookup-driven case state: {looked_up_state:?}");
    }
    check(
        looked_up_state.0.as_deref() == Some("priority"),
        "the script uses an approved read-contract reply",
    );
    let (same_lookup_id, replacement_version) = proof
        .draft(db,
            one,
            json!({"watcher_id":lookup_id,"name":"Route without a lookup","watch":OPENED,"do":[{"script":{
                "name":"Direct route","fields":["priority"],"calls":[call],
                "source":"if (facts.priority !== 'urgent') return []; return [{operation:'watcher_cases.cases.route',input:{queue:'priority'}}];",
                "examples":[{"facts":{"priority":"normal"},"expect":[]},{"facts":{"priority":"urgent"},"expect":[call]}]
            }}]}),
        )
        .await?;
    proof
        .approve(db, one, same_lookup_id, replacement_version)
        .await
        .map_err(|_| Error::Invalid)?;
    proof
        .grant(db, one, "watchers", "watcher-cases.case.view", Some(false))
        .await?;
    let refused_restore = proof.restore(db, one, lookup_id, lookup_version).await;
    let client = db.get().await?;
    let active_number: i32 = client
        .query_one(
            "SELECT v.number FROM base_watchers w JOIN base_watcher_versions v ON v.tenant_id=w.tenant_id AND v.id=w.active_version_id WHERE w.tenant_id=$1 AND w.id=$2",
            &[&one.tenant(), &lookup_id],
        )
        .await?
        .get(0);
    db.release();
    check(
        refused_restore.is_err() && active_number == replacement_version as i32,
        "restore refuses a missing live lookup grant and leaves the active version unchanged",
    );
    proof
        .grant(db, one, "watchers", "watcher-cases.case.view", Some(true))
        .await?;
    proof
        .restore(db, one, lookup_id, lookup_version)
        .await
        .map_err(|_| Error::Invalid)?;
    proof
        .switch(db, one, lookup_id, false)
        .await
        .map_err(|_| Error::Invalid)?;
    let switched_off_target = proof
        .open(db, one, 1, "Switched-off person run", "urgent", "10")
        .await?;
    let switched_off_input = json!({"watcher_id":lookup_id,"version":lookup_version,"script":1,"subject":switched_off_target.to_string()});
    let switched_off_preview = proof
        .review(
            db,
            one,
            "base.watchers.script.run",
            switched_off_input.clone(),
        )
        .await;
    let switched_off_commit = proof
        .write(db, one, "base.watchers.script.run", switched_off_input)
        .await;
    check(
        switched_off_preview.to_string().contains("watcher_off")
            && switched_off_commit
                .as_ref()
                .is_err_and(|why| why.contains("watcher_off"))
            && proof.case(db, switched_off_target).await?.1 == 0,
        "preview and commit refuse a direct script run while its watcher is off",
    );
    let (same_lookup_id, superseding_version) = proof
        .draft(
            db,
            one,
            json!({"watcher_id":lookup_id,"name":"Route with the replacement version","watch":OPENED,"do":[{"script":{
                "name":"Replacement route","fields":["priority"],"calls":[call],
                "source":"if (facts.priority !== 'urgent') return []; return [{operation:'watcher_cases.cases.route',input:{queue:'priority'}}];",
                "examples":[{"facts":{"priority":"normal"},"expect":[]},{"facts":{"priority":"urgent"},"expect":[call]}]
            }}]}),
        )
        .await?;
    proof
        .approve(db, one, same_lookup_id, superseding_version)
        .await
        .map_err(|_| Error::Invalid)?;
    let superseded_target = proof
        .open(db, one, 1, "Superseded person run", "urgent", "10")
        .await?;
    let superseded_input = json!({"watcher_id":lookup_id,"version":lookup_version,"script":1,"subject":superseded_target.to_string()});
    let superseded_preview = proof
        .review(
            db,
            one,
            "base.watchers.script.run",
            superseded_input.clone(),
        )
        .await;
    let superseded_commit = proof
        .write(db, one, "base.watchers.script.run", superseded_input)
        .await;
    check(
        superseded_preview.to_string().contains("stale_version")
            && superseded_commit
                .as_ref()
                .is_err_and(|why| why.contains("stale_version"))
            && proof.case(db, superseded_target).await?.1 == 0,
        "preview and commit refuse a direct script run from a superseded version",
    );
    let refused_target = proof
        .open(db, one, 1, "Person permission revoked", "normal", "10")
        .await?;
    let client = db.get().await?;
    client
        .execute(
            "DELETE FROM base_watcher_script_permissions WHERE tenant_id=$1 AND watcher_id=$2 AND principal='person'",
            &[&one.tenant(), &lookup_id],
        )
        .await?;
    db.release();
    let refused_person = proof
        .write(db,
            one,
            "base.watchers.script.run",
            json!({"watcher_id":lookup_id,"version":superseding_version,"script":1,"subject":refused_target.to_string()}),
        )
        .await;
    check(
        refused_person
            .as_ref()
            .is_err_and(|why| why.contains("script_permission_refused"))
            && proof.case(db, refused_target).await?.1 == 0,
        "revoking this script's person permit refuses every person-initiated door before effects",
    );
    proof
        .switch(db, one, lookup_id, false)
        .await
        .map_err(|_| Error::Invalid)?;
    let approved = format!("return [{call}];");
    for (name, body, expected) in [
        ("Route an urgent case", approved.as_str(), None),
        (
            "File access",
            "if (typeof require === 'function') return []; return require('fs').readFileSync('example.txt');",
            Some("script_refused"),
        ),
        (
            "Network access",
            "if (typeof fetch === 'function') return []; return fetch('https://example.invalid/');",
            Some("script_refused"),
        ),
        (
            "Another company's record",
            foreign_target.as_str(),
            Some("script_call_refused"),
        ),
        (
            "Undeclared read contract",
            "return lookup('base.watchers.list', {});",
            Some("script_lookup_refused"),
        ),
        (
            "Undeclared operation",
            "return [{operation:'watcher_cases.cases.flag',input:{note:'outside declaration'}}];",
            Some("script_call_refused"),
        ),
        (
            "Heap limit",
            "const x=[]; for (let i = 0; i < 64; ++i) x.push(new Array(16384).fill(i)); return [];",
            Some("script_memory"),
        ),
        ("Time limit", "for (;;) {}", Some("script_timeout")),
    ] {
        let mut script = json!({"name":name,"fields":["priority"],"calls":[call],
            "source":format!("if (facts.priority !== 'urgent') return [];\n{body}"),
            "examples":[{"facts":{"priority":"normal"},"expect":[]}]});
        if expected.is_none() {
            script["examples"] = json!([
                {"facts":{"priority":"normal"},"expect":[]},
                {"facts":{"priority":"urgent"},"expect":[call]}
            ]);
        }
        let (id, version) = proof
            .draft(db,
                one,
                json!({"name":name,"watch":OPENED,"do":[{"script":script}]}),
            )
            .await?;
        proof.approve(db, one, id, version).await.map_err(|why| {
            println!("Approval refused: {why}");
            Error::Invalid
        })?;
        let record = proof.open(db, one, 1, name, "urgent", "10").await?;
        wait_for_terminal_run(db, proof, record, id).await?;
        let receipts = proof.receipts(db, record).await?;
        let outcome = receipts
            .iter()
            .find(|receipt| receipt.0 == id)
            .ok_or(Error::NotFound)?;
        let (queue, routed, _) = proof.case(db, record).await?;
        let effect_ok = match expected {
            None => outcome.1 == "done" && outcome.2.is_none()
                && outcome.3.len() == 1 && routed == 1 && queue.as_deref() == Some("priority"),
            Some(reason) => outcome.1 == "refused" && outcome.2.as_deref() == Some(reason)
                && outcome.3.is_empty() && routed == 0,
        };
        check(
            effect_ok,
            &format!("{name}: {} {:?}", outcome.1, outcome.2),
        );
        if expected.is_none() {
            let normal = proof.open(db, one, 1, "Normal case", "normal", "10").await?;
            wait_for_terminal_run(db, proof, normal, id).await?;
            let receipts = proof.receipts(db, normal).await?;
            check(
                proof.case(db, normal).await?.1 == 0
                    && receipts.iter().any(|receipt| receipt.0 == id && receipt.1 == "done" && receipt.3.is_empty()),
                "the normal case requests no operation",
            );
        }
        proof
            .switch(db, one, id, false)
            .await
            .map_err(|_| Error::Internal)?;
    }
    check(
        proof.case(db, foreign).await?.1 == 0,
        "the other company's record remains untouched",
    );
    let (permission_id, permission_version) = proof
        .draft(
            db,
            one,
            json!({"name":"Revoked script permission","watch":OPENED,"do":[{"script":{
                "name":"Revoked permission","fields":["priority"],"calls":[call],"source":approved,
                "examples":[{"facts":{"priority":"urgent"},"expect":[call]}]
            }}]}),
        )
        .await?;
    proof
        .approve(db, one, permission_id, permission_version)
        .await
        .map_err(|_| Error::Invalid)?;
    let client = db.get().await?;
    client
        .execute(
            "DELETE FROM base_watcher_script_permissions WHERE tenant_id=$1 AND watcher_id=$2",
            &[&one.tenant(), &permission_id],
        )
        .await?;
    db.release();
    let refused = proof
        .open(db, one, 1, "Permission revoked", "urgent", "10")
        .await?;
    wait_for_terminal_run(db, proof, refused, permission_id).await?;
    let receipts = proof.receipts(db, refused).await?;
    check(
        receipts.iter().any(|receipt| {
            receipt.0 == permission_id
                && receipt.1 == "refused"
                && receipt.2.as_deref() == Some("script_permission_refused")
        }) && proof.case(db, refused).await?.1 == 0,
        "revoking one script's permission refuses that script before effects",
    );
    outbound(db, proof).await?;
    println!("the script checks passed");
    Ok(())
}

/// Outbound terms: approval names the one destination and the data an
/// outbound action may send; every run checks the owner's resolved send.
async fn outbound(db: &mut Db, proof: &Proof) -> Result<()> {
    let one = &proof.one;
    proof
        .grant(db, one, "watchers", "watcher-cases.case.notify", Some(true))
        .await?;
    let notify = |include: Value| json!({"operation":"watcher_cases.cases.notify","input":{"include":include}});
    let narrow = notify(json!(["title", "priority"]));
    let broad = notify(json!(["title", "margin"]));
    let terms = json!([{"operation":"watcher_cases.cases.notify","destination":"desk@partner.example","data":["title","priority"]}]);
    let source = "if (facts.priority === 'urgent') return [{operation:'watcher_cases.cases.notify',input:{include:['title','priority']}}]; if (facts.priority === 'low') return [{operation:'watcher_cases.cases.notify',input:{include:['title','margin']}}]; return [];";
    let script = |outbound: Value| {
        json!({"name":"Share with the partner desk","fields":["priority"],"calls":[narrow, broad],"outbound":outbound,"source":source,
        "examples":[
            {"facts":{"priority":"normal"},"expect":[]},
            {"facts":{"priority":"urgent"},"expect":[narrow]},
            {"facts":{"priority":"low"},"expect":[broad]}
        ]})
    };
    let plain = proof
        .review(
            db,
            one,
            "base.watchers.draft",
            json!({"name":"Plain send","watch":OPENED,"do":[narrow]}),
        )
        .await;
    check(
        plain["valid"] == false && plain.to_string().contains("sends outside Bilibi"),
        "an outbound action is refused as a plain step: only a script with approved terms may send",
    );
    let unnamed = proof
        .review(
            db,
            one,
            "base.watchers.draft",
            json!({"name":"Send without terms","watch":OPENED,"do":[{"script":script(json!([]))}]}),
        )
        .await;
    check(
        unnamed["valid"] == false
            && unnamed
                .to_string()
                .contains("must name its destination and data"),
        "a script that selects an outbound action without terms is refused at draft",
    );
    let wider = proof
        .review(db, one, "base.watchers.draft", json!({"name":"Send an unknown field","watch":OPENED,"do":[{"script":script(json!([{"operation":"watcher_cases.cases.notify","destination":"desk@partner.example","data":["title","notes"]}]))}]}))
        .await;
    check(
        wider["valid"] == false && wider.to_string().contains("never sends notes"),
        "terms naming data the owner never sends are refused at draft",
    );
    let (id, version) = proof
        .draft(
            db,
            one,
            json!({"name":"Share urgent cases","watch":OPENED,"do":[{"script":script(terms)}]}),
        )
        .await?;
    let review = proof
        .review(
            db,
            one,
            "base.watchers.approve",
            json!({"watcher_id": id, "version": version}),
        )
        .await
        .to_string();
    check(
        review.contains("sends only title, priority to desk@partner.example"),
        "approval shows the outbound destination and data",
    );
    proof.approve(db, one, id, version).await.map_err(|why| {
        println!("     outbound approval refused: {why}");
        Error::Invalid
    })?;
    let open = async |db: &mut Db,
                      title: &'static str,
                      priority: &'static str,
                      address: &'static str| {
        let opened = proof
            .write(db, one, "watcher_cases.cases.open", json!({"company_id":1,"title":title,"priority":priority,"amount":"10","margin":"250.00","partner_address":address}))
            .await
            .map_err(|why| {
                println!("     open refused: {why}");
                Error::Invalid
            })?;
        opened["case_id"].as_i64().ok_or(Error::Invalid)
    };
    let notices = async |db: &mut Db, case: i64| {
        let rows = db
            .get()
            .await?
            .query(
                "SELECT destination,payload FROM watcher_cases_notices WHERE case_id=$1",
                &[&case],
            )
            .await?;
        Ok::<_, Error>(
            rows.iter()
                .map(|row| (row.get::<_, String>(0), row.get::<_, Value>(1)))
                .collect::<Vec<_>>(),
        )
    };
    let approved_send = |sent: &[(String, Value)]| {
        sent.len() == 1
            && sent[0].0 == "desk@partner.example"
            && sent[0].1.as_object().is_some_and(|payload| {
                let mut keys: Vec<&str> = payload.keys().map(String::as_str).collect();
                keys.sort_unstable();
                keys == ["priority", "title"]
            })
    };
    let refused = async |db: &mut Db, case: i64| {
        Ok::<_, Error>(proof.receipts(db, case).await?.iter().any(|receipt| {
            receipt.0 == id
                && receipt.1 == "refused"
                && receipt.2.as_deref() == Some("script_outbound_refused")
        }))
    };
    // Queued watcher runs, as the watchers principal.
    let good = open(db, "Urgent shared case", "urgent", "desk@partner.example").await?;
    let hostile = open(db, "Redirected case", "urgent", "drop@attacker.example").await?;
    let wide = open(db, "Wide payload case", "low", "desk@partner.example").await?;
    for case in [good, hostile, wide] {
        wait_for_terminal_run(db, proof, case, id).await?;
    }
    check(
        approved_send(&notices(db, good).await?),
        "a queued run sends only the approved data to the approved destination",
    );
    check(
        refused(db, hostile).await? && notices(db, hostile).await?.is_empty(),
        "a queued send whose resolved destination is not the approved one is refused with no effect",
    );
    check(
        refused(db, wide).await? && notices(db, wide).await?.is_empty(),
        "a queued send of data beyond the approved fields is refused with no effect",
    );
    // The person door (page action, command line, delegated agent), off the queue.
    proof
        .switch(db, one, id, false)
        .await
        .map_err(|_| Error::Invalid)?;
    let person = open(db, "Person-shared case", "urgent", "desk@partner.example").await?;
    let person_hostile = open(
        db,
        "Person-redirected case",
        "urgent",
        "drop@attacker.example",
    )
    .await?;
    let person_wide = open(db, "Person wide payload", "low", "desk@partner.example").await?;
    // A direct run needs the watcher on; events saved while it was off stay unqueued.
    proof
        .switch(db, one, id, true)
        .await
        .map_err(|_| Error::Invalid)?;
    let run = async |db: &mut Db, case: i64| {
        proof
            .write(
                db,
                one,
                "base.watchers.script.run",
                json!({"watcher_id":id,"version":version,"script":1,"subject":case.to_string()}),
            )
            .await
    };
    let sent = run(db, person).await;
    check(
        sent.is_ok() && approved_send(&notices(db, person).await?),
        "a person-run script sends only the approved data to the approved destination",
    );
    for (case, what) in [(person_hostile, "destination"), (person_wide, "data")] {
        let answer = run(db, case).await;
        check(
            answer.is_err_and(|why| why.contains("script_outbound_refused"))
                && notices(db, case).await?.is_empty(),
            &format!("the person door refuses {what} outside the approved terms before any effect"),
        );
    }
    Ok(())
}
