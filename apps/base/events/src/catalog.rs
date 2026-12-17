//! Boot checks. An event name is its publisher's module ID, a dot and a
//! snake_case name (`supply_chain/receiving.goods_received`); its container is
//! the module ID's first segment. A subscriber reads only events of other
//! containers: within one container a module calls its neighbour directly.
use crate::{EventType, OffReason, On, Subscriber, SwitchedOff, EVENTS, SUBSCRIBERS};
use bilibi_module_registry::{Catalog, Consumer, Entry, Layer, Module, RegistryError, Result};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) type Types = BTreeMap<&'static str, (&'static str, u16)>;
pub(crate) type Subscribers = BTreeMap<&'static str, &'static Subscriber>;
/// The routing table, and the subscriptions boot switched off instead of
/// refusing (ADR 46).
pub(crate) struct Routes {
    pub(crate) types: Types,
    pub(crate) subscribers: Subscribers,
    pub(crate) switched_off: BTreeMap<&'static str, Vec<SwitchedOff>>,
}

fn snake(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 64
        && segment.starts_with(|c: char| c.is_ascii_lowercase())
        && segment
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}
/// `(module ID, container)` of a well-formed `<container>/<module>.<name>`.
fn named(name: &str) -> Option<(&str, &str)> {
    let (module, event) = name.split_once('.')?;
    let (container, rest) = module.split_once('/')?;
    (snake(container) && snake(rest) && snake(event)).then_some((module, container))
}
fn container(module: &str) -> &str {
    module
        .split_once('/')
        .map_or(module, |(container, _)| container)
}
fn refuse(entry: &Entry, reason: String) -> RegistryError {
    RegistryError::Contribution(format!(
        "{} at {}:{} {reason}",
        entry.id, entry.provenance.source, entry.provenance.line
    ))
}

