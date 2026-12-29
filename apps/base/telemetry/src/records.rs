//! What was received: machines, their metrics with the latest value, and the
//! history of one metric.
use crate::{Telemetry, VIEW};
use bilibi_database::{Error, ListRead, ListWindow, Result};
use bilibi_tenancy::Scope;
use std::time::SystemTime;
use tokio_postgres::{GenericClient, Row};

/// The most history points one read answers with.
pub(crate) const READINGS_MAX: i64 = 1_000;
/// The most metrics one machine page lists.
const METRICS_MAX: i64 = 2_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MachineStatus {
    Online,
    Offline,
    /// Its broker is not connected, so nothing is known.
    Unknown,
}
impl MachineStatus {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Unknown => "no_connection",
        }
    }
}

/// A Sparkplug edge node, or a device under one.
#[derive(Clone, Debug)]
pub struct Machine {
    pub id: i64,
    pub broker_id: i64,
    pub broker: String,
    pub group: String,
    pub node: String,
    /// Empty for the edge node itself.
    pub device: String,
    pub status: MachineStatus,
    pub metrics: i64,
    pub last_seen_at: SystemTime,
}
impl Machine {
    /// The device's name, or the edge node's.
    pub fn name(&self) -> &str {
        if self.device.is_empty() {
            &self.node
        } else {
            &self.device
        }
    }
}

#[derive(Clone, Debug)]
pub struct Metric {
    pub id: i64,
    pub machine_id: i64,
    pub name: String,
    /// The Sparkplug data type number.
    pub datatype: i32,
    pub unit: String,
    /// The latest value's exact text; absent when null or not stored.
    pub value: Option<String>,
    pub number: Option<f64>,
    pub at: Option<SystemTime>,
}

#[derive(Clone, Debug)]
pub struct Reading {
    pub at: SystemTime,
    pub value: Option<String>,
    pub number: Option<f64>,
}

/// The average of one slice of a period.
#[derive(Clone, Copy, Debug)]
pub struct Point {
    pub at: SystemTime,
    pub average: f64,
}

/// Which machines to list.
pub type MachineList<'a> = ListWindow<'a>;

const FROM: &str = "base_telemetry_machines m JOIN base_telemetry_brokers b ON b.id=m.broker_id AND b.tenant_id=m.tenant_id";
const COLUMNS: &str = "m.id,b.id,b.name,m.group_id,m.node_id,m.device_id,m.online,COALESCE(b.enabled AND b.connected AND b.heard_at>now()-interval '45 seconds',false),(SELECT count(*) FROM base_telemetry_metrics x WHERE x.tenant_id=m.tenant_id AND x.machine_id=m.id),m.last_seen_at";
const METRIC_COLUMNS: &str = "id,machine_id,name,datatype,unit,value,number,at";

fn machine(row: &Row) -> Machine {
    let (online, connected): (bool, bool) = (row.get(6), row.get(7));
    Machine {
        id: row.get(0),
        broker_id: row.get(1),
        broker: row.get(2),
        group: row.get(3),
        node: row.get(4),
        device: row.get(5),
        status: match (connected, online) {
            (false, _) => MachineStatus::Unknown,
            (true, true) => MachineStatus::Online,
            (true, false) => MachineStatus::Offline,
        },
        metrics: row.get(8),
        last_seen_at: row.get(9),
    }
}

fn metric(row: &Row) -> Metric {
    Metric {
        id: row.get(0),
        machine_id: row.get(1),
        name: row.get(2),
        datatype: row.get(3),
        unit: row.get(4),
        value: row.get(5),
        number: row.get(6),
        at: row.get(7),
    }
}

