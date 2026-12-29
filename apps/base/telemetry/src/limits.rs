//! The most one tenant and one broker may make the server keep. Every number
//! is an operator setting; `Full` is what a listener had to leave out.
use bilibi_database::{Error, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Settings, ValueType, DEFINITIONS};
use bilibi_tenancy::ReadClient;
use serde_json::json;

/// The settings, in the order System Settings is asked to show them.
pub(crate) const BROKERS: &str = "telemetry.brokers_max";
pub(crate) const MACHINES: &str = "telemetry.broker_machines_max";
pub(crate) const VALUES: &str = "telemetry.broker_values_max";
pub(crate) const HISTORY: &str = "telemetry.history_readings_max";

const BROKERS_DEFAULT: i64 = 10;
/// The Brokers list reads one tenant's brokers whole.
pub(crate) const BROKERS_LISTED: i64 = 100;
const MACHINES_DEFAULT: i64 = 10_000;
const VALUES_DEFAULT: i64 = 100_000;
const HISTORY_DEFAULT: i64 = 100_000_000;

macro_rules! setting {
    ($key:expr, $default:expr, $maximum:expr, $label:literal, $help:literal) => {
        inventory::submit! { Contribution::new(DEFINITIONS, $key, Provenance { module: "base/telemetry", source: file!(), line: line!() }, &Setting::Definition(Definition {
            value_type: ValueType::Integer, scopes: &[ScopeKind::Global], default: || json!($default), nullable: false, encrypted: false,
            minimum: Some(1.0), maximum: Some($maximum as f64), validator: None,
            editor: Some(Editor { group: "Machines", label: $label, help: $help, capability: None, reveal_duration_ms: 5_000 }),
        })) }
    };
}
setting!(
    BROKERS,
    BROKERS_DEFAULT,
    BROKERS_LISTED,
    "Brokers per tenant",
    "No more brokers can be added past this number."
);
setting!(
    MACHINES,
    MACHINES_DEFAULT,
    100_000,
    "Machines per broker",
    "New machines past this number are left out."
);
setting!(
    VALUES,
    VALUES_DEFAULT,
    1_000_000,
    "Values per broker",
    "New values past this number are left out."
);
setting!(
    HISTORY,
    HISTORY_DEFAULT,
    10_000_000_000_i64,
    "History readings per tenant",
    "Past this number the oldest readings are deleted."
);

/// What one listener may keep.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Limits {
    /// Edge nodes and devices of one broker.
    pub machines: usize,
    /// Metrics of one broker.
    pub values: usize,
    /// History rows of the broker's tenant, over all its brokers.
    pub history: i64,
}

async fn number(settings: &Settings, client: &dyn ReadClient, key: &str) -> Result<i64> {
    settings
        .get_global(client, key)
        .await?
        .as_i64()
        .ok_or(Error::Invalid)
}

pub(crate) async fn brokers(settings: &Settings, client: &dyn ReadClient) -> Result<i64> {
    number(settings, client, BROKERS).await
}

pub(crate) async fn load(settings: &Settings, client: &dyn ReadClient) -> Result<Limits> {
    let size = |value: i64| usize::try_from(value).map_err(|_| Error::Invalid);
    Ok(Limits {
        machines: size(number(settings, client, MACHINES).await?)?,
        values: size(number(settings, client, VALUES).await?)?,
        history: number(settings, client, HISTORY).await?,
    })
}

/// Which limits a listener has reached.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Full {
    pub machines: bool,
    pub values: bool,
    pub history: bool,
}

pub(crate) const MACHINE_LIMIT: &str = "machine_limit";
pub(crate) const VALUE_LIMIT: &str = "value_limit";
pub(crate) const HISTORY_LIMIT: &str = "history_limit";

impl Full {
    /// The code the broker shows while connected: what was left out comes
    /// before what was only trimmed.
    pub(crate) fn code(self, other: Full) -> Option<&'static str> {
        if self.machines || other.machines {
            Some(MACHINE_LIMIT)
        } else if self.values || other.values {
            Some(VALUE_LIMIT)
        } else {
            (self.history || other.history).then_some(HISTORY_LIMIT)
        }
    }
}

/// Whether `code` is a reached limit rather than a failed connection.
pub(crate) fn is_limit(code: &str) -> bool {
    [MACHINE_LIMIT, VALUE_LIMIT, HISTORY_LIMIT].contains(&code)
}
