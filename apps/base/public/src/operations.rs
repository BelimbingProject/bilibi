//! The public site operations agents may call (`base.public.*`): thin
//! adapters over the [`Public`] facade with the sealed scope the registry
//! proved. Every write is a reviewed safe write whose preview shares the
//! facade's checks; the Public site page calls the same contracts.
use crate::{
    sites::{Checked, LogoChange, SiteInput, MANAGE, VIEW},
    Public,
};
use bilibi_agent_api::found;
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub const SITE_GET: &str = "base.public.site.get";
pub const SITE_SET: &str = "base.public.site.set";
pub const HOSTNAME_ADD: &str = "base.public.hostname.add";
pub const HOSTNAME_REMOVE: &str = "base.public.hostname.remove";
const CALLBACK_LIST: &str = "base.public.callback.list";

static BOUND: OnceLock<Arc<Public>> = OnceLock::new();
pub(crate) fn bind(public: Arc<Public>) -> bilibi_module_registry::Result<()> {
    BOUND.set(public).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate public site binding".into())
    })
}
fn public() -> bilibi_agent_api::Result<&'static Public> {
    BOUND.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}
fn checked<T>(checked: Checked<T>) -> bilibi_agent_api::Result<T> {
    checked.map_err(bilibi_agent_api::invalid_fields)
}
fn site_input(input: &Value) -> SiteInput {
    SiteInput {
        address: bilibi_agent_api::text_field(input, "address"),
        title: bilibi_agent_api::text_field(input, "title"),
        enabled: input["enabled"].as_bool(),
        logo: match (
            input["remove_logo"].as_bool(),
            input["logo_asset_id"].as_i64(),
        ) {
            (Some(true), _) => LogoChange::Remove,
            (_, Some(id)) => LogoChange::Set(id),
            _ => LogoChange::Keep,
        },
        version: input["version"].as_i64(),
    }
}
fn hostname(input: &Value) -> String {
    bilibi_agent_api::text_field(input, "hostname")
}

struct Read;
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "base/public"
    }
    fn call<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let public = public()?;
            let client = _client.sql_client().await?;
            let site = public.site_of(client, scope).await.map_err(found)?;
            Ok(Output::Data(Data::Json(json!({
                "site": site.map(|site| site.to_json()),
            }))))
        })
    }
}

struct Callbacks;
impl ReadHandler for Callbacks {
    fn owner(&self) -> &'static str {
        "base/public"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let client = client.sql_client().await?;
            let callbacks = public()?.callbacks(client, scope).await.map_err(found)?;
            Ok(Output::Data(Data::Json(json!({
                "callbacks": callbacks.iter().map(|callback| callback.to_json()).collect::<Vec<_>>(),
            }))))
        })
    }
}