fn validate_events(entries: &[Entry]) -> Result<()> {
    for entry in entries {
        let event = entry.get::<EventType>()?;
        if named(entry.id).map(|(module, _)| module) != Some(entry.provenance.module) {
            return Err(refuse(
                entry,
                format!(
                    "must be named {}.<snake_case name>",
                    entry.provenance.module
                ),
            ));
        }
        if event.version == 0 {
            return Err(refuse(entry, "must declare a version from 1".into()));
        }
    }
    Ok(())
}
fn validate_subscribers(entries: &[Entry]) -> Result<()> {
    for entry in entries {
        let subscriber = entry.get::<Subscriber>()?;
        let own = entry.provenance.module;
        if entry
            .id
            .strip_prefix(own)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_none_or(|name| !snake(name))
        {
            return Err(refuse(
                entry,
                format!("must be named {own}.<snake_case name>"),
            ));
        }
        check_reads(entry, subscriber.events.iter())?;
    }
    Ok(())
}
/// The events one subscriber reads: well-named, of another container, each
/// once and with versions from 1.
fn check_reads<'a>(entry: &Entry, events: impl Iterator<Item = &'a On>) -> Result<()> {
    let own = entry.provenance.module;
    let mut seen = BTreeSet::new();
    for on in events {
        let Some((_, publisher)) = named(on.event) else {
            return Err(refuse(entry, format!("subscribes to {}, which is not an event name (<name>/<module>.<snake_case name>)", on.event)));
        };
        if publisher == container(own) {
            return Err(refuse(entry, format!("subscribes to {} published inside its own {publisher}; call that module directly instead", on.event)));
        }
        if on.versions.is_empty() || on.versions.contains(&0) || !seen.insert(on.event) {
            return Err(refuse(
                entry,
                format!("lists {} twice or without a version from 1", on.event),
            ));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<EventType>(EVENTS, "base/events", validate_events) }
inventory::submit! { Consumer::new::<Subscriber>(SUBSCRIBERS, "base/events", validate_subscribers) }

/// The mounted routing table. Publishers and subscribers must depend on
/// `base/events`. An unmounted publisher is not an error: its subscribers
/// simply receive nothing.
///
/// A subscriber to a mounted publisher must name an event type it declares
/// and read its current version. Inside the Platform's release (Base and
/// Core) a mismatch is refused: they ship together. So is a subscription from
/// a Domain or Extension, which is built against the Platform release. Between
/// parts that ship separately and do not depend on each other - Domain or
/// Extension to Domain or Extension, and the Platform to either - the
/// subscription is switched off instead: the server starts, and it gets no
/// deliveries until both ends are current (ADR 46).
pub(crate) fn routes(catalog: &Catalog, modules: &[&Module]) -> Result<Routes> {
    let depends = |entry: &Entry| {
        let ok = modules.iter().any(|module| {
            module.id == entry.provenance.module && module.dependencies.contains(&"base/events")
        });
        if ok {
            Ok(())
        } else {
            Err(refuse(
                entry,
                "is contributed by a module that does not depend on base/events".into(),
            ))
        }
    };
    let mut types = Types::new();
    for entry in catalog.entries::<EventType>(EVENTS)? {
        depends(entry)?;
        types.insert(
            entry.id,
            (entry.provenance.module, entry.get::<EventType>()?.version),
        );
    }
    // Base and Core are one shipping unit.
    let platform: BTreeSet<&str> = modules
        .iter()
        .filter(|module| matches!(module.layer, Layer::Base | Layer::Core))
        .map(|module| module.id)
        .collect();
    let mut subscribers = Subscribers::new();
    let mut switched_off = BTreeMap::new();
    for entry in catalog.entries::<Subscriber>(SUBSCRIBERS)? {
        depends(entry)?;
        let listed = entry.get::<Subscriber>()?;
        // Events another catalog names (`Subscribe::reads`) join the listed
        // ones in one boot-built declaration, leaked like Authz's merged
        // bounds: the routing table lives as long as the process.
        let named = listed.handler.reads(catalog)?;
        let by_catalog = named.is_some();
        let more = named.unwrap_or_default();
        let subscriber: &'static Subscriber = if more.is_empty() {
            listed
        } else {
            let events: Vec<On> = listed
                .events
                .iter()
                .chain(more.iter().copied())
                .map(|on| On {
                    event: on.event,
                    versions: on.versions,
                })
                .collect();
            Box::leak(Box::new(Subscriber {
                events: Vec::leak(events),
                handler: listed.handler,
            }))
        };
        check_reads(entry, subscriber.events.iter())?;
        match (subscriber.events.is_empty(), by_catalog) {
            // Its catalog names nothing mounted (no owner offers a trigger
            // yet): it reads nothing and gets no deliveries.
            (true, true) => continue,
            (true, false) => return Err(refuse(entry, "subscribes to no event".into())),
            _ => {}
        }
        let mut off = Vec::new();
        for on in subscriber.events {
            let publisher = on.event.split_once('.').map_or("", |(module, _)| module);
            if !modules.iter().any(|module| module.id == publisher) {
                continue;
            }
            // Strict inside one release, or towards the release it depends on.
            let strict = platform.contains(publisher);
            match types.get(on.event) {
                None if strict => {
                    return Err(refuse(
                        entry,
                        format!(
                            "subscribes to {}, which mounted {publisher} does not declare",
                            on.event
                        ),
                    ))
                }
                None => off.push(SwitchedOff {
                    event: on.event,
                    reason: OffReason::Undeclared,
                }),
                Some((_, version)) if !on.versions.contains(version) => {
                    if strict {
                        return Err(refuse(
                            entry,
                            format!(
                                "does not read version {version} of {}, which {publisher} records",
                                on.event
                            ),
                        ));
                    }
                    off.push(SwitchedOff {
                        event: on.event,
                        reason: OffReason::UnreadVersion(*version),
                    });
                }
                Some(_) => {}
            }
        }
        if !off.is_empty() {
            switched_off.insert(entry.id, off);
        }
        subscribers.insert(entry.id, subscriber);
    }
    Ok(Routes {
        types,
        subscribers,
        switched_off,
    })
}
