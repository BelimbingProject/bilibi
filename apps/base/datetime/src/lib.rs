//! Timestamp display policy: the company / browser-local / UTC mode, the two
//! Settings definitions behind it, request-scoped display context and the
//! texts presentation renders. A policy boundary, not date arithmetic:
//! storage stays UTC and business modules keep their own deadline semantics.
//!
//! `localization.timezone` is tenant/company scoped and validated against the
//! bundled IANA database; Core Company keeps its editor and writes through the
//! public Settings API. `ui.timezone.mode` is the actor's own preference.
//! Nothing is process-global: the request edge builds one `DisplayContext`
//! from the sealed actor and carries it explicitly.
//!
//! `filter` is the compact period filter component a list page renders beside
//! its toolbar; its browser halves (`DateTime`, `BrowserTimeZone`) live in
//! `base/ui` `assets/datetime.js`.
// Lets the filter template name this crate's items as `bilibi_datetime::...`.
extern crate self as bilibi_datetime;

mod company;
pub mod filter;
mod period;

pub use company::{company_today, company_zone};
pub use filter::PeriodFilter;
pub use period::{Clock, FinancialYears, Period, Preset, BACKWARDS, INVALID_DATES, UNRESOLVABLE};

use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Layer, Module, Provenance, Service};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::{
    Definition, ScopeKind, Setting, Settings, Target, Validator, ValueType, DEFINITIONS,
};
use bilibi_tenancy::Scope;
use jiff::{civil, tz::TimeZone, Timestamp};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};
use tokio_postgres::GenericClient;

pub const MODE_KEY: &str = "ui.timezone.mode";
pub const TIMEZONE_KEY: &str = "localization.timezone";
pub const DEFAULT_TIMEZONE: &str = "UTC";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Company,
    Local,
    Utc,
}
impl Mode {
    /// Canonical order.
    pub const ALL: [Mode; 3] = [Self::Company, Self::Local, Self::Utc];
    pub const DEFAULT: Mode = Self::Company;
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Company => "company",
            Self::Local => "local",
            Self::Utc => "utc",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == value)
    }
}

/// Whether the name is a convertible IANA identifier (links included) in the
/// bundled database. Bounded and character-checked before any lookup.
/// Files that a system zoneinfo directory ships beside the zones are refused.
pub fn valid_timezone(name: &str) -> bool {
    !name.is_empty()
        && !is_tzdata_artifact(name)
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
        && TimeZone::get(name).is_ok()
}

/// Names a system zoneinfo directory holds that are not time zones: the local
/// zone copy, the POSIX rules file, the test zone and the `posix/` and `right/`
/// mirrors. An explicit list, so a real identifier is never dropped by a pattern.
fn is_tzdata_artifact(name: &str) -> bool {
    matches!(name, "localtime" | "posixrules" | "Factory")
        || name.starts_with("posix/")
        || name.starts_with("right/")
}

/// Every selectable IANA identifier, links included: a company that stored an
/// alias such as Asia/Kuala_Lumpur must keep seeing it offered. Sorted.
pub fn timezones() -> Vec<String> {
    let mut names: Vec<String> = jiff::tz::db()
        .available()
        .map(|name| name.as_str().to_owned())
        .filter(|name| !is_tzdata_artifact(name))
        .collect();
    names.sort();
    names
}

/// Show a zone's offset from UTC at an instant, such as `UTC+08:00`.
///
/// Read beside a zone name: "UTC+08:00", "UTC-03:30", "UTC+00:00". `None` for
/// a zone the bundled database does not know.
///
/// Shared helper: `let offset = bilibi_datetime::utc_offset_label(zone, Timestamp::now());`
pub fn utc_offset_label(zone: &str, at: Timestamp) -> Option<String> {
    let minutes = TimeZone::get(zone).ok()?.to_offset(at).seconds() / 60;
    Some(format!(
        "UTC{}{:02}:{:02}",
        if minutes < 0 { '-' } else { '+' },
        minutes.abs() / 60,
        minutes.abs() % 60
    ))
}

