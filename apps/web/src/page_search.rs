//! Page navigation results shared by the top bar and agent discovery.
use crate::App;
use bilibi_base::{authz, menu, tenancy};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_module_registry::contributions::{Access, Method, PageSection, Route, Viewer};
use bilibi_tenancy::Scope;
use bilibi_ui::SearchPage;
use icu_properties::{
    props::{GeneralCategory, GeneralCategoryGroup},
    CodePointMapData,
};
use serde_json::{json, Value};

/// The address of Company's operator setup page, which the status bar links to
/// while the operator stands on no primary company (`shell.html`).
const OPERATOR_SETUP: &str = "/setup/platform-operator";

/// The pages the shell's search lists: each page route the person `may` open,
/// named by its title, else its menu row, and placed where it lives: at its
/// menu row, else under the deepest row its address sits beneath. A personal
/// settings page takes its tab's label under `SETTINGS_LOCATION`. A route with
/// a path parameter and a page with no name are left out. A route that only
/// redirects is listed under its title when the person may also open where it
/// leads (Create Contact opens the Contacts list's dialog), so an old address
/// that redirects returns no title.
#[derive(Clone, Copy)]
pub(crate) struct SpecialAccess {
    pub manage_instance: bool,
    pub manage_settings: bool,
}

/// Unlogged page-search standing for routes whose access extends beyond static
/// capability membership (`INSTANCE_MANAGE` and delegated `/system/settings`).
pub(crate) async fn special_access(
    db: &Db,
    app: &App,
    scope: &Scope,
    operator: bool,
    capabilities: &std::collections::BTreeSet<&'static str>,
) -> Result<SpecialAccess> {
    let manage_instance = operator
        && capabilities.contains(bilibi_base::system::INSTANCE_MANAGE)
        && app
            .services
            .get::<bilibi_base::system::Instances>(bilibi_base::system::SERVICE)?
            .is_core_administrator(db, scope)
            .await?;
    let manage_settings =
        if operator && capabilities.contains(bilibi_base::settings_editor::GLOBAL_MANAGE) {
            true
        } else {
            let settings = app
                .services
                .get::<bilibi_base::settings::Settings>("base/settings.store")?;
            if settings.definitions().delegated_capabilities().is_empty() {
                false
            } else {
                let client = db.get().await?;
                let parties = app
                    .services
                    .get::<tenancy::PartyProofs>("base/tenancy.parties")?;
                bilibi_base::settings_editor::has_delegated_company(
                    &**client, &settings, &parties, scope,
                )
                .await?
            }
        };
    Ok(SpecialAccess {
        manage_instance,
        manage_settings,
    })
}

fn route_permitted(
    route: &Route,
    viewer: &Viewer<'_>,
    special: SpecialAccess,
    operator_company_missing: bool,
) -> bool {
    if route.path == OPERATOR_SETUP && !operator_company_missing {
        return false;
    }
    match route.access.base() {
        Access::OperatorCapability(bilibi_base::system::INSTANCE_MANAGE) => special.manage_instance,
        Access::OperatorCapability(bilibi_base::settings_editor::GLOBAL_MANAGE) => {
            special.manage_settings
        }
        access => access.admits(viewer),
    }
}

/// Unlogged check of which static staff routes `scope` may open in its active
/// tenant, matching [`pages`] and the menu. Used to filter carried-over
/// portable pins on `/api/pins*` without emitting authorization audit noise.
pub(crate) async fn permitted_static_routes(
    db: &Db,
    app: &App,
    scope: &Scope,
    urls: &[&str],
) -> Result<std::collections::HashSet<String>> {
    if urls.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let (capabilities, operator, owner, operator_company_missing) = {
        let client = db.get().await?;
        let effective = authz::effective_grants(&**client, scope).await?;
        let mut capabilities = effective.allowed;
        if scope.current_company().is_none() {
            let menu_keys = app.menu.capability_keys();
            let keys: Vec<&str> = menu_keys.iter().copied().collect();
            let held = bilibi_company::work_keys(&**client, scope, &keys).await?;
            for key in menu_keys {
                if held.contains(key) {
                    capabilities.insert(key);
                }
            }
        }
        let operator = effective.operator
            && scope.principal().is_none()
            && scope.actor().kind() == bilibi_tenancy::AccountKind::Staff;
        let operator_company_missing = operator
            && matches!(
                bilibi_company::platform_operator_company(&**client).await,
                Ok(None)
            );
        (
            capabilities,
            operator,
            effective.owner,
            operator_company_missing,
        )
    };
    let special = special_access(db, app, scope, operator, &capabilities).await?;
    let viewer = Viewer {
        capabilities: &capabilities,
        operator,
        owner,
    };
    let mut allowed = std::collections::HashSet::new();
    for &url in urls {
        let Ok((bound, _)) = crate::routes::resolve(app, url) else {
            continue;
        };
        let route = bound.route;
        if route.method != Method::Get
            || route.path.contains('{')
            || !route_permitted(route, &viewer, special, operator_company_missing)
        {
            continue;
        }
        if let Some(target) = bound.page.0.redirect(route.operation) {
            let path = target.split('?').next().unwrap_or(target);
            match crate::routes::resolve(app, path) {
                Ok((to, _))
                    if route_permitted(to.route, &viewer, special, operator_company_missing) => {}
                _ => continue,
            }
        }
        allowed.insert(url.to_owned());
    }
    Ok(allowed)
}

