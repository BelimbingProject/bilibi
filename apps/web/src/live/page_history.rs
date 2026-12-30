//! The History control of an editable page: mounted here for every page whose
//! owner declared one (`bilibi_authz::history::PAGE_HISTORY`), never by the
//! page. The panel asks the declaration again on every read, so nothing the
//! browser sends chooses a record, a kind or a permission.
use crate::{live::anchored, App};
use bilibi_authz::history;
use bilibi_database::{Error, Result};
use bilibi_module_registry::contributions::Route;
use bilibi_ui::{
    page::{LiveBody, PanelSpec},
    PAGE_HISTORY,
};

/// Whether the page's header holds the History target.
pub(crate) fn shown(app: &App, route: &Route) -> Result<bool> {
    Ok(
        history::of(app.services.catalog()?, route.service, route.operation)
            .is_some_and(history::PageHistory::is_shown),
    )
}

/// Adds the History panel to a page that drew its target.
pub(super) fn complete(
    app: &App,
    path: &str,
    body: &LiveBody,
    specs: &mut Vec<PanelSpec>,
) -> Result<()> {
    if !anchored(&body.html, PAGE_HISTORY) || specs.len() >= PanelSpec::MAX_PER_PAGE {
        return Ok(());
    }
    let (bound, params) = crate::routes::resolve(app, path)?;
    let Some(page) = history::of(
        app.services.catalog()?,
        bound.route.service,
        bound.route.operation,
    ) else {
        return Ok(());
    };
    let address =
        serde_json::to_string(&page.address(&params, &body.query)).map_err(|_| Error::Internal)?;
    specs.push(PanelSpec {
        id: PAGE_HISTORY.into(),
        embed: "audit.page-history".into(),
        path: [
            ("panel".into(), PAGE_HISTORY.into()),
            ("service".into(), bound.route.service.into()),
            ("operation".into(), bound.route.operation.into()),
            ("address".into(), address),
        ]
        .into(),
        query: Default::default(),
    });
    Ok(())
}
