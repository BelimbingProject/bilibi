//! The listener's writes: machines, metrics, latest values and history. They
//! are machine measurements, not anyone's business change, so they are not
//! audited (as Integration's exchange log and Perf are not). Every batch is
//! fenced by the broker's version, so a listener that holds changed or removed
//! settings writes nothing more. `brokers.readings` counts a broker's history
//! rows for the history limit: whatever adds or deletes readings of a listed
//! broker moves it in the same transaction.
use crate::{
    limits::{Full, Limits},
    session::{Effect, Machine, Sample},
};
use bilibi_database::{ClientWrapper, Result, UnitTransaction};
use std::{
    collections::{HashMap, HashSet},
    time::SystemTime,
};

/// History rows deleted per pass, so a pass never holds up the messages.
const PRUNE_BATCH: i64 = 5_000;
/// Ids remembered before they are dropped and looked up again.
const CACHE_MAX: usize = 100_000;

/// The broker a listener writes for, at the version it connected with.
#[derive(Clone, Copy)]
pub(crate) struct Fence {
    pub tenant: i64,
    pub broker: i64,
    pub version: i64,
}

/// Row ids this listener has already looked up; `None` for a row the broker's
/// limits left out.
#[derive(Default)]
pub(crate) struct Cache {
    machines: HashMap<Machine, Option<i64>>,
    metrics: HashMap<(i64, String), Option<i64>>,
}

/// How many rows the broker has, counted once a connection, and what its
/// limits left out. Only this listener adds rows for the broker.
pub(crate) struct Kept {
    pub limits: Limits,
    pub machines: usize,
    pub values: usize,
    pub full: Full,
}
impl Kept {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            limits,
            machines: 0,
            values: 0,
            full: Full::default(),
        }
    }
}

#[derive(Default)]
struct Batch {
    metric: Vec<i64>,
    at: Vec<SystemTime>,
    value: Vec<Option<String>>,
    number: Vec<Option<f64>>,
}
impl Batch {
    fn push(&mut self, metric: i64, sample: &Sample) {
        if let Some(value) = &sample.value {
            self.metric.push(metric);
            self.at.push(sample.at);
            self.value.push(value.text.clone());
            self.number.push(value.number);
        }
    }
}

/// History to keep and the newest value of each metric.
#[derive(Default)]
struct Writes<'a> {
    history: Batch,
    latest: HashMap<i64, &'a Sample>,
}
impl<'a> Writes<'a> {
    fn add(&mut self, metric: i64, sample: &'a Sample) {
        if !sample.transient {
            self.history.push(metric, sample);
        }
        // A buffered old value is history; a null keeps its own time.
        if !sample.historical && sample.value.is_some() {
            let newest = self.latest.entry(metric).or_insert(sample);
            if sample.at >= newest.at {
                *newest = sample;
            }
        }
    }
}

async fn machine_id(
    tx: &UnitTransaction<'_>,
    fence: Fence,
    cache: &mut Cache,
    machine: &Machine,
) -> Result<Option<i64>> {
    if let Some(id) = cache.machines.get(machine) {
        return Ok(*id);
    }
    let found = tx.query_opt("SELECT id FROM base_telemetry_machines WHERE tenant_id=$1 AND broker_id=$2 AND group_id=$3 AND node_id=$4 AND device_id=$5", &[&fence.tenant, &fence.broker, &machine.group, &machine.node, &machine.device]).await?.map(|row| row.get::<_, i64>(0));
    if let Some(id) = found {
        cache.machines.insert(machine.clone(), Some(id));
    }
    Ok(found)
}