enum Write {
    Site,
    Add,
    Remove,
}
impl Write {
    async fn preview_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<Output> {
        let public = public()?;
        let value = match self {
            Self::Site => {
                let (before, after) = checked(
                    public
                        .preview_site(client, scope, &site_input(input))
                        .await
                        .map_err(found)?,
                )?;
                json!({
                    "summary": format!(
                        "Set the public site {} ({}){}",
                        after.title,
                        after.address,
                        if after.enabled { ", on" } else { ", off" }
                    ),
                    "before": before.map(|site| site.to_json()),
                    "after": after.to_json(),
                })
            }
            Self::Add => {
                let hostname = checked(
                    public
                        .preview_hostname(
                            client,
                            scope,
                            &hostname(input),
                            input["primary"].as_bool().unwrap_or(false),
                        )
                        .await
                        .map_err(found)?,
                )?;
                json!({
                    "summary": format!(
                        "Serve the public site at {}{}",
                        hostname.name,
                        if hostname.primary { " (primary: emailed links use it)" } else { "" }
                    ),
                    "after": {"hostname": hostname.name, "primary": hostname.primary},
                })
            }
            Self::Remove => {
                let site = public
                    .site_of(client, scope)
                    .await
                    .map_err(found)?
                    .ok_or(bilibi_agent_api::Error::NotFound)?;
                let name = hostname(input).trim().to_ascii_lowercase();
                let found = site
                    .hostnames
                    .iter()
                    .find(|h| h.name == name)
                    .ok_or(bilibi_agent_api::Error::NotFound)?;
                json!({
                    "summary": format!("Stop serving the public site at {}; links to it stop working", found.name),
                    "before": {"hostname": found.name, "primary": found.primary},
                })
            }
        };
        Ok(value.into())
    }
}
impl bilibi_agent_api::PreviewOn for Write {
    fn preview_on<'a, C: tokio_postgres::GenericClient + Sync>(
        &'a self,
        client: &'a C,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(Write::preview_on(self, client, scope, input))
    }
}
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "base/public"
    }
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::Add).then_some(bilibi_agent_api::CreatedRecord {
            kind: "public_hostname",
            id_pointer: "/hostname",
        })
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(crate::PAGE_PATH))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        bilibi_agent_api::preview_on(self, client, scope, input)
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let public = public()?;
            let value = match self {
                Self::Site => checked(
                    public
                        .set_site_in(tx, scope, &site_input(input))
                        .await
                        .map_err(found)?,
                )?
                .to_json(),
                Self::Add => {
                    let added = checked(
                        public
                            .add_hostname_in(
                                tx,
                                scope,
                                &hostname(input),
                                input["primary"].as_bool().unwrap_or(false),
                            )
                            .await
                            .map_err(found)?,
                    )?;
                    json!({"hostname": added.name, "primary": added.primary})
                }
                Self::Remove => {
                    let removed = checked(
                        public
                            .remove_hostname_in(tx, scope, &hostname(input))
                            .await
                            .map_err(found)?,
                    )?;
                    json!({"hostname": removed.name, "removed": true})
                }
            };
            Ok(Output::Data(Data::Json(value)))
        })
    }
}

fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn site_schema() -> Value {
    json!({"type":"object","required":["address","title"],"properties":{
        "address":{"type":"string","maxLength":63,"description":"The site's address, such as acme: lowercase letters, digits and inner hyphens, unique across the installation."},
        "title":{"type":"string","maxLength":120,"description":"The name visitors and customers see on the site's pages and in its emails."},
        "enabled":{"type":"boolean","description":"Turn the public site on or off. Leave it out to keep it as it is; a new site starts off. While off, every page of it answers 404."},
        "logo_asset_id":{"type":"integer","minimum":1,"description":"A PNG, JPEG, GIF or WebP image already stored in Media as this workspace's own. Store one with base.media.image.upload for public_site_logo. Leave it out to keep the logo."},
        "remove_logo":{"type":"boolean","description":"Remove the logo."},
        "version":{"type":"integer","minimum":1,"description":"The version you read; a site changed since is refused."},
    }})
}
fn hostname_schema() -> Value {
    json!({"type":"object","required":["hostname"],"properties":{
        "hostname":{"type":"string","maxLength":253,"description":"A name such as shop.example.com, without https:// or a port. Point its DNS at this installation's public address first."},
        "primary":{"type":"boolean","description":"Make it the primary hostname, which emailed links use. The first hostname is always primary."},
    }})
}
fn remove_schema() -> Value {
    json!({"type":"object","required":["hostname"],"properties":{
        "hostname":{"type":"string","maxLength":253,"description":"One of the site's hostnames. The primary one goes only when it is the last."},
    }})
}
fn site_output() -> Value {
    json!({"type":"object","description":"site: address, title, enabled, logo_asset_id, version and hostnames (hostname, primary), or null when none is set."})
}
fn callbacks_output() -> Value {
    json!({"type":"object","description":"callbacks: one per installed service that sends messages here, with service, address (null while the site is off or has no hostname), address_checked_at (when the provider last confirmed the address), last_received_at (the last signed message accepted) and latest_refusal (at and reason) while nothing newer succeeded. Times are UTC."})
}
fn record_output() -> Value {
    json!({"type":"object","description":"The saved record."})
}