/// The most zones one search offers.
const ZONE_HITS: usize = 20;

/// The zones a `bilibi_ui::TimeZoneField` offers for what was typed, each
/// raising its bare IANA name and showing its UTC offset now. A zone matches
/// when its name contains the text, spaces standing for underscores ("new
/// york" finds America/New_York), and those whose city starts with it come
/// first. With no text, the first page of zones with `current` first, so the
/// list opens ready to pick without the page carrying all ~600 zones. At most
/// 20. A pick is still checked with [`valid_timezone`] on save.
pub fn timezone_hits(query: &str, current: Option<&str>) -> Vec<bilibi_ui::PickerHit> {
    let wanted = query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
        .to_lowercase();
    let mut found: Vec<(bool, String)> = timezones()
        .into_iter()
        .filter_map(|name| {
            if wanted.is_empty() {
                return Some((current != Some(name.as_str()), name));
            }
            let lower = name.to_lowercase();
            let city = lower.rsplit('/').next().unwrap_or(&lower);
            lower
                .contains(&wanted)
                .then(|| (!city.starts_with(&wanted), name))
        })
        .collect();
    found.sort();
    found.truncate(ZONE_HITS);
    let now = Timestamp::now();
    found
        .into_iter()
        .map(|(_, name)| bilibi_ui::PickerHit {
            kind_label: utc_offset_label(&name, now).unwrap_or_default(),
            value: name.clone(),
            label: name,
            instant: None,
        })
        .collect()
}

/// Server-authorized display metadata for one request or page process. It is
/// the only input presentation needs, so a browser can enhance on top of it
/// but never decides company or UTC text itself.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayContext {
    pub mode: Mode,
    /// Company IANA zone, used in `Mode::Company` and by `Clock::resolve` when
    /// `Mode::Local` has no usable browser zone.
    pub timezone: String,
    /// The regional code to format numbers with (see `bilibi_locale::Numbers`).
    pub locale: &'static str,
}
impl DisplayContext {
    /// Before authentication: browser-local with a truthful UTC fallback text,
    /// the pre-policy behavior.
    pub fn anonymous() -> Self {
        Self {
            mode: Mode::Local,
            timezone: DEFAULT_TIMEZONE.to_owned(),
            locale: bilibi_locale::FALLBACK,
        }
    }

    /// Both server-decidable texts for one instant plus the mode's own pick.
    /// Carrying both lets the browser follow a mode change by copying a server
    /// string; `Local` is the one mode only the browser can format.
    pub fn render(&self, instant: Timestamp, format: Format, precision: Precision) -> Rendered {
        let pattern = format.pattern(precision);
        let utc = format!("{} UTC", instant.strftime(&pattern));
        // An unconvertible zone renders the truthful stored value rather than
        // a wrong local-looking one.
        let company = TimeZone::get(&self.timezone)
            .map(|tz| {
                let zoned = instant.to_zoned(tz);
                format!("{} {}", zoned.strftime(&pattern), zoned.strftime("%Z"))
            })
            .unwrap_or_else(|_| utc.clone());
        Rendered {
            iso: instant.to_string(),
            text: match self.mode {
                Mode::Company | Mode::Local => company.clone(),
                Mode::Utc => utc.clone(),
            },
            company,
            utc,
            mode: self.mode,
        }
    }

    /// Stored timestamps that arrive without an offset are UTC by contract.
    pub fn render_naive_utc(
        &self,
        stored: civil::DateTime,
        format: Format,
        precision: Precision,
    ) -> Option<Rendered> {
        let instant = TimeZone::UTC.to_timestamp(stored).ok()?;
        Some(self.render(instant, format, precision))
    }

    /// A calendar date is zone-free: no mode logic, no zone suffix.
    pub fn render_date(&self, date: civil::Date) -> String {
        date.strftime(DATE).to_string()
    }

