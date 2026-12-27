//! Verified Bilibi page links for completed writes.
//!
//! Write handlers declare the mounted GET staff page (`ResultPage`) where a
//! person sees the result of the write. After commit, `Plans` resolves the
//! parameters from the committed input/output, checks that the route is
//! mounted in `ROUTES` and that the person in `scope` may open it, and builds
//! `path`, `url`, `links` and the unprompted `next` instruction.
use crate::Result;
use bilibi_module_registry::{
    contributions::{Access, Method, Route},
    RegistryError,
};
use bilibi_settings::Settings;
use bilibi_tenancy::{AccountKind, PartyProofs, Scope};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;

const GLOBAL_SETTINGS_MANAGE: &str = "base.settings.global.manage";
const MAX_NEXT_URLS: usize = 10;

/// Mounted GET staff page (and record when there is one) where the person sees
/// the result of a completed write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResultPage {
    /// Exact route pattern as contributed in `ROUTES`, e.g. `"/contacts/{id}"`.
    pub route: &'static str,
    /// Shorthand binding for `{id}` when `route` carries `{id}`.
    pub id: Option<PageParam>,
    /// Bindings for named `{param}` segments in `route`.
    pub params: &'static [(&'static str, PageParam)],
    /// Optional query parameters `(name, source)` appended when resolved.
    pub query: &'static [(&'static str, PageParam)],
    /// Optional `#fragment` appended to the path.
    pub fragment: Option<&'static str>,
}

