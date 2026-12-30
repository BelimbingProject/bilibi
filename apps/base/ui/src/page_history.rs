//! The History control every editable page has on its title row. A page never
//! places it: the host mounts the panel for a page whose owner declared one
//! (`bilibi_authz::history::PAGE_HISTORY`) and draws that page inside
//! [`with_page_history`], which puts the panel's target in the shared header.
use crate::{Html, LivePanelAnchor};
use std::future::Future;

tokio::task_local! {
    static SHOWN: bool;
}

/// The element the page's History mounts into.
pub const PAGE_HISTORY: &str = "page-history";

/// Draws a page whose header holds the History target when `shown`. A plain
/// function, not an `async fn`, so `render` is held once rather than twice
/// (#965).
pub fn with_page_history<F: Future>(shown: bool, render: F) -> impl Future<Output = F::Output> {
    SHOWN.scope(shown, render)
}

/// The target in the header being drawn; empty on a page without History and
/// outside a page.
pub fn page_history_anchor() -> Html {
    if !SHOWN.try_with(|shown| *shown).unwrap_or(false) {
        return Html::EMPTY;
    }
    Html::render(&LivePanelAnchor { id: PAGE_HISTORY }).unwrap_or(Html::EMPTY)
}