    /// A Gregorian month column heading in the reader's regional locale,
    /// e.g. "Sep 2026" (English) or "sept. 2026" (French). No timezone applies.
    ///
    /// English locales share the three-letter month abbreviations of
    /// [`Self::render_date`] (`Jan`..`Dec`), so month headings and dates never
    /// disagree on the same screen. Other locales format the Gregorian month
    /// and year with ICU's compiled CLDR data.
    pub fn month_label(&self, date: civil::Date) -> String {
        let locale = bilibi_locale::normalize(self.locale).unwrap_or(bilibi_locale::FALLBACK);
        if bilibi_locale::language(locale) == "en" {
            return date.strftime(MONTH_YEAR).to_string();
        }
        use icu_datetime::{fieldsets::YM, input::Date, FixedCalendarDateTimeFormatter};
        let locale: icu_locale::Locale = locale.parse().expect("catalogue locales are valid");
        let formatter = FixedCalendarDateTimeFormatter::try_new(locale.into(), YM::medium())
            .expect("compiled Gregorian month formatting data");
        let date = Date::try_new_gregorian(date.year().into(), date.month() as u8, 1)
            .expect("jiff year and month are valid Gregorian fields");
        formatter.format(&date).to_string()
    }

    /// The calendar a period filter reads "today" against.
    pub fn clock(&self, browser_zone: Option<&str>, now: Timestamp) -> Clock {
        Clock::resolve(self, browser_zone, now)
    }
}

/// A calendar date on a printed document, in the document's language: "6 May
/// 2026" in English, "6 Mei 2026" in Malay. A document has a language of its
/// own and no reader; a page uses [`DisplayContext::render_date`].
pub fn date_in(language: &str, date: civil::Date) -> String {
    if bilibi_locale::language(language) != "en" {
        if let Ok(locale) = language.parse::<icu_locale::Locale>() {
            use icu_datetime::{fieldsets::YMD, input::Date, FixedCalendarDateTimeFormatter};
            let formatter = FixedCalendarDateTimeFormatter::try_new(locale.into(), YMD::medium())
                .expect("compiled Gregorian date formatting data");
            let date =
                Date::try_new_gregorian(date.year().into(), date.month() as u8, date.day() as u8)
                    .expect("jiff dates are valid Gregorian fields");
            return formatter.format(&date).to_string();
        }
    }
    date.strftime(DATE).to_string()
}

/// An instant on a printed document, in the document's language and in UTC
/// because no reader gives a zone: "6 Nov 2026, 09:13 UTC".
pub fn utc_in(language: &str, at: Timestamp) -> String {
    let utc = TimeZone::UTC.to_datetime(at);
    format!(
        "{}, {} UTC",
        date_in(language, utc.date()),
        utc.strftime("%H:%M")
    )
}

/// The one date format every page shows: "6 Nov 2026". The day has no
/// leading zero and the month is a short English word, so no reader takes
/// 06/11 for 11 June; the shared date input (`base/ui`) reads and shows the
/// same, and `assets/datetime.js` formats the `local` mode the same way.
pub(crate) const DATE: &str = "%-d %b %Y";

/// Month-year heading paired with [`DATE`] for English locales: "Sep 2026".
/// Sharing `%b` with [`DATE`] keeps all twelve months aligned across every
/// English regional code instead of CLDR's divergent abbreviations ("Sept",
/// "June", "July").
const MONTH_YEAR: &str = "%b %Y";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Date,
    Time,
    DateTime,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Precision {
    Minute,
    Second,
}
impl Format {
    fn pattern(self, precision: Precision) -> String {
        let clock = match precision {
            Precision::Minute => "%H:%M",
            Precision::Second => "%H:%M:%S",
        };
        match self {
            Self::Date => DATE.to_owned(),
            Self::Time => clock.to_owned(),
            Self::DateTime => format!("{DATE}, {clock}"),
        }
    }
}

