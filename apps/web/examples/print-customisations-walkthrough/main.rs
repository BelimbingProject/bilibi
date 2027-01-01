//! Scope, private preview and revision proof on a migrated disposable database.
use bilibi_database::Db;
mod contract;

use bilibi_agent_api::{
    page::PageContracts,
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_base::party_ids::OrganisationId;
use bilibi_base::settings::{Settings, Target};
use bilibi_base::templates::{Origin, Templates};
use bilibi_database::{Error, MutationBoundary};
use bilibi_tenancy::{Authentication, ProofFuture, Scope};
use bilibi_ui::download::{DownloadRequest, DownloadService};
use serde_json::{json, Value};
use std::{collections::HashMap, os::unix::fs::PermissionsExt};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Held<'a>(&'a Scope);
impl PlanAuthority for Held<'_> {
    fn verify<'a>(&'a self, _: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async {
            Ok(PlanIdentity {
                scope: self.0.clone(),
                credential_binding: "walkthrough:print".into(),
            })
        })
    }
}

async fn reviewed(
    db: &mut Db,
    contracts: &PageContracts,
    scope: &Scope,
    company: Option<i64>,
) -> Result<Value> {
    let mut input = json!({"key":contract::KEY,"language":"en","company_id":company});
    let reply = contracts
        .read(db, scope, "base.templates.print.get", &input)
        .await?;
    input["review"] = json!(reply["result"]["print"]["review"]
        .as_str()
        .ok_or("no review token")?);
    Ok(input)
}

async fn overrides(db: &mut Db, contracts: &PageContracts, scope: &Scope) -> Result<Value> {
    let input = json!({});
    Ok(contracts
        .read(db, scope, "base.templates.print.overrides", &input)
        .await?)
}

fn publish(mut input: Value, title: &str) -> PlannedOperation {
    input["layout"] = json!(contract::EN.replace("Production sheet", title));
    PlannedOperation {
        key: "base.templates.print.publish".into(),
        input,
    }
}

async fn apply(
    db: &mut Db,
    plans: &Plans,
    scope: &Scope,
    change: &PlannedOperation,
) -> Result<i64> {
    let change = std::slice::from_ref(change);
    assert_eq!(
        plans.preview(db, &Held(scope), change).await?["valid"],
        true
    );
    let done = plans.commit(db, scope, &Held(scope), change).await?;
    let revision = done["results"][0]["result"]["result"]["revision"]
        .as_i64()
        .ok_or("the reviewed operation did not return a revision")?;
    Ok(revision)
}

