//! Manual specimen for `/workflow/reference/{id}`, separate from product
//! routes: the normal app serves that page but contributes no
//! `reference.record` subject, so it answers "This record is not available."
//! This executable links the disposable reference owner shared with
//! `apps/base/workflow/examples/owner.rs` and serves the whole app over the
//! same disposable database, so the page offers the owner's human actions.
//! Run with an isolated, migrated DATABASE_URL after
//! `cargo run -p bilibi-workflow --example owner -- init`; see
//! `apps/base/workflow/README.md`.
#[path = "../../base/workflow/examples/reference/mod.rs"]
#[expect(
    dead_code,
    reason = "the shared reference module serves several walkthroughs, and each uses a different part of it"
)]
mod reference;
use bilibi_database::{Error, Result};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_WORKFLOW_DEMO").as_deref() != Ok("yes") {
        eprintln!("Set BILIBI_DISPOSABLE_WORKFLOW_DEMO=yes against a disposable database.");
        return Err(Error::Invalid);
    }
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_web::migrate(db).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let origin = std::env::var("APP_ORIGIN").map_err(|_| Error::Invalid)?;
    let bind = std::env::var("BIND_ADDR").map_err(|_| Error::Invalid)?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|_| Error::Internal)?;
    println!("Workflow reference listening at {origin}/workflow/reference/1");
    db.release();
    axum::serve(
        listener,
        bilibi_web::staff_router(bilibi_web::App::new(&pool, &origin)?),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .map_err(|_| Error::Internal)
}