pub struct Rendered {
    /// RFC 3339 UTC, for a `<time datetime>` attribute.
    pub iso: String,
    pub company: String,
    pub utc: String,
    /// The text for the context's own mode. `Local` is formatted by the
    /// browser, so outside one it reads as the site zone (`company`), never
    /// a silent UTC; `Utc` is the UTC text.
    pub text: String,
    pub mode: Mode,
}

/// One [`DisplayPolicy::snapshot`] read.
pub struct Snapshot {
    /// Every resolved key, by name.
    pub found: BTreeMap<String, bilibi_settings::Resolved>,
    pub mode: Mode,
    pub timezone: String,
    /// Whether the person has a stored time-display mode. An unreadable stored
    /// value counts as chosen, so nothing writes over it.
    pub mode_chosen: bool,
}

/// Resolves and stores the policy settings. Every call takes the sealed actor;
/// a request can never name another user.
pub struct DisplayPolicy {
    settings: Arc<Settings>,
}
impl DisplayPolicy {
    pub fn new(settings: Arc<Settings>) -> Self {
        Self { settings }
    }

    /// `locale` is what the caller already resolved (once per request), so it
    /// is not resolved again here. `company` is a request, not a proof: the
    /// Settings company provider reproves it on this connection, and a missing
    /// provider or ineligible company refuses. `None` means the session's
    /// current company, if it has one; that one reads as no company when it
    /// can no longer be proven.
    pub async fn display(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        company: Option<OrganisationId>,
        locale: &'static str,
    ) -> Result<DisplayContext> {
        let Snapshot { mode, timezone, .. } = self.snapshot(client, actor, company, &[]).await?;
        Ok(DisplayContext {
            mode,
            timezone,
            locale,
        })
    }

    /// Resolves `locales` and [`DisplayPolicy::display`] from one settings
    /// snapshot, asking `locales` for the installation locale only when no
    /// locale row is stored.
    pub async fn for_actor(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        locales: &bilibi_locale::Locales,
        company: Option<OrganisationId>,
    ) -> Result<DisplayContext> {
        let Snapshot {
            found,
            mode,
            timezone,
            ..
        } = self
            .snapshot(client, actor, company, &[bilibi_locale::LOCALE_KEY])
            .await?;
        let row = found
            .get(bilibi_locale::LOCALE_KEY)
            .ok_or(Error::Internal)?;
        let locale = locales.resolve_row(client, actor, row).await?;
        Ok(DisplayContext {
            mode,
            timezone,
            locale,
        })
    }

    /// The display policy and the caller's own `keys`, from one settings read.
    /// `company` is as in [`DisplayPolicy::display`]. When a stored value fails
    /// validation, the display policy takes its defaults and `keys` are read
    /// without it.
    pub async fn snapshot(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        company: Option<OrganisationId>,
        keys: &[&str],
    ) -> Result<Snapshot> {
        // No named company means the session's own: a company's zone must
        // reach every page the signed-in person reads, not only those whose
        // owner remembered to pass it. A session company that can no longer be
        // proven reads as no company instead of breaking the page; a company
        // the caller named still refuses.
        let all = [&[MODE_KEY, TIMEZONE_KEY], keys].concat();
        let from_session = company.is_none();
        let company = company.or_else(|| actor.current_company());
        let mut read = self
            .settings
            .resolve_many(client, actor, Target::User { company }, &all)
            .await;
        if from_session
            && company.is_some()
            && matches!(read, Err(Error::Forbidden | Error::NotFound))
        {
            read = self
                .settings
                .resolve_many(client, actor, Target::User { company: None }, &all)
                .await;
        }
        let (found, unreadable) = match read {
            Ok(found) => (found, false),
            // A stored zone that no longer converts must not break every page:
            // present the declared default and leave the bad value visible on
            // the editor that can fix it.
            Err(Error::Invalid) => (
                self.settings
                    .resolve_many(client, actor, Target::User { company: None }, keys)
                    .await?,
                true,
            ),
            Err(error) => return Err(error),
        };
        let mode = found
            .get(MODE_KEY)
            .and_then(|r| r.value.as_str())
            .and_then(Mode::parse)
            .unwrap_or(Mode::DEFAULT);
        let timezone = found
            .get(TIMEZONE_KEY)
            .and_then(|r| r.value.as_str())
            .filter(|zone| valid_timezone(zone))
            .map_or_else(|| DEFAULT_TIMEZONE.to_owned(), str::to_owned);
        let mode_chosen = unreadable || found.get(MODE_KEY).is_some_and(|r| r.overridden);
        Ok(Snapshot {
            found,
            mode,
            timezone,
            mode_chosen,
        })
    }