const MODULE: &str = "base/public";
inventory::submit! { Contribution::new(DEFINITIONS, "base/public.agent", Provenance { module: MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: SITE_GET, title: "Read the public site", summary: "This tenant's public site: its address, title, whether it is on, and the hostnames it answers at.", keywords: &["public", "site", "hostname", "portal", "domain"], capability: VIEW, input: empty_schema, output: site_output, handler: Handler::Read(&Read), channels: Channels::Every, step_up: &[] },
        Operation { key: SITE_SET, title: "Set the public site", summary: "Set the public site's address and title, its logo, and whether it is on. A new site starts off; while off, every page of it answers 404.", keywords: &["public", "site", "title", "logo", "enable"], capability: MANAGE, input: site_schema, output: record_output, handler: Handler::SafeWrite(&Write::Site), channels: Channels::Every, step_up: &[] },
        Operation { key: HOSTNAME_ADD, title: "Add a public site hostname", summary: "Serve the public site at a hostname such as shop.example.com, or make one of its hostnames primary. The hostname names this workspace on the public listener, so it is unique across the installation.", keywords: &["public", "site", "hostname", "domain", "primary"], capability: MANAGE, input: hostname_schema, output: record_output, handler: Handler::SafeWrite(&Write::Add), channels: Channels::Every, step_up: &[] },
        Operation { key: HOSTNAME_REMOVE, title: "Remove a public site hostname", summary: "Stop serving the public site at one of its hostnames. Links already sent to it stop working.", keywords: &["public", "site", "hostname", "domain", "remove"], capability: MANAGE, input: remove_schema, output: record_output, handler: Handler::SafeWrite(&Write::Remove), channels: Channels::Every, step_up: &[] },
        Operation { key: CALLBACK_LIST, title: "List callback addresses", summary: "The webhook address to give each outside service that sends messages here, when the service last checked it, when the last signed message arrived, and why the latest one was refused.", keywords: &["webhook", "callback", "url", "provider", "verify", "signature"], capability: VIEW, input: empty_schema, output: callbacks_output, handler: Handler::Read(&Callbacks), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "base.public", title: "The public site", summary: "How a workspace's public site is named and turned on: its address, title, hostnames and whether it is on.", keywords: &["public", "site", "hostname", "portal"], capability: VIEW,
        body: "A workspace's customers, visitors and the people its emails reach use its public site, never the staff site. Set it with base.public.site.set: an address such as acme, the title people see, and enabled true to turn it on; it is off until then, and while off every page of it answers 404. Give it at least one hostname with base.public.hostname.add, such as shop.example.com, after its DNS points at the installation's public address: the hostname alone names this workspace on the public listener. The first hostname is primary, and emailed links (customer invitations, password resets, calendar feeds) use the primary one. Remove one with base.public.hostname.remove. Read everything with base.public.site.get. An outside service that sends messages here needs its callback address: base.public.callback.list gives it, with whether the service has checked it and why the latest message was refused. For each write, run the dry-run check, show the complete preview, wait for explicit approval, then commit the unchanged operations." }],
}) }

/// Public site logos for `base.media.image.upload`, stored as the Public
/// site page stores them and only for a person who may change the site.
struct Logo;
impl bilibi_media::ImageOwner for Logo {
    fn describe(&self) -> &'static str {
        "the public site's logo; save it with base.public.site.set logo_asset_id."
    }
    fn rules<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _target: &'a Value,
    ) -> bilibi_media::RulesFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_key(client.sql_client().await?, scope, MANAGE).await?;
            Ok(bilibi_media::ImageRules {
                directory: crate::sites::LOGO_DIRECTORY,
                max_bytes: crate::sites::LOGO_MAX_BYTES,
                types: bilibi_media::ImageTypes::RasterOrGif,
            })
        })
    }
    fn referenced_assets<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        tenant: i64,
        asset_ids: &'a [i64],
    ) -> bilibi_media::ReferencedFuture<'a> {
        Box::pin(async move {
            if asset_ids.is_empty() {
                return Ok(Vec::new());
            }
            let sql = client.sql_client().await?;
            let rows = sql
                .query(
                    "SELECT DISTINCT logo_asset_id \
                     FROM public_sites \
                     WHERE tenant_id = $1 AND logo_asset_id = ANY($2)",
                    &[&tenant, &asset_ids],
                )
                .await?;
            Ok(rows.into_iter().map(|row| row.get(0)).collect())
        })
    }
}
static LOGO: Logo = Logo;
inventory::submit! { Contribution::new(bilibi_media::IMAGE_DESTINATIONS, "public_site_logo", Provenance { module: "base/public", source: file!(), line: line!() }, &bilibi_media::ImageDestination { owner: &LOGO }) }
