//! Sam holds just Staff and a desk. Go through the same plans and reads as a
//! person, including the permission hints returned by the operation registry.
use super::{require, Db, Person, Proof, Result, DESK};
use bilibi_agent_api::{DoorError, Registry};
use serde_json::json;

pub(super) async fn check(db: &mut Db, proof: &Proof<'_>, sam: &Person<'_>) -> Result<()> {
    println!("== Staff alone uses personal tools and reads shared work");
    let scope = sam.scope(db).await?;
    bilibi_base::picklists::provision_deployment(&**db.get().await?, scope.tenant()).await?;
    let registry = proof
        .app
        .services
        .get::<Registry>("base/agent_api.registry")?;
    let title = "Check Tuesday's packing list";
    proof
        .allowed(
            db,
            sam,
            "a private task",
            &[(
                "core.activity.create",
                json!({"title":title, "tags":["task"], "shared":false}),
            )],
        )
        .await?;
    proof
        .allowed(
            db,
            sam,
            "a personal notification",
            &[("core.user.notification.alert_me", json!({"title":title}))],
        )
        .await?;
    for (operation, input) in [
        ("core.activity.list", json!({})),
        ("core.user.notification.list", json!({})),
        ("base.search.records", json!({"q":"packing"})),
        ("base.workflow.approvals.list", json!({})),
        ("core.document.list", json!({})),
        ("base.reports.list", json!({})),
    ] {
        let result = registry
            .read(db, &scope, operation, &input)
            .await
            .map_err(|e| format!("{operation}: {e:?}"))?;
        if operation == "core.activity.list" {
            require(
                result.to_string().contains(title),
                "the activity list missed the saved task",
            )?;
        }
        if operation == "core.user.notification.list" {
            // Alerts without a record link expose only their metadata here.
            let newest = &result["result"]["notifications"][0];
            require(
                newest["kind"] == "core.user.alert" && newest["read"] == false,
                "the personal alert was missing from the unread notifications",
            )?;
        }
        println!("  read:    {operation}");
    }
    let colleagues = proof
        .app
        .user
        .search_staff(db, &scope, bilibi_activity::MANAGE, "Ada")
        .await?;
    require(
        colleagues.iter().any(|one| one.id == 1),
        "the activity picker missed Ada",
    )?;

    println!("== The desk does not grant edits to the organisation's records");
    proof.cannot_edit(db, sam, DESK).await?;
    let (version, _) = proof.company(DESK).await?;
    let refused = proof
        .write(
            db,
            sam,
            &[(
                "core.company.update",
                json!({"company_id":DESK,"version":version,"fields":{"phone":"+60 3 1111 1111"}}),
            )],
        )
        .await?
        .unwrap_err();
    require(
        refused.contains("admin.company.update") && refused.contains("administrator"),
        format!("company edit needs actionable guidance: {refused}"),
    )?;

    // Names and employment links, consent, team membership, prices and drafts
    // are shared business data. Publishing, merging, alerts and report
    // distribution also change what other people see.
    for (operation, key) in [
        ("core.company.list", "admin.company.list"),
        ("core.company.get", "admin.company.view"),
        ("core.company.update", "admin.company.update"),
        ("core.person.list", "admin.person.list"),
        ("core.person.get", "admin.person.view"),
        ("core.person.create", "admin.person.create"),
        ("core.person.update", "admin.person.update"),
        ("core.person.retire", "admin.person.retire"),
        ("core.address.list", "admin.address.list"),
        ("core.address.get", "admin.address.view"),
        ("core.address.create", "admin.address.create"),
        ("core.address.update", "admin.address.update"),
        ("core.address.delete", "admin.address.delete"),
        ("core.affiliation.list", "admin.affiliation.list"),
        ("core.affiliation.get", "admin.affiliation.view"),
        ("core.affiliation.create", "admin.affiliation.create"),
        ("core.affiliation.update", "admin.affiliation.update"),
        ("core.affiliation.unlink", "admin.affiliation.unlink"),
        ("core.team.list", "teams.view"),
        ("core.team.create", "teams.manage"),
        ("core.consent.history", "core.consent.view"),
        ("core.consent.record", "core.consent.record"),
        ("core.consent.suppress", "core.consent.check"),
        ("core.product.list", "products.view"),
        ("core.product.create", "products.manage"),
        ("core.product.price.add", "products.prices.manage"),
        ("core.knowledge.article.list", "core.knowledge.view"),
        ("core.knowledge.article.create", "core.knowledge.author"),
        ("core.document.merge", "core.document.merge"),
        (
            "core.user.notification.alert_colleague",
            "core.user.notification.send",
        ),
        ("base.reports.create", "reports.author"),
        ("base.reports.share", "reports.share"),
        ("base.reports.prepare_export", "reports.export"),
        ("base.reports.subscribe", "reports.schedule"),
        ("base.grid.views", "grid.views.share"),
    ] {
        let answer = if operation.ends_with(".list") {
            registry
                .read_for_door(db, &scope, operation, &json!({}))
                .await
        } else {
            let client = db.get().await?;
            if operation == "base.grid.views" {
                registry.guide_for_door(&**client, &scope, operation).await
            } else {
                registry
                    .describe_for_door(&**client, &scope, operation)
                    .await
            }
        };
        match answer {
            Err(DoorError::MissingCapability { details, .. })
                if details.capability == Some(key)
                    && details.hint.contains(key)
                    && details.hint.contains("administrator") =>
            {
                println!("  refused: {operation}: {}", details.hint);
            }
            other => return Err(format!("{operation} should name {key}: {other:?}").into()),
        }
    }
    Ok(())
}