pub(crate) fn pages(
    app: &App,
    tree: &[menu::Node],
    viewer: Viewer<'_>,
    special: SpecialAccess,
    operator_company_missing: bool,
) -> Vec<SearchPage> {
    let may = |route: &Route| route_permitted(route, &viewer, special, operator_company_missing);
    let mut rows = Vec::new();
    menu_rows(tree, &[], &mut rows);
    let settings = bilibi_ui::SettingsTab::pages();
    let mut pages = Vec::new();
    let mut account = Vec::new();
    for bound in app.routes.staff.iter() {
        let route = bound.route;
        if route.method != Method::Get || route.path.contains('{') || !may(route) {
            continue;
        }
        if let Some(target) = bound.page.0.redirect(route.operation) {
            let path = target.split('?').next().unwrap_or(target);
            match crate::routes::resolve(app, path) {
                Ok((to, _)) if may(to.route) => {}
                _ => continue,
            }
        }
        let description = bound
            .page
            .0
            .description(route.operation)
            .unwrap_or_default()
            .to_owned();
        let keywords = bound.page.0.keywords(route.operation);
        if let Some(at) = settings.iter().position(|(_, href)| *href == route.path) {
            let label = settings[at].0;
            let page = SearchPage {
                label: label.to_owned(),
                location: bilibi_ui::SETTINGS_LOCATION
                    .iter()
                    .chain([&label])
                    .map(|part| (*part).to_owned())
                    .collect(),
                href: route.path.to_owned(),
                description,
                keywords,
                account: true,
                section_keywords: None,
            };
            account.push((at, search_rows(page, &bound.sections)));
            continue;
        }
        let row = rows.iter().find(|(path, _)| *path == route.path);
        let Some(label) = bound
            .page
            .0
            .title(route.operation)
            .or(row.and_then(|(_, labels)| labels.last().copied()))
        else {
            continue;
        };
        let location: Vec<&str> = match row {
            Some((_, labels)) => labels.clone(),
            None => rows
                .iter()
                .filter(|(path, _)| {
                    *path != "/"
                        && route
                            .path
                            .strip_prefix(path)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
                .max_by_key(|(path, _)| path.len())
                .map(|(_, labels)| labels.iter().copied().chain([label]).collect())
                .unwrap_or_default(),
        };
        pages.extend(search_rows(
            SearchPage {
                label: label.to_owned(),
                location: location.into_iter().map(str::to_owned).collect(),
                href: route.path.to_owned(),
                description,
                keywords,
                account: false,
                section_keywords: None,
            },
            &bound.sections,
        ));
    }
    // Sections read alphabetically, as the menu does; settings in tab order.
    pages.sort_by_cached_key(|page| {
        let path = if page.location.is_empty() {
            page.label.to_lowercase()
        } else {
            page.path().to_lowercase()
        };
        (
            path,
            page.section_keywords.is_some(),
            page.label.to_lowercase(),
        )
    });
    account.sort_by_key(|(at, _)| *at);
    pages.extend(account.into_iter().flat_map(|(_, rows)| rows));
    pages
}

fn search_rows(page: SearchPage, sections: &[&PageSection]) -> Vec<SearchPage> {
    let mut rows = Vec::with_capacity(sections.len() + 1);
    for section in sections {
        let query = section
            .query
            .map_or_else(String::new, |query| format!("?{query}"));
        let location = if page.location.is_empty() {
            vec![page.label.clone()]
        } else {
            page.location.clone()
        };
        rows.push(SearchPage {
            label: section.title.to_owned(),
            location,
            href: format!("{}{query}#{}", page.href, section.anchor),
            description: String::new(),
            keywords: &[],
            account: page.account,
            section_keywords: Some(section.keywords),
        });
    }
    rows.sort_by_cached_key(|row| row.label.to_lowercase());
    rows.insert(0, page);
    rows
}

/// Each visible menu row that opens a page, with the labels from its section
/// down to it.
fn menu_rows(
    nodes: &[menu::Node],
    above: &[&'static str],
    rows: &mut Vec<(&'static str, Vec<&'static str>)>,
) {
    for node in nodes {
        let item = node.item.item;
        let mut labels = above.to_vec();
        labels.push(item.label);
        if let Some(route) = node.route {
            rows.push((route, labels.clone()));
        }
        menu_rows(&node.children, &labels, rows);
    }
}

// Match the top bar in base/ui/assets/shell.js, including the order in which
// direct page and account hits and then close matches are shown.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum PageMatch {
    Exact,
    Substring,
    /// Matches one of the page's declared task phrases (`Page::keywords`).
    Keyword,
    /// Every query word matches the page's names, task keywords or description.
    Words,
    Close,
}

const SEARCH_STOP_WORDS: [&str; 10] = ["a", "an", "the", "my", "to", "for", "of", "in", "on", "up"];

fn search_word_parts(text: &str) -> impl Iterator<Item = &str> {
    const WORDS: GeneralCategoryGroup = GeneralCategoryGroup::Letter
        .union(GeneralCategoryGroup::Mark)
        .union(GeneralCategoryGroup::Number);
    let categories = CodePointMapData::<GeneralCategory>::new();
    text.split(move |ch| !WORDS.contains(categories.get(ch)))
        .filter(|word| !word.is_empty())
}

fn normalize_search_word(word: &str) -> String {
    let len = word.chars().count();
    if len > 4 {
        if let Some(stem) = word.strip_suffix("ies") {
            return format!("{stem}y");
        }
        if ["sses", "uses", "xes", "ches", "shes"]
            .iter()
            .any(|suffix| word.ends_with(suffix))
        {
            return word[..word.len() - 2].to_owned();
        }
    }
    if len > 3
        && word.ends_with('s')
        && !word.ends_with("ss")
        && !word.ends_with("us")
        && !word.ends_with("is")
    {
        return word[..word.len() - 1].to_owned();
    }
    word.to_owned()
}

fn search_query_words(query: &str) -> Vec<String> {
    let raw: Vec<&str> = search_word_parts(query).collect();
    let kept: Vec<&str> = if raw.len() > 1 {
        let filtered: Vec<&str> = raw
            .iter()
            .copied()
            .filter(|word| !SEARCH_STOP_WORDS.contains(word))
            .collect();
        if filtered.is_empty() {
            raw
        } else {
            filtered
        }
    } else {
        raw
    };
    kept.into_iter().map(normalize_search_word).collect()
}

fn normalized_search_words(text: &str) -> Vec<String> {
    search_word_parts(text).map(normalize_search_word).collect()
}

fn close_word(query: &str, label: &str) -> bool {
    if label.contains(query) {
        return true;
    }
    let from: Vec<_> = query.chars().collect();
    let to: Vec<_> = label.chars().collect();
    let limit = if from.len() >= 6 { 2 } else { 1 };
    if from.len() < 4 || from.len().abs_diff(to.len()) > limit {
        return false;
    }
    // Keep two preceding rows so an adjacent swap counts as one edit.
    let mut previous: Vec<_> = (0..=to.len()).collect();
    let mut before_previous = vec![0; to.len() + 1];
    let mut row = vec![0; to.len() + 1];
    for (i, &letter) in from.iter().enumerate() {
        row[0] = i + 1;
        for (j, &target) in to.iter().enumerate() {
            row[j + 1] = (previous[j + 1] + 1)
                .min(row[j] + 1)
                .min(previous[j] + usize::from(letter != target));
            if i > 0 && j > 0 && letter == to[j - 1] && from[i - 1] == target {
                row[j + 1] = row[j + 1].min(before_previous[j - 1] + 1);
            }
        }
        std::mem::swap(&mut before_previous, &mut previous);
        std::mem::swap(&mut previous, &mut row);
    }
    previous[to.len()] <= limit
}

fn page_match(page: &SearchPage, query: &str, words: &[String]) -> Option<PageMatch> {
    if query.is_empty() {
        return None;
    }
    let labels = page.labels().to_lowercase();
    let names: Vec<&str> = labels.split('\n').collect();
    if names.contains(&query) {
        return Some(PageMatch::Exact);
    }
    if names.iter().any(|label| label.contains(query)) {
        return Some(PageMatch::Substring);
    }
    if !words.is_empty()
        && names.iter().any(|label| {
            let parts = normalized_search_words(label);
            words.iter().all(|word| parts.contains(word))
        })
    {
        return Some(PageMatch::Substring);
    }
    let keywords: Vec<String> = page
        .keywords
        .iter()
        .map(|keyword| keyword.to_lowercase())
        .collect();
    if keywords.iter().any(|keyword| keyword.contains(query)) {
        return Some(PageMatch::Keyword);
    }
    if !words.is_empty()
        && keywords.iter().any(|keyword| {
            let parts = normalized_search_words(keyword);
            words.iter().all(|word| parts.contains(word))
        })
    {
        return Some(PageMatch::Keyword);
    }
    let description = page.description.to_lowercase();
    if !words.is_empty() {
        let mut tokens: Vec<String> = Vec::new();
        for label in &names {
            tokens.extend(normalized_search_words(label));
        }
        for keyword in &keywords {
            tokens.extend(normalized_search_words(keyword));
        }
        if !description.is_empty() {
            tokens.extend(normalized_search_words(&description));
        }
        if words
            .iter()
            .all(|word| tokens.iter().any(|token| token.starts_with(word.as_str())))
        {
            return Some(PageMatch::Words);
        }
    }
    (!words.is_empty()
        && names
            .iter()
            .copied()
            .chain(keywords.iter().map(String::as_str))
            .any(|text| {
                let parts = normalized_search_words(text);
                words
                    .iter()
                    .all(|word| parts.iter().any(|part| close_word(word, part)))
            }))
    .then_some(PageMatch::Close)
}

fn search_query(text: &str) -> String {
    // Match JS trim and \s, including the byte order mark and excluding NEL.
    let space = |ch: char| ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{85}');
    text.trim_matches(space)
        .to_lowercase()
        .chars()
        .take(bilibi_base::search::MAX_TEXT)
        .collect::<String>()
        .split(space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Agent discovery reads the same authorized page list with a bounded result set.
pub(crate) async fn hits(
    db: &Db,
    app: &App,
    scope: &Scope,
    words: &str,
    limit: usize,
) -> Result<Vec<Value>> {
    let query = search_query(words);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let client = db.get().await?;
    let mut capabilities = authz::effective_capabilities(&**client, scope).await?;
    if scope.current_company().is_none() {
        let menu_keys = app.menu.capability_keys();
        let keys: Vec<&str> = menu_keys.iter().copied().collect();
        let held = bilibi_company::work_keys(&**client, scope, &keys).await?;
        for key in menu_keys {
            if held.contains(key) {
                capabilities.insert(key);
            }
        }
    }
    let owner = match tenancy::prove_owner(&**client, scope).await {
        Ok(_) => true,
        Err(Error::Forbidden) => false,
        Err(error) => return Err(error),
    };
    let operator = match tenancy::prove_operator(&**client, scope).await {
        Ok(_) => true,
        Err(Error::Forbidden) => false,
        Err(error) => return Err(error),
    };
    let operator_company_missing = operator
        && matches!(
            bilibi_company::platform_operator_company(&**client).await,
            Ok(None)
        );
    let special = special_access(db, app, scope, operator, &capabilities).await?;
    let tree = app.menu.visible_staff_tree(&capabilities, owner);
    let viewer = Viewer {
        capabilities: &capabilities,
        operator,
        owner,
    };
    let origin = crate::api::origin(app);
    let words = search_query_words(&query);
    let mut matches: Vec<_> = pages(app, &tree, viewer, special, operator_company_missing)
        .into_iter()
        .filter_map(|page| {
            let rank = page_match(&page, &query, &words)?;
            Some(((rank == PageMatch::Close, page.account, rank), page))
        })
        .collect();
    matches.sort_by_key(|(rank, _)| *rank);
    Ok(matches
        .into_iter()
        .take(limit)
        .map(|(_, page)| {
            json!({
                "title": page.label,
                "page_path": page.path(),
                "section": page.section_keywords.is_some(),
                "path": page.href,
                "url": format!("{origin}{}", page.href),
            })
        })
        .collect())
}