async fn born<'a>(
    tx: &UnitTransaction<'_>,
    fence: Fence,
    cache: &mut Cache,
    kept: &mut Kept,
    machine: &Machine,
    samples: &'a [Sample],
    writes: &mut Writes<'a>,
) -> Result<()> {
    let known = machine_id(tx, fence, cache, machine).await?;
    if known.is_none() {
        if kept.machines >= kept.limits.machines {
            cache.machines.insert(machine.clone(), None);
            kept.full.machines = true;
            return Ok(());
        }
        kept.machines += 1;
    }
    let id: i64 = tx.query_one("INSERT INTO base_telemetry_machines(tenant_id,broker_id,group_id,node_id,device_id,online,born_at,last_seen_at) VALUES($1,$2,$3,$4,$5,true,now(),now()) ON CONFLICT (broker_id,group_id,node_id,device_id) DO UPDATE SET online=true,born_at=now(),last_seen_at=now() RETURNING id", &[&fence.tenant, &fence.broker, &machine.group, &machine.node, &machine.device]).await?.get(0);
    cache.machines.insert(machine.clone(), Some(id));
    // A node's birth starts a new session: its devices send theirs again.
    if machine.device.is_empty() {
        tx.execute("UPDATE base_telemetry_machines SET online=false WHERE tenant_id=$1 AND broker_id=$2 AND group_id=$3 AND node_id=$4 AND device_id<>''", &[&fence.tenant, &fence.broker, &machine.group, &machine.node]).await?;
    }
    let mut seen = HashSet::new();
    let (mut names, mut types, mut units) = (Vec::new(), Vec::new(), Vec::new());
    for sample in samples {
        if seen.insert(sample.name.as_str()) {
            names.push(sample.name.as_str());
            types.push(sample.datatype as i32);
            units.push(sample.unit.as_deref().unwrap_or_default());
        }
    }
    // Names the machine has not had before, past the limit, are left out.
    let mut had = HashSet::new();
    if known.is_some() {
        for row in tx.query("SELECT name FROM base_telemetry_metrics WHERE tenant_id=$1 AND machine_id=$2 AND name=ANY($3)", &[&fence.tenant, &id, &names]).await? {
            had.insert(row.get::<_, String>(0));
        }
    }
    let mut at = 0;
    while at < names.len() {
        if had.contains(names[at]) {
            at += 1;
        } else if kept.values < kept.limits.values {
            kept.values += 1;
            at += 1;
        } else {
            cache.metrics.insert((id, names[at].to_owned()), None);
            kept.full.values = true;
            names.swap_remove(at);
            types.swap_remove(at);
            units.swap_remove(at);
        }
    }
    for row in tx.query("INSERT INTO base_telemetry_metrics(tenant_id,machine_id,name,datatype,unit) SELECT $1,$2,u.* FROM unnest($3::text[],$4::int4[],$5::text[]) u ON CONFLICT (machine_id,name) DO UPDATE SET datatype=excluded.datatype,unit=excluded.unit RETURNING id,name", &[&fence.tenant, &id, &names, &types, &units]).await? {
        cache.metrics.insert((id, row.get(1)), Some(row.get(0)));
    }
    for sample in samples {
        if let Some(Some(metric)) = cache.metrics.get(&(id, sample.name.clone())) {
            writes.add(*metric, sample);
        }
    }
    Ok(())
}

