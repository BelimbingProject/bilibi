//! Sidebar pin types, URL normalization, and single-statement local and
//! portable pin reads.
use crate::{UserService, MAX_PINS};
use bilibi_database::{Error, Result};
use bilibi_security::Scope;
use serde::Serialize;
use tokio_postgres::GenericClient;

/// One pinned page of the sidebar, in the shape the shell and `/api/pins`
/// exchange.
#[derive(Clone, Debug, Serialize)]
pub struct Pin {
    pub id: i64,
    pub label: String,
    pub url: String,
    pub icon: Option<String>,
    pub sort_order: i32,
}

/// The last non-empty `/` segment of a breadcrumb label.
pub fn normalize_label(label: &str) -> String {
    label
        .split('/')
        .map(str::trim)
        .rfind(|segment| !segment.is_empty())
        .unwrap_or_else(|| label.trim())
        .to_owned()
}

/// The canonical path plus the deterministically sorted query: a scheme and
/// host, the fragment, trailing slashes and parameter order never make a
/// second pin of the same page. `None` when the result would leave the site.
pub fn normalize_url(url: &str) -> Option<String> {
    let url = url.trim();
    let url = url.split('#').next().unwrap_or("");
    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url, None),
    };
    // `http://host/a` keeps only `/a`, as the source's URI parse does.
    let path = match path.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("", |at| &rest[at..]),
        None => path,
    };
    let path = path.trim();
    let mut path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    // `//host/x` is a link to another site, never a page of this one.
    if path.starts_with("//") || path.contains('\\') || path.chars().any(char::is_control) {
        return None;
    }
    let sorted = query
        .and_then(|query| serde_urlencoded::from_str::<Vec<(String, String)>>(query).ok())
        .map(|pairs| {
            // A repeated key keeps its last value, as a decoded map does.
            let mut kept: std::collections::BTreeMap<String, String> = Default::default();
            kept.extend(pairs);
            serde_urlencoded::to_string(kept).unwrap_or_default()
        })
        .unwrap_or_default();
    Some(if sorted.is_empty() {
        path
    } else {
        format!("{path}?{sorted}")
    })
}

/// The account's pins in display order.
pub async fn list_pins(client: &impl GenericClient, scope: &Scope) -> Result<Vec<Pin>> {
    Ok(client
        .query(
            "SELECT id,label,url,icon,sort_order FROM user_pins WHERE tenant_id=$1 AND user_id=$2 ORDER BY sort_order,id",
            &[&scope.tenant(), &scope.user()],
        )
        .await?
        .iter()
        .map(|row| Pin {
            id: row.get(0),
            label: row.get(1),
            url: row.get(2),
            icon: row.get(3),
            sort_order: row.get(4),
        })
        .collect())
}

/// Whether a normalized pin URL is a generic static page (no path parameters
/// and no query string) that is safe to carry across tenants of the same
/// portable staff identity without leaking tenant-specific records.
pub fn pin_route_is_portable(routes: &[&str], url: &str) -> bool {
    !url.contains('?')
        && routes
            .iter()
            .any(|route| !route.contains('{') && *route == url)
}

/// Whether a normalized pin URL names a page this deployment serves; a route
/// pattern's `{param}` segments match any one segment. A pin to a page that is
/// gone stays stored but is not drawn.
pub fn pin_route_is_served(routes: &[&str], url: &str) -> bool {
    let path = url.split('?').next().unwrap_or("");
    let actual: Vec<_> = path.split('/').collect();
    if path != "/"
        && actual.iter().skip(1).any(|segment| {
            segment.is_empty()
                || matches!(
                    segment.to_ascii_lowercase().as_str(),
                    "." | ".." | "%2e" | ".%2e" | "%2e." | "%2e%2e"
                )
        })
    {
        return false;
    }
    routes.iter().any(|route| {
        let pattern: Vec<_> = route.split('/').collect();
        pattern.len() == actual.len()
            && pattern
                .iter()
                .zip(&actual)
                .all(|(p, a)| (p.starts_with('{') && !a.is_empty()) || p == a)
    })
}

impl UserService {
    pub fn pin_routes(&self) -> &[&'static str] {
        &self.pin_routes
    }

    /// The account's pins in the current tenant, plus generic (non-record) pins
    /// carried over from other active staff memberships of the same portable
    /// identity. Record-specific pins never cross tenants.
    pub async fn list_portable_pins(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<Pin>> {
        Ok(self.list_portable_pins_with_local(client, scope).await?.0)
    }

    /// [`UserService::list_portable_pins`] together with the URLs stored on the
    /// current tenant's account, read in one database statement.
    pub async fn list_portable_pins_with_local(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<(Vec<Pin>, std::collections::HashSet<String>)> {
        if scope.impersonator().is_some() {
            let pins = list_pins(client, scope).await?;
            let local = pins.iter().map(|pin| pin.url.clone()).collect();
            return Ok((pins, local));
        }
        let max_pins = usize::try_from(MAX_PINS).map_err(|_| Error::Internal)?;
        let rows = client
            .query(
                "WITH local_pins AS ( \
                     SELECT p.id,p.label,p.url,p.icon,p.sort_order \
                     FROM user_pins p WHERE p.tenant_id=$1 AND p.user_id=$2 \
                 ), \
                 portable_identity AS ( \
                     SELECT i.id,i.last_tenant_id \
                     FROM users me \
                     JOIN user_identities i ON i.id=me.identity_id \
                     JOIN tenants mt ON mt.id=me.tenant_id \
                     WHERE me.tenant_id=$1 AND me.id=$2 \
                       AND me.kind='staff' AND me.status='active' AND me.deleted_at IS NULL \
                       AND i.kind='staff' AND i.status='active' AND i.deleted_at IS NULL \
                       AND mt.status='active' AND mt.deleted_at IS NULL \
                 ) \
                 SELECT id,label,url,icon,sort_order,true AS local,0 AS rank,true AS preferred \
                 FROM local_pins \
                 UNION ALL \
                 SELECT p.id,p.label,p.url,p.icon,p.sort_order,false AS local,1 AS rank, \
                        (u.tenant_id=pi.last_tenant_id) AS preferred \
                 FROM portable_identity pi \
                 JOIN users u ON u.identity_id=pi.id \
                 JOIN tenants t ON t.id=u.tenant_id \
                 JOIN user_pins p ON p.tenant_id=u.tenant_id AND p.user_id=u.id \
                 WHERE NOT (u.tenant_id=$1 AND u.id=$2) \
                   AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL \
                   AND t.status='active' AND t.deleted_at IS NULL \
                 ORDER BY rank,preferred DESC NULLS LAST,sort_order,id",
                &[&scope.tenant(), &scope.user()],
            )
            .await?;
        let routes = self.pin_routes();
        let mut pins: Vec<Pin> = Vec::new();
        let mut local = std::collections::HashSet::new();
        for row in rows {
            let url: String = row.get(2);
            let is_local: bool = row.get(5);
            if is_local {
                local.insert(url.clone());
            } else if pins.len() >= max_pins
                || !pin_route_is_portable(routes, &url)
                || pins.iter().any(|p| p.url == url)
            {
                continue;
            }
            pins.push(Pin {
                id: row.get(0),
                label: row.get(1),
                url,
                icon: row.get(3),
                sort_order: row.get(4),
            });
        }
        Ok((pins, local))
    }
}
