//! Staff navigation into a record page, remembered for the home panel, and
//! process-local current-page context for AI Chat. Best effort: a failed write
//! is logged and never fails the page.
use bilibi_database::{Db, Error, Result};
use bilibi_security::Scope;
use std::collections::HashMap;
use std::sync::Arc;

use crate::App;

pub async fn remember(app: &App, db: &Db, scope: &Scope, path: &str) {
    if let Err(error) = write(app, db, scope, path).await {
        eprintln!("recently opened was not recorded: {error}");
    }
}

/// Records the standalone page `scope` is currently viewing (in-memory only,
/// skipping impersonated, agent, system, and setup-operator sessions).
pub fn note_page(scope: &Scope, path: &str, query: Option<&str>) {
    if scope.impersonator().is_some()
        || scope.agent().is_some()
        || scope.setup_operator().is_some()
        || scope.principal().is_some()
    {
        return;
    }
    let company = scope.current_company().map(|id| id.get());
    match query.filter(|q| !q.is_empty()) {
        Some(q) => {
            let full = format!("{path}?{q}");
            bilibi_base::tiling::note_page(scope.tenant(), scope.user(), company, &full);
        }
        None => bilibi_base::tiling::note_page(scope.tenant(), scope.user(), company, path),
    }
}

/// Same as [`note_page`], formatting a live page's canonical query map.
pub fn note_page_address(scope: &Scope, path: &str, query: &HashMap<String, String>) {
    let full = bilibi_base::ui::params::address(path, query);
    note_page(scope, &full, None);
}

async fn write(app: &App, db: &Db, scope: &Scope, path: &str) -> Result<()> {
    let records: Arc<bilibi_base::records::Records> = app
        .services
        .get(bilibi_base::records::SERVICE)
        .map_err(|_| Error::Internal)?;
    let client = db.get().await?;
    records.remember_open(&**client, scope, path).await
}
