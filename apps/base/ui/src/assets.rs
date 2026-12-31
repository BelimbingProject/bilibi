//! Embedded public assets, with digest URLs. Hash the final served bytes, including local references
//! and the live transport's limits; never hash request input.
use askama::Template;
use bilibi_module_registry::{Catalog, Consumer, Entry, RegistryError};
use sha2::{Digest, Sha256};
use std::{borrow::Cow, collections::BTreeSet, sync::OnceLock};

/// Module-owned public assets served by the generic Web asset route.
pub const PUBLIC_ASSETS: &str = "base/ui.public-assets";

/// A self-contained asset contributed by a module. The optional CSP is for
/// HTML documents with stricter or different needs than Bilibi pages, such as
/// sandboxed MCP App documents. It never changes the host page policy.
pub struct PublicAsset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub bytes: &'static [u8],
    pub content_security_policy: Option<&'static str>,
}

/// The bounded embedded asset catalogue. Templates use `url`; the HTTP host
/// uses `get` and grants immutable caching only for the matching version.
pub struct Assets;
impl Assets {
    pub fn get(path: &str) -> Option<&'static StaticAsset> {
        sprites()
            .iter()
            .chain(catalogue().iter())
            .find(|asset| asset.path == path)
    }

    pub fn url(path: &str) -> &'static str {
        &Self::get(path).expect("registered UI asset").url
    }

    /// One name for the stylesheet and scripts `templates/document.html`
    /// loads, stamped on that document as `<meta name="bilibi-assets">`. A
    /// page opened in place keeps the document it was loaded with, so the
    /// live transport sends this with a page and the browser loads the next
    /// page in full once it differs (an update replaced the scripts).
    pub fn document_version() -> &'static str {
        static VERSION: OnceLock<String> = OnceLock::new();
        VERSION.get_or_init(|| {
            let mut digest = Sha256::new();
            for path in [
                "/assets/app.css",
                "/assets/live.js",
                "/assets/ui.js",
                "/assets/hooks.js",
                "/assets/shell.js",
                "/assets/topbar.js",
            ] {
                digest.update(Self::url(path).as_bytes());
            }
            digest.finalize()[..8]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        })
    }

    /// Returns the versioned URL for an SVG icon sprite without initializing
    /// the full asset catalogue (which renders templates that call `ui::icon`).
    pub fn sprite_url(path: &str) -> &'static str {
        &sprites()
            .iter()
            .find(|asset| asset.path == path)
            .expect("registered icon sprite")
            .url
    }
}

fn sprites() -> &'static [StaticAsset; 4] {
    static SPRITES: OnceLock<[StaticAsset; 4]> = OnceLock::new();
    SPRITES.get_or_init(|| {
        let mut list = Vec::with_capacity(4);
        for (path, bytes) in [
            (
                "/assets/icons.svg",
                &include_bytes!(concat!(env!("OUT_DIR"), "/icons.svg"))[..],
            ),
            (
                "/assets/icons-solid.svg",
                &include_bytes!(concat!(env!("OUT_DIR"), "/icons-solid.svg"))[..],
            ),
            (
                "/assets/icons-mini.svg",
                &include_bytes!(concat!(env!("OUT_DIR"), "/icons-mini.svg"))[..],
            ),
            (
                "/assets/icons-micro.svg",
                &include_bytes!(concat!(env!("OUT_DIR"), "/icons-micro.svg"))[..],
            ),
        ] {
            add(&mut list, path, "image/svg+xml", bytes);
        }
        list.try_into().ok().expect("four icon sprites")
    })
}

pub struct StaticAsset {
    path: &'static str,
    url: String,
    version: String,
    pub content_type: &'static str,
    pub bytes: Cow<'static, [u8]>,
    pub content_security_policy: Option<&'static str>,
}
impl StaticAsset {
    pub fn version(&self) -> &str {
        &self.version
    }
}

fn add(
    assets: &mut Vec<StaticAsset>,
    path: &'static str,
    content_type: &'static str,
    bytes: impl Into<Cow<'static, [u8]>>,
) {
    add_with_policy(assets, path, content_type, bytes, None);
}