/// Stores one batch of effects, and answers how many readings it added to the
/// history. `None` when the broker changed or was removed since the listener
/// connected: nothing is written.
pub(crate) async fn apply(
    client: &mut ClientWrapper,
    fence: Fence,
    cache: &mut Cache,
    kept: &mut Kept,
    effects: &[Effect],
) -> Result<Option<i64>> {
    let tx = client.transaction().await?;
    // The share lock holds off a settings change until this batch commits.
    if tx.query_opt("SELECT id FROM base_telemetry_brokers WHERE tenant_id=$1 AND id=$2 AND version=$3 AND removed_at IS NULL FOR SHARE", &[&fence.tenant, &fence.broker, &fence.version]).await?.is_none() {
        return Ok(None);
    }
    if cache.machines.len() > CACHE_MAX || cache.metrics.len() > CACHE_MAX {
        *cache = Cache::default();
    }
    let mut writes = Writes::default();
    let mut seen = HashSet::new();
    for effect in effects {
        match effect {
            Effect::Birth { machine, samples } => {
                born(&tx, fence, cache, kept, machine, samples, &mut writes).await?;
            }
            Effect::Data { machine, samples } => {
                let Some(id) = machine_id(&tx, fence, cache, machine).await? else {
                    continue;
                };
                seen.insert(id);
                let missing: Vec<&str> = samples
                    .iter()
                    .filter(|sample| !cache.metrics.contains_key(&(id, sample.name.clone())))
                    .map(|sample| sample.name.as_str())
                    .collect();
                if !missing.is_empty() {
                    for row in tx.query("SELECT id,name FROM base_telemetry_metrics WHERE tenant_id=$1 AND machine_id=$2 AND name=ANY($3)", &[&fence.tenant, &id, &missing]).await? {
                        cache.metrics.insert((id, row.get(1)), Some(row.get(0)));
                    }
                    // Born but not kept: left out by a limit, not asked twice.
                    for name in missing {
                        cache.metrics.entry((id, name.to_owned())).or_insert(None);
                    }
                }
                for sample in samples {
                    if let Some(Some(metric)) = cache.metrics.get(&(id, sample.name.clone())) {
                        writes.add(*metric, sample);
                    }
                }
            }
            Effect::Death { machine } => {
                tx.execute("UPDATE base_telemetry_machines SET online=false,died_at=now(),last_seen_at=now() WHERE tenant_id=$1 AND broker_id=$2 AND group_id=$3 AND node_id=$4 AND ($5='' OR device_id=$5) AND online", &[&fence.tenant, &fence.broker, &machine.group, &machine.node, &machine.device]).await?;
            }
            Effect::Rebirth { .. } => {}
        }
    }
    let history = &writes.history;
    let mut added = 0;
    if !history.metric.is_empty() {
        added = tx.execute("INSERT INTO base_telemetry_readings(tenant_id,broker_id,metric_id,at,value,number) SELECT $1,$2,u.* FROM unnest($3::bigint[],$4::timestamptz[],$5::text[],$6::float8[]) u ON CONFLICT (metric_id,at) DO NOTHING", &[&fence.tenant, &fence.broker, &history.metric, &history.at, &history.value, &history.number]).await? as i64;
    }
    if !writes.latest.is_empty() {
        let mut latest = Batch::default();
        for (metric, sample) in &writes.latest {
            latest.push(*metric, sample);
        }
        tx.execute("UPDATE base_telemetry_metrics m SET value=u.value,number=u.number,at=u.at FROM unnest($2::bigint[],$3::timestamptz[],$4::text[],$5::float8[]) u(id,at,value,number) WHERE m.tenant_id=$1 AND m.id=u.id AND (m.at IS NULL OR u.at>=m.at)", &[&fence.tenant, &latest.metric, &latest.at, &latest.value, &latest.number]).await?;
    }
    if !seen.is_empty() {
        let ids: Vec<i64> = seen.into_iter().collect();
        tx.execute("UPDATE base_telemetry_machines SET last_seen_at=now() WHERE tenant_id=$1 AND id=ANY($2)", &[&fence.tenant, &ids]).await?;
    }
    if !effects.is_empty() {
        tx.execute("UPDATE base_telemetry_brokers SET last_message_at=now(),readings=readings+$3 WHERE tenant_id=$1 AND id=$2", &[&fence.tenant, &fence.broker, &added]).await?;
    }
    tx.commit().await?;
    Ok(Some(added))
}

/// Deletes up to `most` of a listed broker's readings, oldest first, only
/// those older than `days` when given. The broker is held first, so two
/// deletions of one history never lock each other out.
async fn drop_oldest(
    tx: &UnitTransaction<'_>,
    tenant: i64,
    broker: i64,
    days: Option<i32>,
    most: i64,
) -> Result<i64> {
    if tx.query_opt("SELECT id FROM base_telemetry_brokers WHERE tenant_id=$1 AND id=$2 AND removed_at IS NULL FOR NO KEY UPDATE", &[&tenant, &broker]).await?.is_none() {
        return Ok(0);
    }
    let gone = tx.execute("DELETE FROM base_telemetry_readings WHERE ctid=ANY(ARRAY(SELECT ctid FROM base_telemetry_readings WHERE broker_id=$2 AND tenant_id=$1 AND at<COALESCE(now()-make_interval(days=>$3),'infinity') ORDER BY at LIMIT $4))", &[&tenant, &broker, &days, &most]).await? as i64;
    tx.execute(
        "UPDATE base_telemetry_brokers SET readings=readings-$3 WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &broker, &gone],
    )
    .await?;
    Ok(gone)
}

/// Holds the tenant's history to `limit` after `added` readings arrived: the
/// broker holding the most gives way, down to no less than an equal share, so
/// a full or quiet broker never starves another. `true` when the history was
/// over.
pub(crate) async fn trim(
    client: &mut ClientWrapper,
    tenant: i64,
    limit: i64,
    added: i64,
) -> Result<bool> {
    // In steps, so a lowered limit never holds up the messages.
    let mut step = added.max(PRUNE_BATCH);
    let mut over = false;
    while step > 0 {
        let tx = client.transaction().await?;
        // One listener of a tenant trims at a time, on a fresh total.
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('base/telemetry.history',$1))",
            &[&tenant],
        )
        .await?;
        let Some(most) = tx.query_opt("SELECT id,readings,(sum(readings) OVER ())::bigint,count(*) OVER () FROM base_telemetry_brokers WHERE tenant_id=$1 AND removed_at IS NULL ORDER BY readings DESC,id LIMIT 1", &[&tenant]).await? else {
            break;
        };
        let (broker, held): (i64, i64) = (most.get(0), most.get(1));
        let (total, brokers): (i64, i64) = (most.get(2), most.get(3));
        if total <= limit {
            break;
        }
        over = true;
        let most = (total - limit).min(held - limit / brokers).min(step);
        let gone = drop_oldest(&tx, tenant, broker, None, most).await?;
        tx.commit().await?;
        if gone == 0 {
            break;
        }
        step -= gone;
    }
    Ok(over)
}

