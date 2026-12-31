//! Permanent redirects for retired page paths (`MOVED`).
use super::{
    invalid, parameter, validate_host_free, validate_pair, validate_pattern, Downloads, Pages,
};
use crate::handler::boxed;
use crate::App;
use axum::{http::Uri, routing::get, Router};
use bilibi_database::Result;
use bilibi_module_registry::{
    contributions::{Method, Moved, MOVED},
    Services,
};
use std::collections::HashMap;

pub struct MovedRoutes {
    pub staff: Vec<&'static Moved>,
    pub public: Vec<&'static Moved>,
}

/// Retired page paths, bound after the pages, downloads and public routes:
/// each claims no host path, collides with none of them, and lands on a GET page whose
/// pattern is exactly its `to`, so a rename that drops the new page fails boot
/// instead of redirecting into a 404.
pub fn bind_moved(
    services: &Services,
    pages: &Pages,
    downloads: &Downloads,
    public: &crate::public::PublicRoutes,
) -> Result<MovedRoutes> {
    let mut bound: Vec<&'static Moved> = Vec::new();
    for entry in services.catalog()?.entries::<Moved>(MOVED)? {
        let moved = entry.get::<Moved>()?;
        validate_host_free(entry, moved.from)?;
        validate_pattern(moved.to)?;
        let taken = pages
            .patterns()
            .chain(downloads.patterns())
            .chain(public.patterns())
            .chain(bound.iter().map(|other| (Method::Get, other.from)));
        for other in taken {
            validate_pair(other, (Method::Get, moved.from))?;
        }
        if !public.serves(moved.to)
            && !pages
                .patterns()
                .any(|(method, path)| method == Method::Get && path == moved.to)
        {
            return Err(invalid(format!(
                "{} at {}:{} moves to {}, which no page serves",
                entry.id, entry.provenance.source, entry.provenance.line, moved.to
            )));
        }
        bound.push(moved);
    }
    let mut routes = MovedRoutes {
        staff: Vec::new(),
        public: Vec::new(),
    };
    for moved in bound {
        let is_public = public.serves(moved.to)
            || pages
                .portal
                .iter()
                .any(|page| page.route.method == Method::Get && page.route.path == moved.to);
        if is_public {
            routes.public.push(moved);
        } else {
            routes.staff.push(moved);
        }
    }
    Ok(routes)
}

/// Each moved path answers a GET with a permanent redirect to its page,
/// carrying the parameters' raw segments and the query string unchanged.
/// No access check: the destination page applies its own.
pub fn install_moved(mut router: Router<App>, moved: &[&'static Moved]) -> Router<App> {
    for moved in moved {
        let moved = *moved;
        router = router.route(
            moved.from,
            get(boxed(move |uri: Uri| async move {
                axum::response::Redirect::permanent(&moved_destination(moved, &uri))
            })),
        );
    }
    router
}

fn moved_destination(moved: &Moved, uri: &Uri) -> String {
    let values: HashMap<&str, &str> = moved
        .from
        .split('/')
        .zip(uri.path().split('/'))
        .filter(|(pattern, _)| parameter(pattern))
        .collect();
    let mut destination = moved
        .to
        .split('/')
        .map(|segment| {
            if parameter(segment) {
                values.get(segment).copied().unwrap_or_default()
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    if let Some(query) = uri.query() {
        destination.push('?');
        destination.push_str(query);
    }
    destination
}
