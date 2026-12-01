//! Per-account preferred display currency (`currency.display`): an optional
//! ISO 4217 current currency chosen by a signed-in person so pages can show
//! live-rate conversions alongside each record's stored currency without
//! changing stored amounts or historical rates.
use crate::{
    facade::{Checked, Conversion, Currencies, Currency, FieldError, Refusal, Request},
    DISPLAY_KEY,
};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_settings::Target;
use bilibi_tenancy::Scope;
use jiff::civil::Date;
use rust_decimal::Decimal;
use serde_json::json;
use tokio_postgres::GenericClient;

impl Currencies {
    /// The signed-in account's preferred display currency, or `None` when
    /// unset (pages then fall back to the record or reporting currency) or
    /// when called under a system principal or tenant-setup operator scope.
    pub async fn display_currency(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Option<Currency>> {
        if scope.principal().is_some() || scope.setup_operator().is_some() {
            return Ok(None);
        }
        let resolved = self
            .settings
            .get(client, scope, Target::User { company: None }, DISPLAY_KEY)
            .await?;
        match resolved.value.as_str().filter(|_| resolved.overridden) {
            Some(code) => self.get(client, scope, code).await,
            None => Ok(None),
        }
    }

    /// Converts `amount` from `from` into the viewer's preferred display
    /// currency at the rate on `on`. Returns `Ok(None)` when no preferred
    /// display currency is set; returns `Ok(Some(Err(Refusal::NoRate { .. })))`
    /// when no recent rate exists so callers fall back cleanly.
    pub async fn convert_to_display(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        amount: Decimal,
        from: &str,
        on: Date,
    ) -> Result<Option<std::result::Result<Conversion, Refusal>>> {
        let Some(display) = self.display_currency(client, scope).await? else {
            return Ok(None);
        };
        Ok(Some(
            self.convert(
                client,
                scope,
                &Request::new(amount, from, &display.code, on),
            )
            .await?,
        ))
    }

    pub(crate) fn require_display_writer(scope: &Scope) -> Result<()> {
        if scope.impersonator().is_some()
            || scope.principal().is_some()
            || scope.setup_operator().is_some()
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    pub(crate) async fn lock_display_currency(
        tx: &MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<()> {
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('core-currency-display-' || $1::text || ':' || $2::text, 0))",
                &[&scope.tenant().to_string(), &scope.user().to_string()],
            )
            .await?;
        Ok(())
    }

    async fn check_display_currency(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        code: Option<&str>,
    ) -> Result<Checked<Option<Currency>>> {
        Self::require_display_writer(scope)?;
        let Some(code) = code else {
            return Ok(Ok(None));
        };
        match self.get(client, scope, code).await? {
            Some(currency) if !currency.withdrawn => Ok(Ok(Some(currency))),
            Some(_) => Ok(Err(vec![FieldError {
                field: "code",
                message: "has been withdrawn from ISO 4217, so it cannot be a display currency"
                    .into(),
            }])),
            None => Ok(Err(vec![FieldError {
                field: "code",
                message: "is not a currency code".into(),
            }])),
        }
    }

    /// The preferred display currency a write would leave in place, without
    /// writing.
    pub async fn preview_display_currency(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        code: Option<&str>,
    ) -> Result<Checked<Option<Currency>>> {
        self.check_display_currency(client, scope, code).await
    }

    /// Sets or clears (`None`) the signed-in account's preferred display
    /// currency. Any current ISO 4217 currency is accepted; withdrawn and
    /// unknown codes are refused, and the preference does not mark the
    /// currency used by the tenant.
    pub async fn set_display_currency(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        code: Option<&str>,
    ) -> Result<Checked<Option<Currency>>> {
        let currency = match self.check_display_currency(tx.sql(), scope, code).await? {
            Ok(currency) => currency,
            Err(errors) => return Ok(Err(errors)),
        };
        let target = Target::User { company: None };
        match &currency {
            Some(currency) => {
                self.settings
                    .put(tx, scope, target, DISPLAY_KEY, json!(currency.code))
                    .await?
            }
            None => self.settings.delete(tx, scope, target, DISPLAY_KEY).await?,
        }
        Ok(Ok(currency))
    }
}