    pub async fn put_mode(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        mode: &str,
    ) -> Result<Mode> {
        let mode = Mode::parse(mode).ok_or(Error::Invalid)?;
        self.settings
            .put(
                tx,
                actor,
                Target::User { company: None },
                MODE_KEY,
                json!(mode.as_str()),
            )
            .await?;
        Ok(mode)
    }

    /// Stores `mode` only while the person has no stored mode. The check and
    /// the write are one locked settings operation, so a capture that arrives
    /// after an explicit choice leaves that choice alone. Returns whether it
    /// stored the mode.
    pub async fn put_mode_if_unset(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        mode: &str,
    ) -> Result<bool> {
        let mode = Mode::parse(mode).ok_or(Error::Invalid)?;
        self.settings
            .put_if_absent(
                tx,
                actor,
                Target::User { company: None },
                MODE_KEY,
                json!(mode.as_str()),
            )
            .await
    }

    pub async fn delete_mode(&self, tx: &mut MutationTransaction<'_>, actor: &Scope) -> Result<()> {
        self.settings
            .delete(tx, actor, Target::User { company: None }, MODE_KEY)
            .await
    }
}

fn timezone_accepts(value: &Value) -> bool {
    value.as_str().is_some_and(valid_timezone)
}
fn mode_accepts(value: &Value) -> bool {
    value.as_str().and_then(Mode::parse).is_some()
}

// The `localization.timezone` definition names Core Company's
// `admin.company.update` as its editor capability (`editable:
// "company.profile"`); the key is a durable contract Authz checks against the
// installed vocabulary at boot. The settings editor shows it under a picked
// company (K15); it has no global scope, so the global page never does.
inventory::submit! {
    Contribution::new(DEFINITIONS, TIMEZONE_KEY,
        Provenance { module: "base/datetime", source: file!(), line: line!() },
        &Setting::Definition(Definition {
            value_type: ValueType::String,
            scopes: &[ScopeKind::Tenant, ScopeKind::Company],
            default: || json!(DEFAULT_TIMEZONE),
            nullable: false, encrypted: false, minimum: None, maximum: None,
            validator: Some(Validator { accepts: timezone_accepts, message: "must be a valid IANA timezone" }),
            editor: Some(bilibi_settings::Editor {
                group: "Company profile",
                label: "Timezone",
                help: "Default timezone for this company.",
                capability: Some("admin.company.update"),
                reveal_duration_ms: 5_000,
            }),
        }))
}
inventory::submit! {
    Contribution::new(DEFINITIONS, MODE_KEY,
        Provenance { module: "base/datetime", source: file!(), line: line!() },
        &Setting::Definition(Definition {
            value_type: ValueType::String,
            scopes: &[ScopeKind::User],
            default: || json!(Mode::DEFAULT.as_str()),
            nullable: false, encrypted: false, minimum: None, maximum: None,
            validator: Some(Validator { accepts: mode_accepts, message: "must be company, local or utc" }),
            editor: None,
        }))
}

inventory::submit! {
    Module {
        id: "base/datetime",
        layer: Layer::Base,
        dependencies: &["base/locale", "base/settings", "base/ui"],
        migrations: &[("base-datetime-001-company-today", include_str!("../migrations/001-company-today.sql"))],
        services: &[Service { id: "base/datetime.display", factory: |services| {
            Ok(Arc::new(DisplayPolicy::new(services.get::<Settings>("base/settings.store")?)))
        }}],
    }
}
