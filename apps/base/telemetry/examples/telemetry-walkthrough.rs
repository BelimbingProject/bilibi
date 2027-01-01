//! Running proof for machine telemetry, not a unit-test harness. It migrates a
//! disposable database, stands in for both the MQTT broker and the Sparkplug
//! edge nodes on a loopback port, with a codec and payload types of its own,
//! and runs the real listener through the resident supervisor. A failed check
//! exits non-zero.
//!
//! `BILIBI_DISPOSABLE_TELEMETRY_DEMO=yes BILIBI_SETTINGS_KEY=<64 hex>
//! DATABASE_URL=<empty database> cargo run -p bilibi-telemetry --example
//! telemetry-walkthrough`
use bilibi_base::step_up::StepUp;
use bilibi_database::{Db, Error, ListWindow, MutationBoundary, Result};
use bilibi_module_registry::Services;
use bilibi_residents::{Config, Supervisor};
use bilibi_settings::{Settings, Target};
use bilibi_telemetry::{BrokerDraft, BrokerStatus, MachineStatus, Telemetry, SERVICE};
use bilibi_tenancy::{Authentication, Scope};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::Instant,
};
bilibi_walkthrough_fixture::walkthrough_vocabulary!();

const PASSWORD: &str = "walkthrough-secret";

// ---------------------------------------------------------- sparkplug_b.proto