fn add_with_policy(
    assets: &mut Vec<StaticAsset>,
    path: &'static str,
    content_type: &'static str,
    bytes: impl Into<Cow<'static, [u8]>>,
    content_security_policy: Option<&'static str>,
) {
    let bytes = bytes.into();
    let version = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assets.push(StaticAsset {
        path,
        url: format!("{path}?v={version}"),
        version,
        content_type,
        bytes,
        content_security_policy,
    });
}

fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    let mut paths = BTreeSet::new();
    for entry in entries {
        let asset = entry.get::<PublicAsset>()?;
        if !asset.path.starts_with("/assets/")
            || asset.path[8..].contains('/')
            || asset.path.contains(['?', '#'])
            || asset.bytes.len() > 2 * 1024 * 1024
            || asset.content_type.is_empty()
            || !paths.insert(asset.path)
        {
            return Err(RegistryError::Contribution(format!(
                "invalid or duplicate public asset {} at {}:{}",
                asset.path, entry.provenance.source, entry.provenance.line
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<PublicAsset>(PUBLIC_ASSETS, "base/ui", validate) }

fn references(source: &str, assets: &[StaticAsset]) -> Vec<u8> {
    let mut text = source.to_owned();
    for asset in assets {
        text = text.replace(asset.path, &asset.url);
    }
    text.into_bytes()
}

fn catalogue() -> &'static [StaticAsset] {
    static ASSETS: OnceLock<Vec<StaticAsset>> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let mut assets = Vec::new();
        for (path, content_type, bytes) in [
            (
                "/fonts/instrument-sans-variable.woff2",
                "font/woff2",
                &include_bytes!("../assets/static/fonts/instrument-sans-variable.woff2")[..],
            ),
            (
                "/fonts/instrument-sans-variable-italic.woff2",
                "font/woff2",
                &include_bytes!("../assets/static/fonts/instrument-sans-variable-italic.woff2")[..],
            ),
            (
                "/fonts/OFL.txt",
                "text/plain; charset=utf-8",
                &include_bytes!("../assets/static/fonts/OFL.txt")[..],
            ),
            (
                "/fonts/lexend-wordmark.woff2",
                "font/woff2",
                &include_bytes!("../assets/static/fonts/lexend-wordmark.woff2")[..],
            ),
            (
                "/fonts/OFL-Lexend.txt",
                "text/plain; charset=utf-8",
                &include_bytes!("../assets/static/fonts/OFL-Lexend.txt")[..],
            ),
            (
                "/assets/mail-frame.css",
                "text/css; charset=utf-8",
                &include_bytes!("../assets/static/mail-frame.css")[..],
            ),
            (
                "/assets/logo.svg",
                "image/svg+xml",
                &include_bytes!("../assets/static/logo.svg")[..],
            ),
            (
                "/assets/brand-icon-lime.svg",
                "image/svg+xml",
                &include_bytes!("../assets/static/brand-icon-lime.svg")[..],
            ),
            (
                "/assets/brand-icon-teal.svg",
                "image/svg+xml",
                &include_bytes!("../assets/static/brand-icon-teal.svg")[..],
            ),
            (
                "/assets/brand-icon-cyan.svg",
                "image/svg+xml",
                &include_bytes!("../assets/static/brand-icon-cyan.svg")[..],
            ),
            (
                "/assets/brand-icon-indigo.svg",
                "image/svg+xml",
                &include_bytes!("../assets/static/brand-icon-indigo.svg")[..],
            ),
            (
                "/assets/brand-icon-violet.svg",
                "image/svg+xml",
                &include_bytes!("../assets/static/brand-icon-violet.svg")[..],
            ),
            (
                "/assets/brand-icon-fuchsia.svg",
                "image/svg+xml",
                &include_bytes!("../assets/static/brand-icon-fuchsia.svg")[..],
            ),
            (
                "/favicon.svg",
                "image/svg+xml",
                &include_bytes!("../assets/static/favicon.svg")[..],
            ),
            (
                "/favicon.ico",
                "image/x-icon",
                &include_bytes!("../assets/static/favicon.ico")[..],
            ),
        ] {
            add(&mut assets, path, content_type, bytes);
        }
        for (path, script) in [
            ("/assets/ui.js", ui_js()),
            ("/assets/shell.js", shell_js()),
            ("/assets/hooks.js", hooks_js()),
            ("/assets/topbar.js", topbar_js()),
            ("/assets/ui-feedback-driver.js", feedback_driver_js()),
        ] {
            add(
                &mut assets,
                path,
                "text/javascript; charset=utf-8",
                String::from(script).into_bytes(),
            );
        }
        add(
            &mut assets,
            "/assets/live.js",
            "text/javascript; charset=utf-8",
            String::from(live_js()).into_bytes(),
        );
        // Version fonts before the CSS, and CSS before the static HTML: a changed
        // dependency changes the referring asset's bytes and hence its URL too.
        let css = references(&css(), &assets);
        add(
            &mut assets,
            "/assets/app.css",
            "text/css; charset=utf-8",
            css,
        );
        let specimen = references(
            &AssetSpecimen.render().expect("embedded UI asset specimen"),
            &assets,
        );
        add(
            &mut assets,
            "/assets/ui-specimen.html",
            "text/html; charset=utf-8",
            specimen,
        );
        let modules = bilibi_module_registry::discover().expect("module descriptors");
        let catalog = Catalog::discover(&modules).expect("validated contribution catalog");
        for entry in catalog
            .entries::<PublicAsset>(PUBLIC_ASSETS)
            .expect("public asset contributions")
        {
            let asset = entry.get::<PublicAsset>().expect("validated public asset");
            if assets
                .iter()
                .any(|registered| registered.path == asset.path)
            {
                panic!("public asset {} shadows a built-in UI asset", asset.path);
            }
            add_with_policy(
                &mut assets,
                asset.path,
                asset.content_type,
                asset.bytes,
                asset.content_security_policy,
            );
        }
        assets
    })
}
/// A development build reads the generated stylesheet and scripts from the
/// development asset directory instead of embedding them, so a style edit
/// shows without a Rust rebuild. A release build embeds them.
#[cfg(bilibi_dev_assets)]
macro_rules! source {
    ($name:literal, $embedded:expr) => {
        dev_source($name)
    };
}
#[cfg(not(bilibi_dev_assets))]
macro_rules! source {
    ($name:literal, $embedded:expr) => {
        Cow::Borrowed($embedded)
    };
}

#[cfg(bilibi_dev_assets)]
fn dev_source(name: &str) -> Cow<'static, str> {
    let directory = std::env::var_os("BILIBI_DEV_ASSETS")
        .expect("BILIBI_DEV_ASSETS names the development asset directory");
    match std::fs::read_to_string(std::path::Path::new(&directory).join(name)) {
        Ok(text) => Cow::Owned(text),
        Err(error) => {
            eprintln!("Could not read the development asset {name}: {error}");
            Cow::Borrowed("")
        }
    }
}

