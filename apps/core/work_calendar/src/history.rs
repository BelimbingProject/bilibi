//! The History of the work calendar and holiday set pages.
use crate::{store, web::SERVICE, INSTALLATION_MANAGE, MANAGE};
use bilibi_authz::history::{holds_any, HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

bilibi_authz::page_history!(
    "core/work_calendar",
    SERVICE,
    ["calendar"],
    Shows::Owner {
        owner: &Calendar,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/work_calendar",
    SERVICE,
    ["holiday_set"],
    Shows::Owner {
        owner: &HolidaySet,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/work_calendar",
    SERVICE,
    ["calendars", "holiday_sets"],
    Shows::None("Each row opens a page with its own History.")
);
bilibi_authz::page_history!(
    "core/work_calendar",
    SERVICE,
    ["month"],
    Shows::None("Shows the days of a calendar, which is edited on its own page.")
);

/// One of the workspace's calendars: its details, working hours, exceptions
/// and holiday sets.
struct Calendar;
impl HistoryOwner for Calendar {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(code) = address.get("code") else {
                return Ok(None);
            };
            if reader == Reader::Editor && !holds_any(db, scope, &[MANAGE]).await? {
                return Ok(None);
            }
            let client = db.get().await?;
            let id = match store::own_calendar(&**client, scope.tenant(), code).await {
                Ok(id) => id,
                Err(Error::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            };
            let part = |kind: &str, title: &str, name: &[&str]| {
                TrailSet::new(kind, title, name).holding("calendar", code.as_str())
            };
            Ok(Trail::sets(vec![
                TrailSet::new("core/work_calendar.calendar", "Calendar", &[]).of(id),
                part(
                    "core/work_calendar.rule",
                    "Working hours",
                    &["effective_from"],
                ),
                part("core/work_calendar.exception", "Exception", &["name"]),
                part(
                    "core/work_calendar.include",
                    "Holiday set",
                    &["holiday_set"],
                ),
            ]))
        })
    }
}

/// A holiday set the workspace keeps, with its holidays. An installation-wide
/// one belongs to the platform operator, who alone changes it.
struct HolidaySet;
impl HistoryOwner for HolidaySet {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(code) = address.get("code") else {
                return Ok(None);
            };
            if reader == Reader::Editor && !holds_any(db, scope, &[MANAGE]).await? {
                return Ok(None);
            }
            let client = db.get().await?;
            let (id, installation) = match store::own_set(&**client, scope.tenant(), code).await {
                Ok(found) => found,
                Err(Error::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            };
            if installation
                && reader == Reader::Editor
                && !holds_any(db, scope, &[INSTALLATION_MANAGE]).await?
            {
                return Ok(None);
            }
            Ok(Trail::sets(vec![
                TrailSet::new("core/work_calendar.holiday_set", "Holiday set", &[]).of(id),
                TrailSet::new("core/work_calendar.holiday", "Holiday", &["name", "date"])
                    .holding("set", code.as_str()),
            ]))
        })
    }
}