#[derive(Clone, PartialEq, prost::Message)]
struct Payload {
    #[prost(uint64, optional, tag = "1")]
    timestamp: Option<u64>,
    #[prost(message, repeated, tag = "2")]
    metrics: Vec<Metric>,
    #[prost(uint64, optional, tag = "3")]
    seq: Option<u64>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Metric {
    #[prost(string, optional, tag = "1")]
    name: Option<String>,
    #[prost(uint64, optional, tag = "2")]
    alias: Option<u64>,
    #[prost(uint32, optional, tag = "4")]
    datatype: Option<u32>,
    #[prost(message, optional, tag = "9")]
    properties: Option<Properties>,
    #[prost(uint32, optional, tag = "10")]
    int_value: Option<u32>,
    #[prost(uint64, optional, tag = "11")]
    long_value: Option<u64>,
    #[prost(float, optional, tag = "12")]
    float_value: Option<f32>,
    #[prost(bool, optional, tag = "14")]
    boolean_value: Option<bool>,
    #[prost(message, optional, tag = "18")]
    template_value: Option<Template>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Template {
    #[prost(message, repeated, tag = "2")]
    metrics: Vec<Metric>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Properties {
    #[prost(string, repeated, tag = "1")]
    keys: Vec<String>,
    #[prost(message, repeated, tag = "2")]
    values: Vec<Property>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Property {
    #[prost(uint32, optional, tag = "1")]
    datatype: Option<u32>,
    #[prost(string, optional, tag = "8")]
    string_value: Option<String>,
}

fn named(name: &str, alias: u64, datatype: u32) -> Metric {
    Metric {
        name: Some(name.into()),
        alias: Some(alias),
        datatype: Some(datatype),
        ..Metric::default()
    }
}
fn temperature(name: bool, value: f32) -> Metric {
    Metric {
        float_value: Some(value),
        ..if name {
            Metric {
                properties: Some(Properties {
                    keys: vec!["engUnit".into()],
                    values: vec![Property {
                        datatype: Some(12),
                        string_value: Some("°C".into()),
                    }],
                }),
                ..named("Temperature", 1, 9)
            }
        } else {
            Metric {
                alias: Some(1),
                ..Metric::default()
            }
        }
    }
}
/// An Int32 travels as the two's complement of the unsigned field.
fn count(name: bool, value: i32) -> Metric {
    Metric {
        int_value: Some(value as u32),
        ..if name {
            named("Count", 2, 3)
        } else {
            Metric {
                alias: Some(2),
                ..Metric::default()
            }
        }
    }
}
fn birth_sequence(value: u64) -> Metric {
    Metric {
        name: Some("bdSeq".into()),
        datatype: Some(8),
        long_value: Some(value),
        ..Metric::default()
    }
}
fn node_birth(sequence: u64) -> Vec<Metric> {
    let mut rebirth = named("Node Control/Rebirth", 9, 11);
    rebirth.boolean_value = Some(false);
    vec![birth_sequence(sequence), rebirth, temperature(true, 21.5)]
}
fn device_birth() -> Vec<Metric> {
    let motor = Metric {
        name: Some("Motor".into()),
        datatype: Some(19),
        template_value: Some(Template {
            metrics: vec![Metric {
                name: Some("RPM".into()),
                datatype: Some(7),
                int_value: Some(1450),
                ..Metric::default()
            }],
        }),
        ..Metric::default()
    };
    vec![count(true, -5), motor]
}

// ---------------------------------------------------------- the MQTT broker

/// What the host sent.
#[derive(Debug)]
enum Seen {
    Connect {
        client_id: String,
        flags: u8,
        will_topic: String,
        will: Value,
        username: String,
    },
    Subscribe(String, u8),
    Publish {
        topic: String,
        payload: Vec<u8>,
        qos: u8,
        retained: bool,
    },
    Disconnect,
}

enum Command {
    Publish(String, Vec<u8>),
    Drop,
}

/// Messages the broker sends before it confirms the next subscription.
type Early = Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

fn publication(topic: &str, payload: &[u8]) -> Vec<u8> {
    let mut body = (topic.len() as u16).to_be_bytes().to_vec();
    body.extend_from_slice(topic.as_bytes());
    body.extend_from_slice(payload);
    frame(0x30, &body)
}

struct Broker {
    port: u16,
    early: Early,
    seen: mpsc::UnboundedReceiver<Seen>,
    connection: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<Command>>>>,
}

fn text(body: &mut &[u8]) -> String {
    let length = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let value = String::from_utf8_lossy(&body[2..2 + length]).into_owned();
    *body = &body[2 + length..];
    value
}

fn frame(header: u8, body: &[u8]) -> Vec<u8> {
    let mut packet = vec![header];
    let mut length = body.len();
    loop {
        let digit = (length % 128) as u8;
        length /= 128;
        packet.push(if length > 0 { digit | 0x80 } else { digit });
        if length == 0 {
            break;
        }
    }
    packet.extend_from_slice(body);
    packet
}

/// One whole packet off the front of `buffer`.
fn take(buffer: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    let (mut length, mut shift, mut at) = (0usize, 0, 1);
    loop {
        let digit = *buffer.get(at)?;
        length += usize::from(digit & 0x7f) << shift;
        shift += 7;
        at += 1;
        if digit & 0x80 == 0 {
            break;
        }
    }
    if buffer.len() < at + length {
        return None;
    }
    let header = buffer[0];
    let body = buffer[at..at + length].to_vec();
    buffer.drain(..at + length);
    Some((header, body))
}

fn message(topic: &str, seq: Option<u64>, metrics: Vec<Metric>) -> Result<(String, Vec<u8>)> {
    let payload = Payload {
        timestamp: Some(
            u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| Error::Internal)?,
        ),
        metrics,
        seq,
    };
    Ok((
        format!("spBv1.0/Plant/{topic}"),
        prost::Message::encode_to_vec(&payload),
    ))
}

async fn serve(
    mut stream: TcpStream,
    seen: mpsc::UnboundedSender<Seen>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    early: Early,
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        while let Some((header, body)) = take(&mut buffer) {
            let mut rest = body.as_slice();
            match header >> 4 {
                1 => {
                    let _protocol = text(&mut rest);
                    let flags = rest[1];
                    rest = &rest[4..];
                    let client_id = text(&mut rest);
                    let will_topic = text(&mut rest);
                    let will = serde_json::from_str(&text(&mut rest)).unwrap_or(Value::Null);
                    let username = if flags & 0x80 != 0 {
                        text(&mut rest)
                    } else {
                        String::new()
                    };
                    let password = if flags & 0x40 != 0 {
                        text(&mut rest)
                    } else {
                        String::new()
                    };
                    let code = if password == PASSWORD { 0 } else { 4 };
                    stream.write_all(&frame(0x20, &[0, code])).await?;
                    let _ = seen.send(Seen::Connect {
                        client_id,
                        flags,
                        will_topic,
                        will,
                        username,
                    });
                    if code != 0 {
                        return Ok(());
                    }
                }
                8 => {
                    let id = [rest[0], rest[1]];
                    rest = &rest[2..];
                    let filter = text(&mut rest);
                    let qos = rest[0];
                    let first = early
                        .lock()
                        .map(|mut early| std::mem::take(&mut *early))
                        .unwrap_or_default();
                    for (topic, payload) in first {
                        stream.write_all(&publication(&topic, &payload)).await?;
                    }
                    stream.write_all(&frame(0x90, &[id[0], id[1], qos])).await?;
                    let _ = seen.send(Seen::Subscribe(filter, qos));
                }
                3 => {
                    let topic = text(&mut rest);
                    let qos = (header >> 1) & 3;
                    let acknowledged = (qos > 0).then(|| [rest[0], rest[1]]);
                    if acknowledged.is_some() {
                        rest = &rest[2..];
                    }
                    let _ = seen.send(Seen::Publish {
                        topic,
                        payload: rest.to_vec(),
                        qos,
                        retained: header & 1 == 1,
                    });
                    if let Some(id) = acknowledged {
                        let _ = stream.write_all(&frame(0x40, &id)).await;
                    }
                }
                12 => stream.write_all(&frame(0xd0, &[])).await?,
                14 => {
                    let _ = seen.send(Seen::Disconnect);
                    return Ok(());
                }
                _ => {}
            }
        }
        tokio::select! {
            read = stream.read(&mut chunk) => {
                let length = read?;
                if length == 0 {
                    return Ok(());
                }
                buffer.extend_from_slice(&chunk[..length]);
            }
            command = commands.recv() => match command {
                Some(Command::Publish(topic, payload)) => {
                    stream.write_all(&publication(&topic, &payload)).await?;
                }
                Some(Command::Drop) | None => return Ok(()),
            }
        }
    }
}

impl Broker {
    async fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|_| Error::Internal)?;
        let port = listener.local_addr().map_err(|_| Error::Internal)?.port();
        let (sender, seen) = mpsc::unbounded_channel();
        let connection = Arc::new(std::sync::Mutex::new(None));
        let current = connection.clone();
        let early = Early::default();
        let queued = early.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (commands, receiver) = mpsc::unbounded_channel();
                if let Ok(mut current) = current.lock() {
                    *current = Some(commands);
                }
                tokio::spawn(serve(stream, sender.clone(), receiver, queued.clone()));
            }
        });
        Ok(Self {
            port,
            early,
            seen,
            connection,
        })
    }

    fn command(&self, command: Command) -> Result<()> {
        self.connection
            .lock()
            .map_err(|_| Error::Internal)?
            .as_ref()
            .ok_or(Error::Internal)?
            .send(command)
            .map_err(|_| Error::Internal)
    }

    /// An edge node's message.
    fn publish(&self, topic: &str, seq: Option<u64>, metrics: Vec<Metric>) -> Result<()> {
        let (topic, payload) = message(topic, seq, metrics)?;
        self.command(Command::Publish(topic, payload))
    }

    async fn next(&mut self, what: &str) -> Result<Seen> {
        match tokio::time::timeout(Duration::from_secs(20), self.seen.recv()).await {
            Ok(Some(seen)) => Ok(seen),
            _ => {
                println!("FAILED: waiting for {what}");
                Err(Error::Internal)
            }
        }
    }

    /// The rebirth command for `node`, passing over other messages.
    async fn rebirth(&mut self, node: &str) -> Result<()> {
        let wanted = format!("spBv1.0/Plant/NCMD/{node}");
        loop {
            if let Seen::Publish { topic, payload, .. } =
                self.next(&format!("a rebirth request for {node}")).await?
            {
                if topic == wanted {
                    let command = <Payload as prost::Message>::decode(payload.as_slice())
                        .map_err(|_| Error::Internal)?;
                    return check(
                        command.metrics.iter().any(|metric| {
                            metric.name.as_deref() == Some("Node Control/Rebirth")
                                && metric.datatype == Some(11)
                                && metric.boolean_value == Some(true)
                        }),
                        &format!("the host asked {node} for a rebirth"),
                    );
                }
            }
        }
    }

    /// No command reaches `node` for a while.
    async fn quiet(&mut self, node: &str, what: &str) -> Result<()> {
        let until = Instant::now() + Duration::from_millis(1_500);
        let wanted = format!("spBv1.0/Plant/NCMD/{node}");
        loop {
            match tokio::time::timeout_at(until, self.seen.recv()).await {
                Err(_) => return check(true, what),
                Ok(Some(Seen::Publish { topic, .. })) if topic == wanted => {
                    return check(false, what);
                }
                Ok(_) => {}
            }
        }
    }

    fn forget(&mut self) {
        while self.seen.try_recv().is_ok() {}
    }

    /// The listener's next connection, once it has subscribed.
    async fn reconnected(&mut self) -> Result<()> {
        while !matches!(self.next("a new connection").await?, Seen::Connect { .. }) {}
        while !matches!(self.next("SUBSCRIBE").await?, Seen::Subscribe(..)) {}
        Ok(())
    }
}