fn css() -> Cow<'static, str> {
    source!("app.css", include_str!(env!("BILIBI_EMBEDDED_CSS")))
}
fn live_js() -> Cow<'static, str> {
    // One function cut into files, so they are joined with nothing between.
    let script = [
        source!("live.js", include_str!("../assets/live.js")),
        source!("live_replies.js", include_str!("../assets/live_replies.js")),
        source!("live_patch.js", include_str!("../assets/live_patch.js")),
        source!("live_intents.js", include_str!("../assets/live_intents.js")),
        source!(
            "live_navigation.js",
            include_str!("../assets/live_navigation.js")
        ),
    ]
    .iter()
    .map(AsRef::as_ref)
    .collect::<String>();
    Cow::Owned(
        script
            .replace(
                "__BILIBI_EVENT_LIMIT__",
                &crate::LIVE_EVENT_LIMIT.to_string(),
            )
            .replace(
                "__BILIBI_EVENT_TOO_LARGE__",
                &serde_json::to_string(crate::LIVE_EVENT_TOO_LARGE).expect("static refusal"),
            ),
    )
}
/// The hook controllers of the feedback, dialog and tab components.
fn shell_js() -> Cow<'static, str> {
    source!("shell.js", include_str!("../assets/shell.js"))
}
fn ui_js() -> Cow<'static, str> {
    source!("ui.js", include_str!("../assets/ui.js"))
}
/// The `data-hook` browser behaviour of the shared form controls, the inline
/// editors, tiling, the flexible table, timestamp display (`DateTime`,
/// `BrowserTimeZone`), the calendar and board (`Calendar`, `Board`) and the
/// live file input and preview (`FileUpload`, `UploadPreview`).
fn hooks_js() -> Cow<'static, str> {
    join_scripts(&[
        source!("hooks.js", include_str!("../assets/hooks.js")),
        source!("code_input.js", include_str!("../assets/code_input.js")),
        source!("colour_input.js", include_str!("../assets/colour_input.js")),
        source!("combobox.js", include_str!("../assets/combobox.js")),
        source!("secrets.js", include_str!("../assets/secrets.js")),
        source!("disclosure.js", include_str!("../assets/disclosure.js")),
        source!("widgets.js", include_str!("../assets/widgets.js")),
        source!("step_up_code.js", include_str!("../assets/step_up_code.js")),
        source!(
            "confirm_phrase.js",
            include_str!("../assets/confirm_phrase.js")
        ),
        source!("clipboard.js", include_str!("../assets/clipboard.js")),
        source!("date_input.js", include_str!("../assets/date_input.js")),
        source!("filter_sheet.js", include_str!("../assets/filter_sheet.js")),
        source!("switch_input.js", include_str!("../assets/switch_input.js")),
        source!("chat.js", include_str!("../assets/chat.js")),
        source!("chart_fit.js", include_str!("../assets/chart_fit.js")),
        source!("inline.js", include_str!("../assets/inline.js")),
        source!("upload.js", include_str!("../assets/upload.js")),
        source!("tiling.js", include_str!("../assets/tiling.js")),
        source!("drops.js", include_str!("../assets/drops.js")),
        source!("flex_table.js", include_str!("../assets/flex_table.js")),
        source!("worksheet.js", include_str!("../assets/worksheet.js")),
        source!("datetime.js", include_str!("../assets/datetime.js")),
        source!("calendar.js", include_str!("../assets/calendar.js")),
        source!("board.js", include_str!("../assets/board.js")),
        source!("app_frame.js", include_str!("../assets/app_frame.js")),
    ])
}
/// The vendored page-loading bar (MIT), shown by live.js for page-level round trips.
fn topbar_js() -> Cow<'static, str> {
    source!("topbar.js", include_str!("../assets/vendor/topbar.js"))
}
fn feedback_driver_js() -> Cow<'static, str> {
    source!(
        "ui-feedback-driver.js",
        include_str!("../assets/static/ui-feedback-driver.js")
    )
}