/// How one route or query parameter is read from a committed write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageParam {
    /// JSON pointer into the owner's committed `Output` value.
    Result(&'static str),
    /// JSON pointer into the operation's resolved `input` value.
    Input(&'static str),
    /// Try `Result` pointer first, then `Input` pointer.
    ResultOrInput(&'static str, &'static str),
    /// Fixed literal string (for example a tab query parameter).
    Literal(&'static str),
}

impl ResultPage {
    /// A fixed page without path parameters, such as `"/settings/profile"`.
    pub const fn fixed(route: &'static str) -> Self {
        Self {
            route,
            id: None,
            params: &[],
            query: &[],
            fragment: None,
        }
    }

    /// A record page carrying `{id}` filled from the committed output at `id_pointer`.
    pub const fn record(route: &'static str, id_pointer: &'static str) -> Self {
        Self {
            route,
            id: Some(PageParam::Result(id_pointer)),
            params: &[],
            query: &[],
            fragment: None,
        }
    }

    /// A record page carrying `{id}` filled from the resolved input at `id_pointer`.
    pub const fn record_input(route: &'static str, id_pointer: &'static str) -> Self {
        Self {
            route,
            id: Some(PageParam::Input(id_pointer)),
            params: &[],
            query: &[],
            fragment: None,
        }
    }

    /// A record page carrying `{id}` filled from `result_pointer`, falling back to `input_pointer`.
    pub const fn record_either(
        route: &'static str,
        result_pointer: &'static str,
        input_pointer: &'static str,
    ) -> Self {
        Self {
            route,
            id: Some(PageParam::ResultOrInput(result_pointer, input_pointer)),
            params: &[],
            query: &[],
            fragment: None,
        }
    }

    /// A page with explicit `(param, source)` bindings (for `{code}`, `{slug}`, etc.).
    pub const fn new(route: &'static str, params: &'static [(&'static str, PageParam)]) -> Self {
        Self {
            route,
            id: None,
            params,
            query: &[],
            fragment: None,
        }
    }

    /// Attach optional query parameters `(name, source)`.
    pub const fn with_query(self, query: &'static [(&'static str, PageParam)]) -> Self {
        Self { query, ..self }
    }

    /// Attach a `#fragment` (without the leading `#`).
    pub const fn with_fragment(self, fragment: &'static str) -> Self {
        Self {
            fragment: Some(fragment),
            ..self
        }
    }
}

pub(crate) fn validate(
    key: &str,
    page: &ResultPage,
    routes: &BTreeMap<&'static str, &'static Route>,
) -> bilibi_module_registry::Result<()> {
    if !page.route.starts_with('/') || page.route.contains(['?', '#']) {
        return Err(RegistryError::Contribution(format!(
            "agent operation {key} declares invalid result page route {}",
            page.route
        )));
    }
    let mut seen = BTreeSet::new();
    if page.id.is_some() {
        seen.insert("id");
    }
    for (name, _) in page.params {
        if name.is_empty() || !seen.insert(*name) {
            return Err(RegistryError::Contribution(format!(
                "agent operation {key} duplicates result page param {name}"
            )));
        }
    }
    for param in page
        .route
        .split('/')
        .filter_map(|seg| seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')))
    {
        if !seen.contains(param) {
            return Err(RegistryError::Contribution(format!(
                "agent operation {key} result page {} does not bind {{{param}}}",
                page.route
            )));
        }
    }
    if let Some(fragment) = page.fragment {
        if fragment.is_empty()
            || fragment.contains('#')
            || fragment.chars().any(char::is_whitespace)
        {
            return Err(RegistryError::Contribution(format!(
                "agent operation {key} declares invalid result page fragment {fragment}"
            )));
        }
    }
    if let Some(route) = routes.get(page.route) {
        if route.method != Method::Get || route.access.portal() {
            return Err(RegistryError::Contribution(format!(
                "agent operation {key} result page {} must be a staff GET route",
                page.route
            )));
        }
    }
    Ok(())
}

pub(crate) struct CommittedStep<'a> {
    pub key: &'a str,
    pub title: &'a str,
    pub owner: &'static dyn crate::WriteHandler,
    pub input: &'a Value,
    pub output: &'a Value,
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedLink {
    pub operation: String,
    pub title: String,
    pub path: String,
    pub url: String,
}

pub(crate) async fn resolve_committed(
    tx: &Transaction<'_>,
    routes: &BTreeMap<&'static str, &'static Route>,
    settings: &Settings,
    parties: &PartyProofs,
    scope: &Scope,
    origin: &str,
    steps: &[CommittedStep<'_>],
) -> Result<Vec<Option<ResolvedLink>>> {
    let mut resolved = vec![None; steps.len()];
    if scope.setup_operator().is_some() || scope.user() <= 0 || scope.principal().is_some() {
        return Ok(resolved);
    }
    let mut candidates: Vec<(usize, &'static Route, String)> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        if let Some((route, path)) = declared_page(routes, step) {
            candidates.push((index, route, path));
            continue;
        }
        // The declared page could not be read from this write, but the
        // operation may itself have returned where the record can be seen.
        // It is only a link when it names a mounted route, and that route
        // still has to admit the caller.
        if let Some((route, path)) = returned_page(routes, origin, step.output) {
            candidates.push((index, route, path));
        }
    }
    if candidates.is_empty() {
        return Ok(resolved);
    }
    let access = ViewerAccess::load(tx, settings, parties, scope, &candidates).await?;
    let base = origin.trim_end_matches('/');
    for (index, route, path) in candidates {
        if access.admits(route.access) {
            let url = format!("{base}{path}");
            resolved[index] = Some(ResolvedLink {
                operation: steps[index].key.to_owned(),
                title: steps[index].title.to_owned(),
                path,
                url,
            });
        }
    }
    Ok(resolved)
}

/// Only link a currently readable record when its staff page still admits this viewer.
pub(crate) async fn receipt_links(
    tx: &Transaction<'_>,
    plans: &crate::plans::Plans,
    scope: &Scope,
    origin: &str,
    results: &mut [Value],
    links: &mut Vec<Value>,
) -> Result<()> {
    let mut candidates = Vec::new();
    for (index, result) in results.iter_mut().enumerate() {
        let page = returned_page(&plans.registry.routes, origin, result);
        if let Some(fields) = result.as_object_mut() {
            fields.remove("path");
        }
        if let Some((route, path)) = page {
            candidates.push((index, route, path));
        }
    }
    if candidates.is_empty()
        || scope.setup_operator().is_some()
        || scope.user() <= 0
        || scope.principal().is_some()
    {
        return Ok(());
    }
    let access =
        ViewerAccess::load(tx, &plans.settings, &plans.parties, scope, &candidates).await?;
    let mut seen = BTreeSet::new();
    for (index, route, path) in candidates {
        if access.admits(route.access) {
            let url = format!("{}{path}", origin.trim_end_matches('/'));
            results[index]["path"] = json!(path);
            results[index]["url"] = json!(url);
            if seen.insert(path.clone()) {
                links.push(json!({"path":path, "url":url}));
            }
        }
    }
    Ok(())
}

/// The page the write handler declared, when the route is mounted and every
/// parameter can be read from the committed step.
pub(crate) fn declared_page(
    routes: &BTreeMap<&'static str, &'static Route>,
    step: &CommittedStep<'_>,
) -> Option<(&'static Route, String)> {
    let page = step.owner.resolve_page(step.input, step.output)?;
    let route = routes.get(page.route).copied()?;
    let path = render_path(&page, step.input, step.output)?;
    Some((route, path))
}

/// Where an operation's own committed output says the work can be seen:
/// `path`, `links.path` or `record.path`, else `url` or `links.url`, matched
/// to a mounted route. A portal route matches too, so the caller's access
/// check refuses it like any other page it may not open.
fn returned_page(
    routes: &BTreeMap<&'static str, &'static Route>,
    origin: &str,
    output: &Value,
) -> Option<(&'static Route, String)> {
    let origin = origin.trim_end_matches('/');
    let raw = ["/path", "/links/path", "/record/path", "/url", "/links/url"]
        .iter()
        .find_map(|pointer| output.pointer(pointer).and_then(Value::as_str))?;
    // The whole returned page, query and fragment included, is one line of
    // printable text: no control byte, space, delete or backslash.
    if raw
        .bytes()
        .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'\\')
    {
        return None;
    }
    let path = match raw.strip_prefix(origin) {
        Some(path) => path,
        None if raw.starts_with("http://") || raw.starts_with("https://") => return None,
        None => raw,
    };
    if !path.starts_with('/') || path.starts_with("//") {
        return None;
    }
    let bare = path.split(['?', '#']).next().unwrap_or(path);
    let route = routes
        .values()
        .copied()
        .filter(|route| route_matches(route.path, bare))
        .min_by_key(|route| route.path.matches('{').count())?;
    Some((route, path.to_owned()))
}

/// Whether a mounted route pattern (`/contacts/{id}`) serves `path`. The
/// first segment of a path that starts with `/` is empty on both sides, so a
/// literal segment matches exactly and only a parameter needs a value.
fn route_matches(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    pattern.len() == path.len()
        && pattern.iter().zip(&path).all(|(pattern, segment)| {
            pattern == segment
                || (pattern.starts_with('{') && pattern.ends_with('}') && parameter(segment))
        })
}

/// A value a `{param}` segment may hold: something that names one record,
/// never a relative hop or an encoded separator (`.`/`..`, `%2e`, `%2f`,
/// `%5c`, in any case).
fn parameter(segment: &str) -> bool {
    if segment.is_empty() || matches!(segment, "." | "..") {
        return false;
    }
    let lower = segment.to_ascii_lowercase();
    !["%2e", "%2f", "%5c"]
        .iter()
        .any(|encoded| lower.contains(encoded))
}

struct ViewerAccess {
    capabilities: BTreeSet<&'static str>,
    operator: bool,
    owner: bool,
    core_admin: bool,
    delegated_company: bool,
    work_capabilities: BTreeSet<&'static str>,
}

impl ViewerAccess {
    async fn load(
        tx: &Transaction<'_>,
        settings: &Settings,
        parties: &PartyProofs,
        scope: &Scope,
        candidates: &[(usize, &'static Route, String)],
    ) -> Result<Self> {
        let effective = bilibi_authz::effective_grants(tx, scope).await?;
        let operator = effective.operator
            && scope.principal().is_none()
            && scope.actor().kind() == AccountKind::Staff;
        let mut need_core_admin = false;
        let mut need_delegated = false;
        let mut work_checks: BTreeSet<&'static str> = BTreeSet::new();
        for (_, route, _) in candidates {
            match route.access.base() {
                Access::OperatorCapability(bilibi_system_instance::INSTANCE_MANAGE) => {
                    need_core_admin = true;
                }
                Access::OperatorCapability(GLOBAL_SETTINGS_MANAGE) => {
                    need_delegated = true;
                }
                Access::Capability(key)
                    if scope.current_company().is_none() && !effective.allowed.contains(key) =>
                {
                    work_checks.insert(key);
                }
                Access::AnyOf(keys)
                    if scope.current_company().is_none()
                        && !keys.iter().any(|k| effective.allowed.contains(k)) =>
                {
                    for &key in keys {
                        work_checks.insert(key);
                    }
                }
                _ => {}
            }
        }
        let core_admin = if need_core_admin && operator {
            bilibi_system_instance::core_administrator(tx, scope).await?
        } else {
            false
        };
        let delegated_company = if need_delegated {
            has_delegated_company(settings, parties, tx, scope).await?
        } else {
            false
        };
        let mut work_capabilities = BTreeSet::new();
        for key in work_checks {
            if !parties
                .work_organisations(tx, scope, &[key])
                .await?
                .is_empty()
            {
                work_capabilities.insert(key);
            }
        }
        Ok(Self {
            capabilities: effective.allowed,
            operator,
            owner: effective.owner,
            core_admin,
            delegated_company,
            work_capabilities,
        })
    }

    fn admits(&self, access: Access) -> bool {
        let held =
            |key: &str| self.capabilities.contains(key) || self.work_capabilities.contains(key);
        match access.base() {
            Access::SignedIn => true,
            Access::Capability(key) => held(key),
            Access::AnyOf(keys) => keys.iter().any(|key| held(key)),
            Access::Operator => self.operator,
            Access::OperatorCapability(bilibi_system_instance::INSTANCE_MANAGE) => {
                self.operator
                    && self
                        .capabilities
                        .contains(bilibi_system_instance::INSTANCE_MANAGE)
                    && self.core_admin
            }
            Access::OperatorCapability(GLOBAL_SETTINGS_MANAGE) => {
                (self.operator && self.capabilities.contains(GLOBAL_SETTINGS_MANAGE))
                    || self.delegated_company
            }
            Access::OperatorCapability(key) => self.operator && self.capabilities.contains(key),
            Access::Owner => self.owner,
            Access::Portal(_) | Access::StepUp { .. } => false,
        }
    }
}

async fn has_delegated_company(
    settings: &Settings,
    parties: &PartyProofs,
    tx: &Transaction<'_>,
    scope: &Scope,
) -> Result<bool> {
    let delegated = settings.definitions().delegated_capabilities();
    if delegated.is_empty() {
        return Ok(false);
    }
    let keys: Vec<&str> = delegated.iter().copied().collect();
    Ok(!parties
        .work_organisations(tx, scope, &keys)
        .await?
        .is_empty())
}

fn render_path(page: &ResultPage, input: &Value, output: &Value) -> Option<String> {
    let mut path = String::new();
    for segment in page.route.split('/').skip(1) {
        path.push('/');
        if let Some(name) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            let param = if name == "id" {
                page.id.or_else(|| {
                    page.params
                        .iter()
                        .find_map(|(k, v)| (*k == name).then_some(*v))
                })?
            } else {
                page.params
                    .iter()
                    .find_map(|(k, v)| (*k == name).then_some(*v))?
            };
            let raw = resolve_param(param, input, output)?;
            if !valid_segment(&raw) {
                return None;
            }
            encode_component(&raw, &mut path);
        } else {
            path.push_str(segment);
        }
    }
    let mut has_query = false;
    for (key, param) in page.query {
        let Some(raw) = resolve_param(*param, input, output) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        path.push(if has_query { '&' } else { '?' });
        has_query = true;
        encode_component(key, &mut path);
        path.push('=');
        encode_component(&raw, &mut path);
    }
    if let Some(fragment) = page.fragment {
        if !fragment.is_empty() {
            path.push('#');
            path.push_str(fragment);
        }
    }
    Some(path)
}

fn resolve_param(param: PageParam, input: &Value, output: &Value) -> Option<String> {
    match param {
        PageParam::Result(ptr) => scalar(output.pointer(ptr)?),
        PageParam::Input(ptr) => scalar(input.pointer(ptr)?),
        PageParam::ResultOrInput(r_ptr, i_ptr) => output
            .pointer(r_ptr)
            .and_then(scalar)
            .or_else(|| input.pointer(i_ptr).and_then(scalar)),
        PageParam::Literal(value) => (!value.is_empty()).then(|| value.to_owned()),
    }
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn valid_segment(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && !value
            .bytes()
            .any(|b| b <= 0x1f || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#'))
}

fn encode_component(value: &str, out: &mut String) {
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(hex(byte >> 4));
            out.push(hex(byte & 0x0f));
        }
    }
}

fn hex(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'A' + (nibble - 10)) as char,
    }
}

/// Shared unprompted instruction and link list built from resolved links.
pub(crate) fn collect_links(resolved: &[Option<ResolvedLink>]) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    let mut links = Vec::new();
    for item in resolved.iter().flatten() {
        if seen.insert(item.path.clone()) {
            links.push(json!({
                "operation": item.operation,
                "title": item.title,
                "path": item.path,
                "url": item.url,
            }));
        }
    }
    links
}