// ---------------------------------------------------------- checks

fn check(passed: bool, what: &str) -> Result<()> {
    if passed {
        println!("ok: {what}");
        Ok(())
    } else {
        println!("FAILED: {what}");
        Err(Error::Internal)
    }
}

/// Polls `sql` (one boolean) until it is true, or fails with the broker rows.
async fn until(db: &Db, what: &str, sql: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let met: bool = db.get().await?.query_one(sql, &[]).await?.get(0);
        if met {
            println!("ok: {what} ({} ms)", started.elapsed().as_millis());
            return Ok(());
        }
        if started.elapsed() > Duration::from_secs(30) {
            println!("FAILED: {what}");
            for row in db.get().await?.query("SELECT row_to_json(b)::text FROM (SELECT id,connected,last_error,version,enabled,removed_at FROM base_telemetry_brokers) b", &[]).await? {
                println!("  {}", row.get::<_, String>(0));
            }
            return Err(Error::Internal);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn holds(db: &Db, what: &str, sql: &str) -> Result<()> {
    check(db.get().await?.query_one(sql, &[]).await?.get(0), what)
}

struct Proof {
    telemetry: Arc<Telemetry>,
    boundary: Arc<MutationBoundary>,
    settings: Arc<Settings>,
    operator: Scope,
    port: u16,
}

impl Proof {
    fn draft(&self) -> BrokerDraft {
        BrokerDraft {
            name: "Plant broker".into(),
            host: "127.0.0.1".into(),
            port: Some(i64::from(self.port)),
            tls: false,
            username: "bilibi".into(),
            password: None,
            host_id: Some("bilibi-walk".into()),
            history_days: Some(30),
            enabled: true,
        }
    }

    async fn create(&self, db: &mut Db, draft: &BrokerDraft) -> Result<i64> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(
                client,
                self.operator.mutation_context("telemetry.walkthrough"),
            )
            .await?;
        let created = self
            .telemetry
            .create(&mut tx, &self.operator, draft)
            .await?
            .map_err(|_| Error::Invalid)?;
        tx.commit().await?;
        Ok(created.id)
    }

    async fn update(&self, db: &mut Db, id: i64, draft: &BrokerDraft) -> Result<()> {
        check(
            self.save(db, id, draft).await?.is_empty(),
            "the broker saves",
        )
    }

    /// Saves `draft`, or answers the fields refused.
    async fn save(&self, db: &mut Db, id: i64, draft: &BrokerDraft) -> Result<Vec<&'static str>> {
        let version = {
            let client = db.get().await?;
            self.telemetry
                .broker(&**client, &self.operator, id)
                .await?
                .version
        };
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(
                client,
                self.operator.mutation_context("telemetry.walkthrough"),
            )
            .await?;
        if let Err(errors) = self
            .telemetry
            .update(&mut tx, &self.operator, id, version, draft)
            .await?
        {
            return Ok(errors.iter().map(|error| error.field).collect());
        }
        tx.commit().await?;
        Ok(Vec::new())
    }

    /// What the broker shows, when connected and at the limit `code`.
    async fn limited(&self, db: &Db, id: i64, code: &str) -> Result<()> {
        until(
            db,
            &format!("the broker reads as connected with {code}"),
            &format!("SELECT COALESCE(bool_and(connected AND last_error='{code}'), false) FROM base_telemetry_brokers"),
        )
        .await?;
        let client = db.get().await?;
        let shown = self.telemetry.broker(&**client, &self.operator, id).await?;
        check(
            shown.status == BrokerStatus::Limited(code.into()),
            "and as connected and at a limit",
        )
    }

    /// Changes a limit and waits for the listener to start over with it.
    async fn limit(&self, db: &mut Db, broker: &mut Broker, key: &str, value: i64) -> Result<()> {
        broker.forget();
        self.set(db, key, json!(value)).await?;
        broker.reconnected().await?;
        until(db, "a changed limit reconnects the listener", CONNECTED).await
    }

    async fn set(&self, db: &mut Db, key: &str, value: Value) -> Result<()> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(
                client,
                self.operator.mutation_context("telemetry.walkthrough"),
            )
            .await?;
        self.settings
            .put(&mut tx, &self.operator, Target::Global, key, value)
            .await?;
        tx.commit().await
    }
}

