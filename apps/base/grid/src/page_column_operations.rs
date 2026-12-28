//! The signed-in account's own list arrangement: columns, lenses, row height
//! and the change-since date. This is `ui.grid.page_columns`, not a shared view.
use crate::{
    page_views::PageViews,
    view::{View, MAX_SPECS, MAX_SPEC_TEXT},
    view_operations::{page_for_commit, page_for_reader},
};
use bilibi_agent_api::{
    invalid, Channels, Definitions, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static VIEWS: OnceLock<Arc<PageViews>> = OnceLock::new();

pub(crate) fn bind(views: Arc<PageViews>) -> Result<(), RegistryError> {
    VIEWS
        .set(views)
        .map_err(|_| RegistryError::Service("duplicate page column binding".into()))
}

fn views() -> bilibi_agent_api::Result<&'static PageViews> {
    VIEWS.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}

fn page_name(input: &Value) -> bilibi_agent_api::Result<&str> {
    input["page"]
        .as_str()
        .filter(|page| !page.is_empty())
        .ok_or_else(|| invalid("page", "choose a registered list page"))
}

fn arranged(page: &str, input: &Value) -> bilibi_agent_api::Result<View> {
    let Some(columns) = input.get("columns").and_then(Value::as_array) else {
        return Err(invalid(
            "columns",
            "name the columns in order, or send an empty list to restore the page",
        ));
    };
    if columns.len() > MAX_SPECS {
        return Err(invalid("columns", "choose at most 400 columns"));
    }
    for (index, item) in columns.iter().enumerate() {
        let Some(spec) = item.as_str().map(str::trim) else {
            return Err(invalid(
                &format!("columns[{index}]"),
                "name each column as text",
            ));
        };
        if spec.is_empty() {
            return Err(invalid(&format!("columns[{index}]"), "name a column"));
        }
        if spec.chars().count() > MAX_SPEC_TEXT {
            return Err(invalid(
                &format!("columns[{index}]"),
                "use at most 200 characters",
            ));
        }
    }
    if let Some(zoom) = input.get("zoom").filter(|value| !value.is_null()) {
        if !zoom.is_i64() {
            return Err(invalid("zoom", "use a row height in pixels"));
        }
    }
    if let Some(since) = input.get("since").filter(|value| !value.is_null()) {
        let Some(text) = since.as_str() else {
            return Err(invalid("since", "use a date as YYYY-MM-DD"));
        };
        if text.parse::<jiff::civil::Date>().is_err() {
            return Err(invalid("since", "use a date as YYYY-MM-DD"));
        }
    }
    if let Some(lenses) = input.get("lenses").filter(|value| !value.is_null()) {
        let Some(entries) = lenses.as_object() else {
            return Err(invalid("lenses", "send a lens name for each column"));
        };
        for (spec, lens) in entries {
            if spec.chars().count() > MAX_SPEC_TEXT {
                return Err(invalid("lenses", "use at most 200 characters"));
            }
            let Some(lens) = lens.as_str().map(str::trim) else {
                return Err(invalid("lenses", "name each lens as text"));
            };
            if lens.is_empty() || lens.chars().count() > MAX_SPEC_TEXT {
                return Err(invalid(
                    "lenses",
                    "name each lens in at most 200 characters",
                ));
            }
        }
    }
    let mut view = View::from_json(input, page);
    view.lenses
        .retain(|spec, lens| lens != "value" && view.columns.iter().any(|column| column == spec));
    Ok(view)
}

fn arrangement(page: &str, view: Option<&View>) -> Value {
    let remembered = view.is_some();
    let view = view.cloned().unwrap_or_else(|| View::new(page));
    json!({"page": page, "remembered": remembered, "view": view.to_json()})
}

enum Read {
    Arrangement,
}

impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "base/grid"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let page = page_name(input)?;
            let (metadata, cols) = page_for_reader(client, scope, page).await?;
            let stored = views()?
                .stored_for_page(
                    client.sql_client().await?,
                    scope,
                    metadata.page,
                    cols.table(),
                )
                .await?;
            Ok(arrangement(metadata.page, stored.as_ref()).into())
        })
    }
}

enum Write {
    Remember,
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "base/grid"
    }
    fn resolve_page(&self, input: &Value, _output: &Value) -> Option<bilibi_agent_api::ResultPage> {
        input["page"]
            .as_str()
            .and_then(super::view_operations::list_path)
            .map(bilibi_agent_api::ResultPage::fixed)
    }
    fn requires_work_company(&self) -> bool {
        false
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let page = page_name(input)?;
            let (metadata, cols) = page_for_reader(client, scope, page).await?;
            let view = arranged(cols.table(), input)?;
            let before = views()?
                .stored_for_page(
                    client.sql_client().await?,
                    scope,
                    metadata.page,
                    cols.table(),
                )
                .await?;
            Ok(json!({
                "page": metadata.page,
                "before": arrangement(metadata.page, before.as_ref()),
                "after": arrangement(metadata.page, (!view.is_default()).then_some(&view)),
            })
            .into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let page = page_name(input)?;
            let (metadata, cols) = page_for_commit(tx.sql(), scope, page).await?;
            let view = arranged(cols.table(), input)?;
            views()?
                .keep_for_page(tx, scope, metadata.page, &view)
                .await?;
            Ok(arrangement(metadata.page, (!view.is_default()).then_some(&view)).into())
        })
    }
}

fn read_schema() -> Value {
    json!({"type":"object","required":["page"],"properties":{"page":{"type":"string","maxLength":90,"description":"List page key from base.grid.view.pages, such as companies or users. An empty page is refused."}}})
}
fn remember_schema() -> Value {
    json!({"type":"object","required":["page","columns"],"properties":{
        "page":{"type":"string","maxLength":90,"description":"List page key from base.grid.view.pages. An empty page is refused."},
        "columns":{"type":"array","description":"Column specs in display order, at most 400. An empty list with the normal row height and no date restores the page's own columns. A blank spec is refused.","items":{"type":"string","maxLength":200}},
        "lenses":{"type":"object","description":"Lens name for a column that is in columns. A lens for any other column is ignored. value is the ordinary lens and is not stored."},
        "zoom":{"type":"integer","description":"Row height in pixels. The nearest offered height is kept: 18, 22, 26, 32, 36 or 40. Omit for 32."},
        "since":{"type":"string","nullable":true,"description":"Date a change-since lens compares against, as YYYY-MM-DD. Omit or null to clear it."}
    }})
}
fn output() -> Value {
    json!({"type":"object","properties":{
        "page":{"type":"string"},
        "remembered":{"type":"boolean","description":"False when the page is back to its own columns."},
        "view":{"type":"object","properties":{"columns":{"type":"array","items":{"type":"string"}},"lenses":{"type":"object"},"zoom":{"type":"integer"},"since":{"type":"string","nullable":true}}}
    }})
}

inventory::submit! { Contribution::new(DEFINITIONS, "base/grid.page_columns", Provenance { module: "base/grid", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: "base.grid.page_columns.read", title: "Read my list columns", summary: "Read the columns, lenses, row height and change-since date you last left on one list. This is your own arrangement, not a shared view.", keywords: &["columns", "list", "zoom", "lens", "row height"], capability: SIGNED_IN, input: read_schema, output, handler: Handler::Read(&Read::Arrangement), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.grid.page_columns.remember", title: "Set my list columns", summary: "Keep the columns, lenses, row height and change-since date on one list for yourself. An empty column list at the normal row height forgets that list. This does not share the list.", keywords: &["columns", "list", "zoom", "lens", "row height"], capability: SIGNED_IN, input: remember_schema, output, handler: Handler::SafeWrite(&Write::Remember), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[],
}) }
