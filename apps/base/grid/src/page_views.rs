//! What each account last arranged on each list page: the columns in order,
//! the lens of each, the zoom (the height of a row) and the date a
//! change-since lens compares against. A list opens the way its reader left
//! it.
//!
//! The arrangements live in the account's `ui.grid.page_columns` setting at
//! user scope, one plain JSON entry per page:
//!
//! ```json
//! {"page": "users",
//!  "view": {"columns": ["name", "company.name"], "lenses": {},
//!           "zoom": 18, "since": null}}
//! ```
//!
//! A page is named by its page key (by default the catalog table its rows
//! come from; secondary pages over the same table supply a distinct key via
//! [`crate::PageColumns::for_page`]). A view that is the page's own, with
//! nothing arranged, is not kept: its entry is removed, so the setting holds
//! only what differs from a default. Every write goes through the shared
//! mutation boundary and is audited like any other, and an arrangement equal
//! to the one stored writes nothing.
use crate::{page_metadata::authorize_table_page, view::View};
use bilibi_database::{Db, MutationBoundary, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{
    Definition, ScopeKind, Setting, Settings, Target, Validator, ValueType, DEFINITIONS,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::Arc;

/// The setting key.
pub const KEY: &str = "ui.grid.page_columns";
/// Registry service: `services.get::<PageViews>(PAGE_VIEWS)`.
pub const PAGE_VIEWS: &str = "base/grid.page_views";
/// Pages an account may have an arrangement for at once: more than the lists
/// an installation offers, so arranging one never costs another its memory.
pub const MAX_PAGES: usize = 256;

/// The account's memory of its list pages, over the settings store.
pub struct PageViews {
    settings: Arc<Settings>,
    pub(crate) boundary: Arc<MutationBoundary>,
}

impl PageViews {
    pub fn new(settings: Arc<Settings>, boundary: Arc<MutationBoundary>) -> Self {
        Self { settings, boundary }
    }

    /// The view this account last arranged on `page` (whose catalog table is
    /// also `page`), if it arranged one.
    pub async fn fetch(&self, db: &Db, scope: &Scope, page: &str) -> Result<Option<View>> {
        self.fetch_for_page(db, scope, page, page).await
    }

    /// The view this account last arranged on `page`, authorized and decoded
    /// against catalog `table`.
    pub async fn fetch_for_page(
        &self,
        db: &Db,
        scope: &Scope,
        page: &str,
        table: &str,
    ) -> Result<Option<View>> {
        let client = db.get().await?;
        self.stored_for_page(&**client, scope, page, table).await
    }

    /// The view stored for `page` on this connection, authorized and decoded
    /// against catalog `table`.
    pub(crate) async fn stored_for_page(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        page: &str,
        table: &str,
    ) -> Result<Option<View>> {
        authorize_table_page(client, scope, table).await?;
        Ok(self
            .read(client, scope)
            .await?
            .iter()
            .find(|entry| entry.get("page").and_then(Value::as_str) == Some(page))
            .and_then(|entry| entry.get("view"))
            .map(|view| View::from_json(view, table)))
    }

    /// Keeps `view` as the account's arrangement of its page (`view.table`),
    /// or forgets the page when the view is the page's own. A self-service
    /// write to the signed-in account's own preference.
    pub async fn remember(&self, db: &mut Db, scope: &Scope, view: &View) -> Result<()> {
        self.remember_for_page(db, scope, &view.table, view).await
    }

    /// Keeps `view` as the account's arrangement of `page` (validated against
    /// `view.table`), or forgets `page` when the view is the page's own.
    pub async fn remember_for_page(
        &self,
        db: &mut Db,
        scope: &Scope,
        page: &str,
        view: &View,
    ) -> Result<()> {
        let client = db.get_mut().await?;
        authorize_table_page(&**client, scope, &view.table).await?;
        let entries = self.read(&**client, scope).await?;
        if next_entries(&entries, page, view) == entries {
            return Ok(());
        }
        let mut tx = self
            .boundary
            // A person's list columns are view state, not business data.
            .begin_view_state(&mut *client, scope.mutation_context("grid.page_columns"))
            .await?;
        self.keep_for_page(&mut tx, scope, page, view).await?;
        tx.commit().await
    }

    /// Writes the account's arrangement for `page` on the caller's transaction,
    /// or forgets a default view. The list page and
    /// `base.grid.page_columns.remember` both use this. An unchanged
    /// arrangement writes nothing.
    pub(crate) async fn keep_for_page(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        page: &str,
        view: &View,
    ) -> Result<()> {
        authorize_table_page(tx.sql(), scope, &view.table).await?;
        let entries = self.read(tx.sql(), scope).await?;
        let updated = next_entries(&entries, page, view);
        if updated == entries {
            return Ok(());
        }
        self.settings
            .put(
                tx,
                scope,
                Target::User { company: None },
                KEY,
                Value::Array(updated),
            )
            .await
    }

    async fn read(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<Value>> {
        let resolved = self
            .settings
            .get(client, scope, Target::User { company: None }, KEY)
            .await?;
        Ok(match resolved.value {
            Value::Array(entries) => entries.into_iter().filter(is_entry).collect(),
            _ => Vec::new(),
        })
    }
}

fn next_entries(entries: &[Value], page: &str, view: &View) -> Vec<Value> {
    let mut updated: Vec<Value> = entries
        .iter()
        .filter(|entry| entry.get("page").and_then(Value::as_str) != Some(page))
        .cloned()
        .collect();
    if !view.is_default() {
        updated.push(json!({"page": page, "view": view.to_json()}));
    }
    updated
}

fn is_entry(entry: &Value) -> bool {
    entry.get("page").is_some_and(Value::is_string)
        && entry.get("view").is_some_and(Value::is_object)
}

/// A bounded list of page entries, each naming one page once.
fn valid_arrangements(value: &Value) -> bool {
    let Some(entries) = value.as_array() else {
        return false;
    };
    let mut pages: Vec<&str> = Vec::new();
    entries.len() <= MAX_PAGES
        && entries.iter().all(|entry| {
            let page = entry.get("page").and_then(Value::as_str);
            let view = entry.get("view").and_then(Value::as_object);
            match (page, view) {
                (Some(page), Some(view))
                    if !page.is_empty()
                        && page.len() <= 90
                        && !pages.contains(&page)
                        && view.get("columns").is_none_or(Value::is_array)
                        && view.get("lenses").is_none_or(Value::is_object)
                        && view
                            .get("zoom")
                            .is_none_or(|zoom| zoom.is_null() || zoom.is_i64()) =>
                {
                    pages.push(page);
                    true
                }
                _ => false,
            }
        })
}

inventory::submit! { Contribution::new(DEFINITIONS, KEY,
Provenance { module: "base/grid", source: file!(), line: line!() },
&Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: &[ScopeKind::User], default: || json!([]),
    nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: valid_arrangements, message: "must be a bounded list of one arrangement per page" }),
    editor: None,
})) }

pub(crate) fn service(
    services: &bilibi_module_registry::Services,
) -> bilibi_module_registry::Result<bilibi_module_registry::Value> {
    let views = Arc::new(PageViews::new(
        services.get::<Settings>("base/settings.store")?,
        services.get::<MutationBoundary>("base/database.mutations")?,
    ));
    crate::view_operations::bind(views.clone())?;
    crate::page_column_operations::bind(views.clone())?;
    Ok(views)
}