/// Concatenate scripts, keeping two semicolon-free IIFEs apart.
fn join_scripts(scripts: &[Cow<'static, str>]) -> Cow<'static, str> {
    if let [only] = scripts {
        return only.clone();
    }
    let mut joined = String::new();
    for script in scripts {
        if !joined.is_empty() {
            joined.push_str("\n;\n");
        }
        joined.push_str(script);
    }
    Cow::Owned(joined)
}

/// A development-only asset read from disk for one request.
pub struct DevAsset {
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

/// Development only: the generated stylesheet or a script from
/// `BILIBI_DEV_ASSETS`, processed as its embedded form is. A release build
/// returns None and serves the embedded catalogue.
#[cfg(bilibi_dev_assets)]
pub fn dev_asset(path: &str) -> Option<DevAsset> {
    const JS: &str = "text/javascript; charset=utf-8";
    let (content_type, text) = match path {
        "/assets/app.css" => ("text/css; charset=utf-8", css()),
        "/assets/live.js" => (JS, live_js()),
        "/assets/hooks.js" => (JS, hooks_js()),
        "/assets/shell.js" => (JS, shell_js()),
        "/assets/ui.js" => (JS, ui_js()),
        "/assets/topbar.js" => (JS, topbar_js()),
        "/assets/ui-feedback-driver.js" => (JS, feedback_driver_js()),
        _ => return None,
    };
    let bytes = if path == "/assets/app.css" {
        references(&text, catalogue())
    } else {
        String::from(text).into_bytes()
    };
    Some(DevAsset {
        content_type,
        bytes,
    })
}

#[cfg(not(bilibi_dev_assets))]
pub fn dev_asset(_path: &str) -> Option<DevAsset> {
    None
}

#[derive(Template)]
#[template(path = "ui_asset_specimen.html")]
struct AssetSpecimen;