/// Build the `next` instruction for a completed write or saved review.
pub fn next_instruction(links: &[Value]) -> String {
    let mut seen = BTreeSet::new();
    let urls: Vec<&str> = links
        .iter()
        .filter_map(|link| link.get("url").and_then(Value::as_str))
        .filter(|url| seen.insert(*url))
        .collect();
    if urls.is_empty() {
        return "Tell the person what was saved. No Bilibi view link was returned for these changes; never invent a URL.".to_owned();
    }
    let shown: Vec<&str> = urls.iter().copied().take(MAX_NEXT_URLS).collect();
    let extra = urls.len().saturating_sub(shown.len());
    if extra > 0 {
        format!(
            "Tell the person what was saved and include these Bilibi links in your reply without waiting to be asked (plus {extra} more in `links`): {}.",
            shown.join(", ")
        )
    } else {
        format!(
            "Tell the person what was saved and include {} in your reply without waiting to be asked: {}.",
            if shown.len() == 1 { "this Bilibi link" } else { "these Bilibi links" },
            shown.join(", ")
        )
    }
}

/// Plain-text summary line appended to MCP tool `content` for completed writes
/// and saved reviews so text-only clients see both the links and the rule.
pub fn links_text(body: &Value) -> Option<String> {
    let links = body.get("links").and_then(Value::as_array);
    let mut seen = BTreeSet::new();
    let urls: Vec<(Option<&str>, &str)> = links
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let url = item.get("url").and_then(Value::as_str)?;
            let title = item.get("title").and_then(Value::as_str);
            seen.insert(url).then_some((title, url))
        })
        .collect();
    if urls.is_empty() {
        return body.get("next").and_then(Value::as_str).map(str::to_owned);
    }
    let mut text = String::from(
        "Where to see the completed work (include in your reply without waiting to be asked):",
    );
    for (title, url) in urls.iter().take(MAX_NEXT_URLS) {
        text.push('\n');
        match title {
            Some(title) if !title.is_empty() => {
                text.push_str("- ");
                text.push_str(title);
                text.push_str(": ");
                text.push_str(url);
            }
            _ => {
                text.push_str("- ");
                text.push_str(url);
            }
        }
    }
    if urls.len() > MAX_NEXT_URLS {
        text.push_str(&format!(
            "\n- plus {} more in `links`",
            urls.len() - MAX_NEXT_URLS
        ));
    }
    Some(text)
}

/// Rewrite `results[i].url`, `links[i].url`, and `next` to use the host's
/// live `origin` (for HTTP/MCP doors whose `App::origin` carries the bound port).
pub fn retarget_origin(origin: &str, body: &mut Value) {
    let base = origin.trim_end_matches('/');
    if let Some(results) = body.get_mut("results").and_then(Value::as_array_mut) {
        for item in results.iter_mut() {
            if let Some(path) = item
                .get("path")
                .and_then(Value::as_str)
                .filter(|path| path.starts_with('/'))
            {
                item["url"] = json!(format!("{base}{path}"));
            }
        }
    }
    if let Some(links) = body.get_mut("links").and_then(Value::as_array_mut) {
        for item in links.iter_mut() {
            if let Some(path) = item
                .get("path")
                .and_then(Value::as_str)
                .filter(|path| path.starts_with('/'))
            {
                item["url"] = json!(format!("{base}{path}"));
            }
        }
    }
    if let Some(links) = body.get("links").and_then(Value::as_array) {
        if !links.is_empty() && body.get("next").is_some() {
            body["next"] = json!(next_instruction(links));
        }
    }
}
