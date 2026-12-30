//! The Callback addresses card on `/public-site`: where each provider sends
//! its messages on this site, and what last happened there.
use super::{render, SitePage};
use crate::{callbacks::CallbackAddress, sites::Site};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    BuiltinColumn, Cluster, CopyButton, FlexRow, FlexTable, Html, IconButton, Instant,
};
use std::time::SystemTime;

pub(super) fn builtins() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("service", "Service"),
        BuiltinColumn::new("address", "Address"),
        BuiltinColumn::new("checked", "Address checked"),
        BuiltinColumn::new("received", "Last received"),
        BuiltinColumn::new("latest_refusal", "Latest refusal"),
    ]
}

/// Why the site has no address yet, with what to do about it.
pub(super) fn no_origin(site: Option<&Site>) -> &'static str {
    match site {
        None => "Set up the site first.",
        Some(site) if site.primary().is_none() => "Add a hostname below.",
        Some(site) if !site.enabled => "Turn the site on to use the primary hostname.",
        Some(_) => "This installation has no public listener yet.",
    }
}

/// The address and its copy button, never broken apart on a wide screen: the
/// other columns wrap instead.
#[derive(Template)]
#[template(
    source = r#"<span class="sm:whitespace-nowrap">{{ line }}</span>"#,
    ext = "html"
)]
struct AddressLine {
    line: Html,
}

/// The datetime tag through the shared instant markup.
#[derive(Template)]
#[template(
    source = r#"{% import "flex_table.html" as flex %}{% call flex::instant(id="", i=i) %}{% endcall %}"#,
    ext = "html"
)]
struct TimeTag {
    i: Instant,
}
fn at(display: &DisplayContext, at: Option<SystemTime>, never: &str) -> Result<Html> {
    let Some(at) = at else {
        return Ok(Html::text(never));
    };
    let at = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    let shown = display.render(at, Format::DateTime, Precision::Minute);
    render(TimeTag {
        i: Instant::new(
            &shown.iso,
            &shown.text,
            &shown.company,
            &shown.utc,
            shown.mode.as_str(),
        ),
    })
}

impl SitePage {
    /// Empty while no installed module takes a provider's callbacks.
    pub(super) async fn callback_list(
        &mut self,
        db: &Db,
        scope: &Scope,
        site: Option<&Site>,
    ) -> Result<Html> {
        let client = db.get().await?;
        let callbacks = self.pages.public.callbacks(&**client, scope).await?;
        if callbacks.is_empty() {
            return Ok(Html::EMPTY);
        }
        let locale = self
            .pages
            .locales
            .resolve(&**client, scope, None)
            .await?
            .locale;
        let display = self
            .pages
            .display
            .display(&**client, scope, None, locale)
            .await?;
        // The history is Integration's page, which would refuse anyone else.
        let history = bilibi_authz::holds(&**client, scope, bilibi_integration::LIST).await?;
        self.callbacks
            .load(&callbacks, |callback| callback.seen.identifier.to_owned());
        let mut rows = Vec::with_capacity(callbacks.len());
        for CallbackAddress { address, seen } in &callbacks {
            let id = format!("public-site-callback-{}", seen.identifier);
            let copy = format!("{id}-copy");
            let address = match address {
                // In the line of text, so the button stays at a long address's end.
                Some(address) => {
                    let mut line = Html::text(&format!("{address} "));
                    line.push(&render(CopyButton {
                        id: &copy,
                        text: address,
                        label: "Copy address",
                    })?);
                    render(AddressLine { line })?
                }
                None => Html::text(no_origin(site)),
            };
            let refusal = match seen.refusal {
                Some((when, refusal)) => render(Cluster {
                    parts: vec![
                        Html::text(refusal.text()),
                        self::at(&display, Some(when), "")?,
                    ],
                })?,
                None => Html::EMPTY,
            };
            let never = if seen.receives_deliveries {
                "Not yet"
            } else {
                "—"
            };
            let mut row = FlexRow::new(seen.identifier.to_owned())
                .slot("service", Html::text(seen.name))
                .slot("address", address)
                .slot("checked", self::at(&display, seen.checked_at, "—")?)
                .slot("received", self::at(&display, seen.received_at, never)?)
                .slot("latest_refusal", refusal);
            if history {
                let link = format!("{id}-history");
                row.actions = render(IconButton {
                    id: &link,
                    href: &seen.history_path(),
                    aria_label: &format!("Call history for {}", seen.name),
                    class: "ui-named-action",
                    ..IconButton::new("history", "Call history")
                })?;
            }
            row.dom_id = Some(id);
            rows.push(row);
        }
        let mut table =
            FlexTable::new("public-site-callbacks", self.callbacks.flex_columns(), rows);
        table.event = "callbacks-grid";
        table.phone_columns = vec![
            "service",
            "address",
            "checked",
            "received",
            "latest_refusal",
        ];
        self.callbacks.apply_to(&mut table);
        table.framed = false;
        table.actions = history;
        table.caption = "Callback addresses";
        render(table)
    }
}