/// The preview download's request for `scope`, on the walkthrough's unit.
fn preview<'a>(
    db: &'a mut Db,
    scope: &'a Scope,
    path: &'a HashMap<String, String>,
    query: &'a HashMap<String, String>,
) -> DownloadRequest<'a, Scope> {
    DownloadRequest {
        db,
        operation: "preview",
        scope,
        path,
        query,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_ARTIFACTS_DEMO").as_deref() != Ok("yes") {
        return Err("explicit disposable database opt-in required".into());
    }
    let root = std::env::var("BILIBI_ARTIFACTS_DEMO_ROOT")?;
    std::fs::create_dir_all(&root)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    let pool = bilibi_database_pool::pool_with(
        &std::env::var("DATABASE_URL")?,
        bilibi_database_pool::PoolLimits {
            size: 16,
            wait: std::time::Duration::from_secs(5),
            independent: 1,
        },
    )?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app = bilibi_web::App::new(&pool, "https://business-print.localhost")?;
    let authentication = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let (manager, peer, outsider) = {
        let client = db.get_mut().await?;
        client
            .batch_execute(
                "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES
                (1,1,'base.templates.view'),(1,1,'base.templates.manage'),
                (1,2,'base.templates.view'),(2,5,'base.templates.view')
             ON CONFLICT DO NOTHING;
             INSERT INTO user_desks(tenant_id,user_id,company_id)
                VALUES(1,1,2),(1,6,1) ON CONFLICT DO NOTHING;",
            )
            .await?;
        let manager = authentication
            .authenticate_session(&**client, 1, 1, None, Some(1), "walkthrough".into())
            .await?;
        let peer = authentication
            .authenticate_session(&**client, 1, 6, None, Some(1), "walkthrough".into())
            .await?;
        let outsider = authentication
            .authenticate(&**client, 2, 5, "walkthrough".into())
            .await?;
        let root_actor = authentication
            .authenticate(&**client, 1, 6, "walkthrough".into())
            .await?;
        let settings = app.services.get::<Settings>("base/settings.store")?;
        let boundary = app
            .services
            .get::<MutationBoundary>("base/database.mutations")?;
        let mut tx = boundary
            .begin(
                client,
                root_actor.mutation_context("print.walkthrough.configure"),
            )
            .await?;
        for (key, value) in [
            ("artifacts.storage_root", json!(root)),
            (
                "pdf.chromium.binary",
                json!(std::env::var("BILIBI_PDF_CHROMIUM")?),
            ),
        ] {
            settings
                .put(&mut tx, &root_actor, Target::Global, key, value)
                .await?;
        }
        tx.commit().await?;
        (manager, peer, outsider)
    };

    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let templates = app
        .services
        .get::<Templates>(bilibi_base::templates::SERVICE)?;
    let company = |id| OrganisationId::new(id).map(Some);
    let stale = publish(
        reviewed(db, &contracts, &manager, Some(1)).await?,
        "Stale inherited layout",
    );
    assert_eq!(
        plans
            .preview(db, &Held(&manager), std::slice::from_ref(&stale))
            .await?["valid"],
        true
    );
    let nested_1_6164 = reviewed(db, &contracts, &manager, None).await?;
    let workspace = apply(
        db,
        &plans,
        &manager,
        &publish(nested_1_6164, "Workspace production sheet"),
    )
    .await?;
    assert!(plans
        .commit(db, &manager, &Held(&manager), &[stale])
        .await
        .is_err());

    let nested_2_6487 = reviewed(db, &contracts, &manager, Some(1)).await?;
    let first = apply(
        db,
        &plans,
        &manager,
        &publish(nested_2_6487, "Company production sheet"),
    )
    .await?;
    let company_review = reviewed(db, &contracts, &manager, Some(1)).await?;
    let stale = publish(company_review.clone(), "Stale proposed title");
    assert_eq!(
        plans
            .preview(db, &Held(&manager), std::slice::from_ref(&stale))
            .await?["valid"],
        true
    );
    let latest = apply(
        db,
        &plans,
        &manager,
        &publish(company_review, "New company title"),
    )
    .await?;
    assert!(plans
        .commit(db, &manager, &Held(&manager), &[stale])
        .await
        .is_err());

    {
        let client = db.get().await?;
        let own = templates
            .resolve_print(
                &**client,
                &manager,
                contract::KEY,
                company(1)?,
                "en-MY",
                None,
            )
            .await?;
        assert_eq!(
            own.origin,
            Origin::Company {
                company_id: 1,
                revision: latest
            }
        );
        assert!(own.layout.contains("New company title"));
        let sibling = templates
            .resolve_print(&**client, &manager, contract::KEY, company(2)?, "en", None)
            .await?;
        assert_eq!(
            sibling.origin,
            Origin::Tenant {
                revision: workspace
            }
        );
        let malay = templates
            .resolve_print(
                &**client,
                &manager,
                contract::KEY,
                company(2)?,
                "ms-MY",
                None,
            )
            .await?;
        assert_eq!(malay.language, "ms");
        assert_eq!(
            malay.origin,
            Origin::Packaged {
                version: "1".into()
            }
        );
        let other = templates
            .resolve_print(
                &**client,
                &outsider,
                contract::KEY,
                company(100)?,
                "en",
                None,
            )
            .await?;
        assert_eq!(
            other.origin,
            Origin::Packaged {
                version: "1".into()
            }
        );
    }

    let files = app
        .services
        .get::<DownloadService<Scope, Error>>("base/templates.downloads")?;
    let query = HashMap::new();
    for (revision, current) in [(first, false), (latest, true)] {
        let params = HashMap::from([("revision".into(), revision.to_string())]);
        let result = files
            .0
            .serve(DownloadRequest {
                db,
                operation: "published",
                scope: &manager,
                path: &params,
                query: &query,
            })
            .await;
        if current {
            assert!(result?.bytes.starts_with(b"%PDF-"));
        } else {
            assert!(matches!(result, Err(Error::NotFound)));
        }
    }

    db.release();
    let independent = pool.independent();
    let (held, ready) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let holder = tokio::spawn(async move {
        let unit = independent
            .open("the walkthrough occupies the independent pool for a preview admission check");
        let _client = unit.get().await?;
        let _ = held.send(());
        let _ = released.await;
        assert!(unit.holds());
        Ok::<(), bilibi_database::Error>(())
    });
    ready.await?;
    assert_eq!(pool.independent_status().available, 0);
    assert_eq!(pool.independent_status().max_size, 1);
    db.get().await?;
    let step_up = app
        .services
        .get::<bilibi_base::step_up::StepUp>("base/step_up.gate")?;
    let step_result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        step_up.required(&manager, "base.privacy.field.reveal"),
    )
    .await?;
    assert!(matches!(step_result, Err(Error::Pool(_))));
    let input = json!({
        "key":contract::KEY,"language":"en","company_id":1,
        "layout":contract::EN.replace("Production sheet","Private draft sample"),
    });
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        contracts.read(db, &manager, "base.templates.print.preview", &input),
    )
    .await?;
    assert!(
        matches!(
            refused,
            Err(bilibi_agent_api::Error::Backend(Error::Pool(_)))
        ),
        "unexpected preview result: {refused:?}"
    );
    let _ = release.send(());
    holder.await??;
    step_up
        .required(&manager, "base.privacy.field.reveal")
        .await?;
    let draft = contracts
        .read(db, &manager, "base.templates.print.preview", &input)
        .await?;
    let path = draft["result"]["preview_path"]
        .as_str()
        .ok_or("no preview path")?;
    let id = path.rsplit('/').next().ok_or("no preview ID")?;
    let params = HashMap::from([("company".into(), "1".into()), ("id".into(), id.into())]);
    let pdf = files
        .0
        .serve(preview(db, &manager, &params, &query))
        .await?;
    assert!(pdf.bytes.starts_with(b"%PDF-"));
    assert!(files
        .0
        .serve(preview(db, &peer, &params, &query))
        .await
        .is_err());

    let get = |company| json!({"key":contract::KEY,"language":"en","company_id":company});
    let before = contracts
        .read(db, &manager, "base.templates.print.get", &get(1))
        .await?;
    assert_eq!(before["result"]["print"]["revision"], latest);
    let mut restore = PlannedOperation {
        key: "base.templates.print.restore".into(),
        input: reviewed(db, &contracts, &manager, Some(1)).await?,
    };
    assert_eq!(
        plans
            .preview(db, &Held(&manager), std::slice::from_ref(&restore))
            .await?["valid"],
        true
    );
    let nested_3_10975 = reviewed(db, &contracts, &manager, None).await?;
    let workspace = apply(
        db,
        &plans,
        &manager,
        &publish(nested_3_10975, "Updated workspace title"),
    )
    .await?;
    assert!(plans
        .commit(
            db,
            &manager,
            &Held(&manager),
            std::slice::from_ref(&restore)
        )
        .await
        .is_err());
    restore.input = reviewed(db, &contracts, &manager, Some(1)).await?;
    let stale = publish(restore.input.clone(), "Earlier editor");
    let marker = apply(db, &plans, &manager, &restore).await?;
    let params = HashMap::from([("revision".into(), latest.to_string())]);
    assert!(matches!(
        files
            .0
            .serve(DownloadRequest {
                db,
                operation: "published",
                scope: &manager,
                path: &params,
                query: &query,
            })
            .await,
        Err(Error::NotFound)
    ));
    let after = contracts
        .read(db, &manager, "base.templates.print.get", &get(1))
        .await?;
    assert_eq!(after["result"]["print"]["revision"], marker);
    assert_eq!(after["result"]["print"]["customised"], false);
    assert_eq!(
        after["result"]["print"]["effective"]["origin"]["revision"],
        workspace
    );
    assert!(plans
        .commit(db, &manager, &Held(&manager), &[stale])
        .await
        .is_err());

    // Published print overrides are listed only for the current company unless
    // the reader reaches the whole tenant, and name each company from the one
    // directory read, not one lookup per company.
    db.get().await?.execute(
        "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,2,1),(1,2,2) ON CONFLICT DO NOTHING",
        &[],
    ).await?;
    let viewer1 = {
        let client = db.get_mut().await?;
        authentication
            .authenticate_session(&**client, 1, 2, None, Some(1), "walkthrough".into())
            .await?
    };
    let viewer2 = {
        let client = db.get_mut().await?;
        authentication
            .authenticate_session(&**client, 1, 2, None, Some(2), "walkthrough".into())
            .await?
    };
    let listed = overrides(db, &contracts, &viewer1).await?;
    let rows = listed["result"].as_array().ok_or("overrides not a list")?;
    assert!(rows
        .iter()
        .any(|row| row["key"] == contract::KEY && row["company_id"].is_null()));
    let manager2 = {
        let client = db.get_mut().await?;
        authentication
            .authenticate_session(&**client, 1, 1, None, Some(2), "walkthrough".into())
            .await?
    };
    let company2_review = reviewed(db, &contracts, &manager2, Some(2)).await?;
    let second = apply(
        db,
        &plans,
        &manager2,
        &publish(company2_review, "Second company sheet"),
    )
    .await?;
    for scope in [&manager, &manager2, &viewer2] {
        let listed = overrides(db, &contracts, scope).await?;
        let rows = listed["result"].as_array().ok_or("overrides not a list")?;
        assert!(rows.iter().any(|row| {
            row["key"] == contract::KEY
                && row["company_id"] == 2
                && row["company_name"] == "Company 002"
                && row["revision"] == second
        }));
    }
    let listed = overrides(db, &contracts, &viewer1).await?;
    let rows = listed["result"].as_array().ok_or("overrides not a list")?;
    assert!(!rows.iter().any(|row| row["company_id"] == 2));

    println!("Print scope, private draft PDF, stale approvals, and restore marker passed");
    Ok(())
}