const FAILED_WITH: &str = "SELECT COALESCE(bool_and(NOT connected AND last_error='CODE'), false) FROM base_telemetry_brokers";
fn failed_with(code: &str) -> String {
    FAILED_WITH.replace("CODE", code)
}
const COUNTED: &str = "SELECT bool_and(readings=(SELECT count(*) FROM base_telemetry_readings r WHERE r.broker_id=b.id)) FROM base_telemetry_brokers b";
const CONNECTED: &str = "SELECT COALESCE(bool_and(connected AND last_error IS NULL), false) FROM base_telemetry_brokers";

fn online(machine: &str, yes: bool) -> String {
    format!(
        "SELECT count(*)=1 FROM base_telemetry_machines WHERE COALESCE(NULLIF(device_id,''),node_id)='{machine}' AND online={yes}"
    )
}
fn value(metric: &str, expected: &str) -> String {
    format!(
        "SELECT count(*)=1 FROM base_telemetry_metrics WHERE name='{metric}' AND value='{expected}'"
    )
}

async fn walk(pool: &bilibi_database_pool::Pool, db: &mut Db) -> Result<()> {
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let mut services = Services::default();
    services.provide("bootstrap.independent", Arc::new(pool.independent()))?;
    services.provide("bootstrap.background", Arc::new(pool.background()))?;
    services.provide("bootstrap.composition", Arc::new(bilibi_web::composition()))?;
    services.install(&modules)?;
    // This fixture binary enrols no authenticator (README of base/step_up).
    services
        .get::<StepUp>(bilibi_base::step_up::SERVICE)?
        .set_enforced(false);
    let authentication = services.get::<Authentication>("base/tenancy.authentication")?;
    let registry = services.get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    // The fixture's grant-all administrator of the operator's tenant, and the
    // manager of another tenant.
    let (operator, other) = {
        let client = db.get().await?;
        (
            authentication
                .authenticate(&**client, 1, 4, String::new())
                .await?,
            authentication
                .authenticate(&**client, 2, 5, String::new())
                .await?,
        )
    };
    let mut broker = Broker::start().await?;
    let proof = Proof {
        telemetry: services.get::<Telemetry>(SERVICE)?,
        boundary: services.get::<MutationBoundary>("base/database.mutations")?,
        settings: services.get::<Settings>("base/settings.store")?,
        operator,
        port: broker.port,
    };
    proof
        .set(db, "telemetry.reorder_timeout_ms", json!(200))
        .await?;
    let supervisor = Supervisor::from_services(
        &services,
        pool,
        Config {
            capacity: 4,
            poll_interval: Duration::from_millis(100),
            lease_seconds: 15,
            grace: Duration::from_secs(5),
            restart_delay: Duration::from_millis(200),
            max_backoff: Duration::from_secs(1),
            healthy_after: Duration::from_secs(60),
            reproof: Duration::from_secs(1),
            owner: Some("walkthrough".into()),
        },
    )?;
    let (halt, halted) = tokio::sync::watch::channel(false);
    let readers = tokio::spawn(supervisor.run(halted));

    println!("== A broker on a local address is refused until the operator allows it");
    let mut draft = proof.draft();
    draft.password = Some(PASSWORD.into());
    let id = proof.create(db, &draft).await?;
    draft.password = None;
    until(
        db,
        "the listener reports destination_refused",
        &failed_with("destination_refused"),
    )
    .await?;
    holds(db, "the password is stored sealed", &format!("SELECT count(*)=1 FROM base_telemetry_brokers WHERE password_sealed IS NOT NULL AND password_sealed::text NOT LIKE '%{PASSWORD}%'")).await?;
    holds(db, "no audit row holds the password", &format!("SELECT count(*)=0 FROM base_audit_mutations a WHERE row_to_json(a)::text LIKE '%{PASSWORD}%'")).await?;
    proof
        .set(
            db,
            "integration.connector_allowed_destinations",
            json!([format!("127.0.0.1:{}", broker.port)]),
        )
        .await?;

    println!("== The host connects as Sparkplug sets it out");
    let Seen::Connect {
        client_id,
        flags,
        will_topic,
        will,
        username,
    } = broker.next("CONNECT").await?
    else {
        return check(false, "the first packet is CONNECT");
    };
    check(
        client_id == "bilibi-walk" && username == "bilibi",
        "the client ID is the host ID, with the saved user name and password",
    )?;
    // User name, password, Will retain, Will QoS 1, Will, clean session.
    check(
        flags == 0b1110_1110,
        "a clean session with a retained QoS 1 Will",
    )?;
    check(
        will_topic == "spBv1.0/STATE/bilibi-walk" && will["online"] == false,
        "the Will says the host is offline on its STATE topic",
    )?;
    let Seen::Subscribe(filter, qos) = broker.next("SUBSCRIBE").await? else {
        return check(false, "the host subscribes before it says it is online");
    };
    check(
        filter == "spBv1.0/#" && qos == 1,
        "it subscribes spBv1.0/# at QoS 1",
    )?;
    let Seen::Publish {
        topic,
        payload,
        qos,
        retained,
    } = broker.next("STATE").await?
    else {
        return check(false, "then publishes its state");
    };
    let state: Value = serde_json::from_slice(&payload).map_err(|_| Error::Internal)?;
    check(
        topic == "spBv1.0/STATE/bilibi-walk"
            && qos == 1
            && retained
            && state["online"] == true
            && state["timestamp"] == will["timestamp"],
        "online, retained at QoS 1, with the Will's timestamp",
    )?;
    until(db, "the broker reads as connected", CONNECTED).await?;

    println!("== Birth certificates");
    broker.publish("NBIRTH/Line1", Some(0), node_birth(7))?;
    broker.publish("DBIRTH/Line1/Press", Some(1), device_birth())?;
    until(db, "the edge node is online", &online("Line1", true)).await?;
    until(db, "its device is online", &online("Press", true)).await?;
    until(db, "a float metric", &value("Temperature", "21.5")).await?;
    until(
        db,
        "a negative Int32 is read as signed",
        &value("Count", "-5"),
    )
    .await?;
    until(
        db,
        "a template member is a value of its own",
        &value("Motor/RPM", "1450"),
    )
    .await?;
    holds(
        db,
        "the engineering unit is kept",
        "SELECT count(*)=1 FROM base_telemetry_metrics WHERE name='Temperature' AND unit='°C'",
    )
    .await?;
    holds(db, "control metrics are not stored", "SELECT count(*)=0 FROM base_telemetry_metrics WHERE name='bdSeq' OR name LIKE 'Node Control/%'").await?;

    println!("== Data by alias");
    broker.publish("DDATA/Line1/Press", Some(2), vec![count(false, 7)])?;
    broker.publish("NDATA/Line1", Some(3), vec![temperature(false, 22.25)])?;
    until(db, "the device value follows", &value("Count", "7")).await?;
    until(db, "the node value follows", &value("Temperature", "22.25")).await?;
    holds(db, "both values are in the history", "SELECT count(*)=2 FROM base_telemetry_readings r JOIN base_telemetry_metrics m ON m.id=r.metric_id WHERE m.name='Temperature'").await?;

    println!("== A missing message brings a rebirth request");
    broker.forget();
    broker.publish("NDATA/Line1", Some(5), vec![temperature(false, 23.0)])?;
    broker.rebirth("Line1").await?;
    broker.publish("NBIRTH/Line2", Some(0), node_birth(1))?;
    broker.publish("NDATA/Line2", Some(2), vec![temperature(false, 30.0)])?;
    broker.publish("NDATA/Line2", Some(1), vec![temperature(false, 31.0)])?;
    broker
        .quiet("Line2", "messages out of order within the wait ask nothing")
        .await?;
    broker.publish("NDATA/Line3", Some(4), vec![temperature(false, 1.0)])?;
    broker.rebirth("Line3").await?;
    holds(
        db,
        "data before a birth is not stored",
        "SELECT count(*)=0 FROM base_telemetry_machines WHERE node_id='Line3'",
    )
    .await?;

    println!("== A message holds a bounded number of metrics");
    broker.publish("NBIRTH/Crowd", Some(0), vec![Metric::default(); 50_001])?;
    let crowd = Metric {
        name: Some("Crowd".into()),
        datatype: Some(19),
        template_value: Some(Template {
            metrics: vec![Metric::default(); 50_000],
        }),
        ..Metric::default()
    };
    broker.publish("NBIRTH/Nested", Some(0), vec![crowd])?;
    broker.publish("NBIRTH/Full", Some(0), vec![Metric::default(); 50_000])?;
    until(db, "a message at the limit is read", &online("Full", true)).await?;
    holds(
        db,
        "larger ones are ignored, template members counted",
        "SELECT count(*)=0 FROM base_telemetry_machines WHERE node_id IN ('Crowd','Nested')",
    )
    .await?;

    println!("== Death certificates");
    broker.publish("NBIRTH/Line1", Some(0), node_birth(8))?;
    broker.publish("DBIRTH/Line1/Press", Some(1), device_birth())?;
    until(db, "the device is born again", &online("Press", true)).await?;
    broker.publish("NDEATH/Line1", None, vec![birth_sequence(7)])?;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    holds(
        db,
        "an old connection's Will is ignored",
        &online("Line1", true),
    )
    .await?;
    broker.publish("NDEATH/Line1", None, vec![birth_sequence(8)])?;
    until(db, "the node goes offline", &online("Line1", false)).await?;
    until(db, "with its devices", &online("Press", false)).await?;

    println!("== Reading it back, as a person and as an agent");
    {
        let client = db.get().await?;
        let (machines, total) = proof
            .telemetry
            .machines(
                &**client,
                &proof.operator,
                ListWindow {
                    search: "press",
                    sort: "machine",
                    descending: false,
                    limit: 25,
                    offset: 0,
                },
            )
            .await?;
        check(
            total == 1
                && machines[0].name() == "Press"
                && machines[0].status == MachineStatus::Offline,
            "the machine list finds the device and shows it offline",
        )?;
        let metrics = proof
            .telemetry
            .metrics(&**client, &proof.operator, machines[0].id)
            .await?;
        check(metrics.len() == 2, "with its two values")?;
        check(
            matches!(
                proof.telemetry.brokers(&**client, &other).await,
                Err(Error::Forbidden)
            ),
            "another tenant's manager without the permission is refused",
        )?;
        client.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,5,'base.telemetry.view'),(2,5,'base.telemetry.manage') ON CONFLICT DO NOTHING", &[]).await?;
        check(
            proof.telemetry.brokers(&**client, &other).await?.is_empty(),
            "and with it sees none of these brokers",
        )?;
        check(
            matches!(
                proof.telemetry.broker(&**client, &other, id).await,
                Err(Error::NotFound)
            ) && matches!(
                proof
                    .telemetry
                    .metrics(&**client, &other, machines[0].id)
                    .await,
                Err(Error::NotFound)
            ),
            "nor a broker or machine by its number",
        )?;
    }
    let listed = registry
        .read(
            db,
            &proof.operator,
            "base.telemetry.broker.list",
            &json!({}),
        )
        .await
        .map_err(|_| Error::Internal)?
        .to_string();
    check(
        listed.contains("Plant broker") && !listed.contains(PASSWORD),
        "base.telemetry.broker.list answers without the password",
    )?;
    let listed = registry
        .read(
            db,
            &proof.operator,
            "base.telemetry.machine.list",
            &json!({}),
        )
        .await
        .map_err(|_| Error::Internal)?
        .to_string();
    check(
        listed.contains("Line1") && listed.contains("Press"),
        "base.telemetry.machine.list answers the machines",
    )?;

    println!("== A wrong password, then a lost connection");
    draft.password = Some("not-the-password".into());
    proof.update(db, id, &draft).await?;
    until(
        db,
        "the listener reports sign_in_refused",
        &failed_with("sign_in_refused"),
    )
    .await?;
    draft.password = Some(PASSWORD.into());
    proof.update(db, id, &draft).await?;
    draft.password = None;
    until(db, "the corrected password connects", CONNECTED).await?;
    holds(db, "audit records that the password changed", "SELECT count(*)>0 FROM base_audit_mutations WHERE auditable_type='base/telemetry.broker' AND new_values::text LIKE '%password_changed%'").await?;

    println!("== A saved password stays with its address");
    for (what, change) in [
        (
            "another host asks for the password again",
            BrokerDraft {
                host: "127.0.0.2".into(),
                ..draft.clone()
            },
        ),
        (
            "so does another port",
            BrokerDraft {
                port: Some(1884),
                ..draft.clone()
            },
        ),
        (
            "and another TLS setting",
            BrokerDraft {
                tls: true,
                ..draft.clone()
            },
        ),
    ] {
        check(proof.save(db, id, &change).await? == ["password"], what)?;
    }
    holds(db, "none of them is saved", &format!("SELECT count(*)=1 FROM base_telemetry_brokers WHERE host='127.0.0.1' AND port={} AND NOT tls", broker.port)).await?;
    draft.name = "Plant broker 1".into();
    proof.update(db, id, &draft).await?;
    until(db, "a new name keeps the password and connects", CONNECTED).await?;
    for (what, field, change) in [
        (
            "a user name with a line break is refused",
            "username",
            BrokerDraft {
                username: "bilibi\r\nmore".into(),
                ..draft.clone()
            },
        ),
        (
            "so is such a password",
            "password",
            BrokerDraft {
                password: Some("secret\r\nmore".into()),
                ..draft.clone()
            },
        ),
    ] {
        check(proof.save(db, id, &change).await? == [field], what)?;
    }
    proof
        .update(
            db,
            id,
            &BrokerDraft {
                password: Some(String::new()),
                ..draft.clone()
            },
        )
        .await?;
    holds(
        db,
        "an empty password removes the saved one",
        "SELECT count(*)=1 FROM base_telemetry_brokers WHERE password_sealed IS NULL",
    )
    .await?;
    draft.password = Some(PASSWORD.into());
    proof.update(db, id, &draft).await?;
    draft.password = None;
    until(db, "and a new one connects", CONNECTED).await?;

    println!("== Before the subscription is confirmed, only so much is kept");
    *broker.early.lock().map_err(|_| Error::Internal)? = (0..3_000)
        .map(|node| message(&format!("NBIRTH/Early{node}"), Some(0), node_birth(1)))
        .collect::<Result<_>>()?;
    broker.forget();
    broker.command(Command::Drop)?;
    until(
        db,
        "the first messages are stored and the rest left",
        "SELECT count(*)=2000 FROM base_telemetry_machines WHERE node_id LIKE 'Early%'",
    )
    .await?;
    broker.publish("NDATA/Early2500", Some(1), vec![temperature(false, 1.0)])?;
    broker.rebirth("Early2500").await?;
    db.get().await?.execute("WITH old AS (INSERT INTO base_telemetry_readings(tenant_id,broker_id,metric_id,at,value,number) SELECT tenant_id,$1,id,now()-interval '40 days','1',1 FROM base_telemetry_metrics WHERE name='Temperature' LIMIT 1 RETURNING 1) UPDATE base_telemetry_brokers SET readings=readings+(SELECT count(*) FROM old) WHERE id=$1", &[&id]).await?;
    broker.forget();
    broker.command(Command::Drop)?;
    broker.rebirth("Line1").await?;
    check(
        true,
        "it reconnects by itself and asks known nodes for their births",
    )?;
    until(
        db,
        "history past the keep period is deleted",
        "SELECT count(*)=0 FROM base_telemetry_readings WHERE at<now()-interval '31 days'",
    )
    .await?;

    println!("== A broker keeps only so many machines and values");
    let (machines, values): (i64, i64) = {
        let row = db.get().await?.query_one("SELECT (SELECT count(*) FROM base_telemetry_machines),(SELECT count(*) FROM base_telemetry_metrics)", &[]).await?;
        (row.get(0), row.get(1))
    };
    holds(
        db,
        "readings are counted as they arrive and age out",
        COUNTED,
    )
    .await?;
    proof
        .limit(
            db,
            &mut broker,
            "telemetry.broker_machines_max",
            machines + 1,
        )
        .await?;
    broker.publish("NBIRTH/New1", Some(0), node_birth(1))?;
    broker.publish("NBIRTH/New2", Some(0), node_birth(1))?;
    until(db, "one more machine fits", &online("New1", true)).await?;
    proof.limited(db, id, "machine_limit").await?;
    holds(
        db,
        "the next one is left out",
        "SELECT count(*)=0 FROM base_telemetry_machines WHERE node_id='New2'",
    )
    .await?;
    proof
        .limit(db, &mut broker, "telemetry.broker_machines_max", 10_000)
        .await?;
    // `New1` brought one value of its own, so one more value fits.
    let kept = values + 2;
    proof
        .limit(db, &mut broker, "telemetry.broker_values_max", kept)
        .await?;
    broker.publish(
        "NBIRTH/New3",
        Some(0),
        vec![named("First", 1, 9), named("Second", 2, 9)],
    )?;
    until(
        db,
        "a machine past the value limit is still online",
        &online("New3", true),
    )
    .await?;
    proof.limited(db, id, "value_limit").await?;
    holds(
        db,
        "only the values that fit are kept",
        &format!("SELECT count(*)={kept} FROM base_telemetry_metrics"),
    )
    .await?;
    broker.forget();
    broker.publish(
        "NDATA/New3",
        Some(1),
        vec![Metric {
            alias: Some(2),
            float_value: Some(1.0),
            ..Metric::default()
        }],
    )?;
    broker
        .quiet("New3", "a value left out asks for no rebirth")
        .await?;
    proof
        .limit(db, &mut broker, "telemetry.broker_values_max", 100_000)
        .await?;

    println!("== A tenant keeps only so much history");
    proof
        .limit(db, &mut broker, "telemetry.history_readings_max", 5)
        .await?;
    // A switched-off broker of the same tenant that already holds readings.
    let quiet = proof
        .create(
            db,
            &BrokerDraft {
                name: "Quiet broker".into(),
                enabled: false,
                ..draft.clone()
            },
        )
        .await?;
    db.get().await?.execute("WITH old AS (INSERT INTO base_telemetry_readings(tenant_id,broker_id,metric_id,at,value,number) SELECT 1,$1,-1,now()-n*interval '1 second','1',1 FROM generate_series(1,4) n RETURNING 1) UPDATE base_telemetry_brokers SET readings=(SELECT count(*) FROM old) WHERE id=$1", &[&quiet]).await?;
    broker.publish("NBIRTH/Line1", Some(0), node_birth(9))?;
    for (seq, value) in (1u8..).zip([10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 17.0]) {
        broker.publish(
            "NDATA/Line1",
            Some(seq.into()),
            vec![temperature(false, value)],
        )?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    until(db, "the newest readings are kept", "SELECT count(*) BETWEEN 1 AND 5 AND count(*) FILTER (WHERE value='17')=1 FROM base_telemetry_readings").await?;
    holds(db, "and the count follows", COUNTED).await?;
    holds(
        db,
        "a quiet broker gives way too, down to its share",
        &format!(
            "SELECT count(*) BETWEEN 2 AND 3 FROM base_telemetry_readings WHERE broker_id={quiet}"
        ),
    )
    .await?;
    db.get()
        .await?
        .batch_execute(&format!("DELETE FROM base_telemetry_readings WHERE broker_id={quiet}; DELETE FROM base_telemetry_brokers WHERE id={quiet}"))
        .await?;
    proof.limited(db, id, "history_limit").await?;
    proof
        .limit(
            db,
            &mut broker,
            "telemetry.history_readings_max",
            100_000_000,
        )
        .await?;

    println!("== A tenant keeps only so many brokers");
    proof.set(db, "telemetry.brokers_max", json!(1)).await?;
    let second = BrokerDraft {
        name: "Second broker".into(),
        enabled: false,
        ..draft.clone()
    };
    check(
        matches!(proof.create(db, &second).await, Err(Error::Invalid)),
        "another broker past the limit is refused",
    )?;
    proof.set(db, "telemetry.brokers_max", json!(10)).await?;

    println!("== A tightened connector policy ends the connection");
    proof
        .set(db, "integration.connector_allowed_destinations", json!([]))
        .await?;
    until(
        db,
        "within a heartbeat the listener reports destination_refused",
        &failed_with("destination_refused"),
    )
    .await?;
    proof
        .set(
            db,
            "integration.connector_allowed_destinations",
            json!(["127.0.0.1"]),
        )
        .await?;
    until(db, "and connects again when allowed", CONNECTED).await?;

    println!("== Switched off");
    broker.forget();
    draft.enabled = false;
    proof.update(db, id, &draft).await?;
    loop {
        match broker.next("the offline state").await? {
            Seen::Publish {
                topic,
                payload,
                retained,
                ..
            } if topic == "spBv1.0/STATE/bilibi-walk" => {
                let state: Value = serde_json::from_slice(&payload).map_err(|_| Error::Internal)?;
                check(
                    retained && state["online"] == false,
                    "the host says it is offline",
                )?;
                break;
            }
            _ => {}
        }
    }
    check(
        matches!(broker.next("DISCONNECT").await?, Seen::Disconnect),
        "and disconnects",
    )?;
    {
        let client = db.get().await?;
        let shown = proof
            .telemetry
            .broker(&**client, &proof.operator, id)
            .await?;
        check(shown.status == BrokerStatus::Off, "the broker reads as off")?;
    }

    println!("== Deleted");
    draft.enabled = true;
    proof.update(db, id, &draft).await?;
    until(db, "switched on again it connects", CONNECTED).await?;
    {
        let version = {
            let client = db.get().await?;
            proof
                .telemetry
                .broker(&**client, &proof.operator, id)
                .await?
                .version
        };
        let client = db.get_mut().await?;
        let operator = proof
            .operator
            .clone()
            .presenting_deletion_phrase(&bilibi_tenancy::deletion_phrase(&draft.name));
        let mut tx = proof
            .boundary
            .begin(client, operator.mutation_context("telemetry.walkthrough"))
            .await?;
        proof
            .telemetry
            .remove(&mut tx, &operator, id, version)
            .await?;
        tx.commit().await?;
        let client = db.get().await?;
        check(
            proof
                .telemetry
                .brokers(&**client, &proof.operator)
                .await?
                .is_empty(),
            "it leaves the list at once",
        )?;
    }
    until(db, "its machines, values and history are deleted", "SELECT (SELECT count(*)=0 FROM base_telemetry_brokers) AND (SELECT count(*)=0 FROM base_telemetry_machines) AND (SELECT count(*)=0 FROM base_telemetry_metrics) AND (SELECT count(*)=0 FROM base_telemetry_readings)").await?;
    until(
        db,
        "and nothing listens for it",
        "SELECT count(*)=0 FROM base_resident_readings WHERE kept",
    )
    .await?;

    let _ = halt.send(true);
    readers.await.map_err(|_| Error::Internal)??;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_TELEMETRY_DEMO").as_deref() != Ok("yes") {
        eprintln!(
            "Set BILIBI_DISPOSABLE_TELEMETRY_DEMO=yes, BILIBI_SETTINGS_KEY and DATABASE_URL to an empty disposable database."
        );
        return Err(Error::Invalid);
    }
    let pool =
        bilibi_database_pool::pool(&std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?)?;
    let mut unit = pool.open();
    walk(&pool, &mut unit).await?;
    println!("telemetry walkthrough passed");
    Ok(())
}
