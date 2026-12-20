//! The reader's dates and times, without asking every list to resolve them.
use bilibi_database::Result;
use bilibi_datetime::{DisplayContext, DisplayPolicy};
use bilibi_locale::Locales;
use bilibi_tenancy::Scope;
use std::sync::{Arc, OnceLock};

static POLICIES: OnceLock<(Arc<Locales>, Arc<DisplayPolicy>)> = OnceLock::new();

/// Bound once when the application is ready; the policies hold no tenant data
/// and read the reader's settings on every call.
pub(crate) fn bind(locale: Arc<Locales>, display: Arc<DisplayPolicy>) {
    let _ = POLICIES.set((locale, display));
}

pub(crate) async fn context(
    client: &tokio_postgres::Client,
    scope: &Scope,
) -> Result<DisplayContext> {
    let Some((locale, display)) = POLICIES.get() else {
        return Ok(DisplayContext::anonymous());
    };
    let locale = locale.resolve(client, scope, None).await?.locale;
    display.display(client, scope, None, locale).await
}