/// Marks a new connection: every machine waits for its birth certificate
/// again. Counts what the broker holds, and answers the edge nodes seen
/// before, to ask them for one.
pub(crate) async fn connected(
    client: &ClientWrapper,
    fence: Fence,
    kept: &mut Kept,
) -> Result<Vec<(String, String)>> {
    client.execute("UPDATE base_telemetry_brokers SET connected=true,heard_at=now(),last_error=NULL WHERE tenant_id=$1 AND id=$2 AND version=$3", &[&fence.tenant, &fence.broker, &fence.version]).await?;
    client.execute("UPDATE base_telemetry_machines SET online=false WHERE tenant_id=$1 AND broker_id=$2 AND online", &[&fence.tenant, &fence.broker]).await?;
    let counts = client.query_one("SELECT (SELECT count(*) FROM base_telemetry_machines WHERE tenant_id=$1 AND broker_id=$2),(SELECT count(*) FROM base_telemetry_metrics m JOIN base_telemetry_machines a ON a.id=m.machine_id AND a.tenant_id=m.tenant_id WHERE a.tenant_id=$1 AND a.broker_id=$2)", &[&fence.tenant, &fence.broker]).await?;
    kept.machines = usize::try_from(counts.get::<_, i64>(0)).unwrap_or(usize::MAX);
    kept.values = usize::try_from(counts.get::<_, i64>(1)).unwrap_or(usize::MAX);
    let asked = i64::try_from(kept.limits.machines).unwrap_or(i64::MAX);
    Ok(client.query("SELECT DISTINCT group_id,node_id FROM base_telemetry_machines WHERE tenant_id=$1 AND broker_id=$2 LIMIT $3", &[&fence.tenant, &fence.broker, &asked]).await?.into_iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// The listener is still connected, with the code of a limit it has reached.
/// `false` when the broker changed.
pub(crate) async fn heartbeat(
    client: &ClientWrapper,
    fence: Fence,
    limit: Option<&str>,
) -> Result<bool> {
    Ok(client.execute("UPDATE base_telemetry_brokers SET heard_at=now(),last_error=$4 WHERE tenant_id=$1 AND id=$2 AND version=$3 AND removed_at IS NULL", &[&fence.tenant, &fence.broker, &fence.version, &limit]).await? == 1)
}

/// The connection is over, with the code of what went wrong.
pub(crate) async fn disconnected(
    client: &ClientWrapper,
    fence: Fence,
    error: Option<&str>,
) -> Result<()> {
    client.execute("UPDATE base_telemetry_brokers SET connected=false,last_error=$4 WHERE tenant_id=$1 AND id=$2 AND version=$3", &[&fence.tenant, &fence.broker, &fence.version, &error]).await?;
    Ok(())
}

/// Deletes one batch of history older than the broker keeps. `true` while
/// more remains.
pub(crate) async fn prune(client: &mut ClientWrapper, fence: Fence, days: i32) -> Result<bool> {
    let tx = client.transaction().await?;
    let gone = drop_oldest(&tx, fence.tenant, fence.broker, Some(days), PRUNE_BATCH).await?;
    tx.commit().await?;
    Ok(gone == PRUNE_BATCH)
}

/// Deletes one batch of a removed broker's history. `true` while more remains.
pub(crate) async fn purge(client: &ClientWrapper, tenant: i64, broker: i64) -> Result<bool> {
    Ok(client.execute("DELETE FROM base_telemetry_readings WHERE ctid=ANY(ARRAY(SELECT ctid FROM base_telemetry_readings WHERE broker_id=$2 AND tenant_id=$1 LIMIT $3))", &[&tenant, &broker, &PRUNE_BATCH]).await? == PRUNE_BATCH as u64)
}
