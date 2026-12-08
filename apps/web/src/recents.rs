//! Staff navigation into a record page, remembered for the home panel. Best
//! effort: a failed write is logged and never fails the page.
use bilibi_database::{Db, Error, Result};
use bilibi_security::Scope;
use std::sync::Arc;

use crate::App;

pub async fn remember(app: &App, db: &Db, scope: &Scope, path: &str) {
    if let Err(error) = write(app, db, scope, path).await {
        eprintln!("recently opened was not recorded: {error}");
    }
}

async fn write(app: &App, db: &Db, scope: &Scope, path: &str) -> Result<()> {
    let records: Arc<bilibi_base::records::Records> = app
        .services
        .get(bilibi_base::records::SERVICE)
        .map_err(|_| Error::Internal)?;
    let client = db.get().await?;
    records.remember_open(&**client, scope, path).await
}