impl Telemetry {
    /// One page of machines and how many match.
    pub async fn machines(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        window: MachineList<'_>,
    ) -> Result<(Vec<Machine>, i64)> {
        bilibi_authz::authorize_key(client, scope, VIEW).await?;
        let tenant = scope.tenant();
        let (rows, total) = ListRead {
            from: FROM,
            filter: "m.tenant_id=$1 AND b.removed_at IS NULL",
            params: &[&tenant],
            search: &["m.group_id", "m.node_id", "m.device_id", "b.name"],
            sort: &[
                (
                    "machine",
                    "lower(COALESCE(NULLIF(m.device_id,''),m.node_id))",
                ),
                ("group", "lower(m.group_id)"),
                ("broker", "lower(b.name)"),
                ("last_seen", "m.last_seen_at"),
            ],
            tie: "m.id",
        }
        .page(client, COLUMNS, window)
        .await?;
        Ok((rows.iter().map(machine).collect(), total))
    }

    pub async fn machine(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Machine> {
        bilibi_authz::authorize_key(client, scope, VIEW).await?;
        client
            .query_opt(&format!("SELECT {COLUMNS} FROM {FROM} WHERE m.tenant_id=$1 AND m.id=$2 AND b.removed_at IS NULL"), &[&scope.tenant(), &id])
            .await?
            .map(|row| machine(&row))
            .ok_or(Error::NotFound)
    }

    /// A machine's metrics by name, at most 2,000.
    pub async fn metrics(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        machine_id: i64,
    ) -> Result<Vec<Metric>> {
        self.machine(client, scope, machine_id).await?;
        Ok(client
            .query(&format!("SELECT {METRIC_COLUMNS} FROM base_telemetry_metrics WHERE tenant_id=$1 AND machine_id=$2 ORDER BY lower(name),id LIMIT $3"), &[&scope.tenant(), &machine_id, &METRICS_MAX])
            .await?
            .iter()
            .map(metric)
            .collect())
    }

    /// One metric and the machine it belongs to.
    pub async fn metric(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<(Metric, Machine)> {
        bilibi_authz::authorize_key(client, scope, VIEW).await?;
        let found = client
            .query_opt(&format!("SELECT {METRIC_COLUMNS} FROM base_telemetry_metrics WHERE tenant_id=$1 AND id=$2"), &[&scope.tenant(), &id])
            .await?
            .map(|row| metric(&row))
            .ok_or(Error::NotFound)?;
        let owner = self.machine(client, scope, found.machine_id).await?;
        Ok((found, owner))
    }

    /// A metric's history between two instants, newest first.
    pub async fn readings(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        metric_id: i64,
        since: Option<SystemTime>,
        until: Option<SystemTime>,
        limit: i64,
    ) -> Result<Vec<Reading>> {
        self.metric(client, scope, metric_id).await?;
        Ok(client
            .query("SELECT at,value,number FROM base_telemetry_readings WHERE tenant_id=$1 AND metric_id=$2 AND ($3::timestamptz IS NULL OR at>=$3) AND ($4::timestamptz IS NULL OR at<$4) ORDER BY at DESC LIMIT $5", &[&scope.tenant(), &metric_id, &since, &until, &limit.clamp(1, READINGS_MAX)])
            .await?
            .into_iter()
            .map(|row| Reading {
                at: row.get(0),
                value: row.get(1),
                number: row.get(2),
            })
            .collect())
    }

    /// The last 24 hours of a number, averaged over half-hour slices, oldest
    /// first. A slice with no reading is absent.
    pub async fn last_day(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        metric_id: i64,
    ) -> Result<Vec<Point>> {
        self.metric(client, scope, metric_id).await?;
        Ok(client
            .query("SELECT date_bin('30 minutes',at,'2000-01-01Z') AS slice,avg(number) FROM base_telemetry_readings WHERE tenant_id=$1 AND metric_id=$2 AND at>now()-interval '24 hours' AND number IS NOT NULL GROUP BY slice ORDER BY slice", &[&scope.tenant(), &metric_id])
            .await?
            .into_iter()
            .map(|row| Point {
                at: row.get(0),
                average: row.get(1),
            })
            .collect())
    }
}
