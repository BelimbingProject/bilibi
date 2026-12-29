//! The resident reader: one per broker. It connects as a Sparkplug Host
//! Application, publishes its state, stores what arrives and asks edge nodes
//! for their birth certificates when it needs them.
use crate::{
    limits::{self, Limits},
    mqtt::{Connect, Connection, Packet, Stream},
    session::{Effect, Session},
    sparkplug,
    store::{self, Cache, Fence, Kept},
    Telemetry, READER,
};
use bilibi_database::Db;
use bilibi_integration::ConnectorPolicy;
use bilibi_residents::{Ended, ReadFuture, Reading, Resident};
use bilibi_settings::Settings;
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::net::TcpStream;
use tokio_rustls::{rustls, TlsConnector};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
const KEEP_ALIVE: Duration = Duration::from_secs(30);
/// How often what arrived is stored.
const FLUSH_EVERY: Duration = Duration::from_millis(500);
/// Stored at once when this much is waiting. Until the subscription is
/// confirmed nothing can be stored, so later messages are left unread.
const FLUSH_AT: usize = 2_000;
/// A host state message is one short JSON object.
const STATE_MAX: usize = 1_024;
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);
const PRUNE_EVERY: Duration = Duration::from_secs(3_600);

/// Why a connection ended: a code the Brokers list explains.
type Code = &'static str;
const STORE: Code = "storage_unavailable";
const LOST: Code = "connection_lost";

pub(crate) struct Listener(pub Arc<Telemetry>);

impl Resident for Listener {
    fn read<'a>(&'a self, db: &'a mut Db, reading: &'a Reading) -> ReadFuture<'a> {
        Box::pin(async move {
            match self.run(db, reading).await {
                Ok(()) => Ended::Closed,
                Err(code) => Ended::Failed(code),
            }
        })
    }
}

struct Broker {
    host: String,
    port: u16,
    tls: bool,
    username: String,
    password: String,
    host_id: String,
    history_days: i32,
}

/// What one connection has not stored yet.
struct Inbox {
    session: Session,
    cache: Cache,
    kept: Kept,
    waiting: Vec<Effect>,
    size: usize,
}

struct Host {
    connection: Connection,
    state_topic: String,
    /// The CONNECT time, repeated in every state message of the connection.
    since: u64,
    /// The address connected to, checked again while the connection lasts.
    peer: SocketAddr,
}
impl Host {
    async fn state(&mut self, online: bool) -> std::io::Result<()> {
        let payload = serde_json::json!({"online": online, "timestamp": self.since}).to_string();
        self.connection
            .publish(&self.state_topic, payload.as_bytes(), true)
            .await
    }

    /// Takes one message: acknowledges it, and queues what it says. Rebirth
    /// requests go out at once.
    async fn take(&mut self, inbox: &mut Inbox, packet: Packet) -> std::io::Result<()> {
        let Packet::Publish {
            topic,
            payload,
            ack,
        } = packet
        else {
            return Ok(());
        };
        if let Some(id) = ack {
            self.connection.acknowledge(id).await?;
        }
        // Another copy of this host, or its own late Will, said offline.
        if topic == self.state_topic {
            let offline = payload.len() <= STATE_MAX
                && serde_json::from_slice::<serde_json::Value>(&payload)
                    .is_ok_and(|state| state["online"] == false);
            return if offline {
                self.state(true).await
            } else {
                Ok(())
            };
        }
        // The session never sees a message left unread here, so the node's
        // next one asks for its birth certificates.
        if inbox.size >= FLUSH_AT {
            return Ok(());
        }
        let Some(topic) = sparkplug::topic(&topic) else {
            return Ok(());
        };
        let Some(message) = sparkplug::decode(&payload) else {
            return Ok(());
        };
        let effects = inbox
            .session
            .handle(&topic, &message, SystemTime::now(), Instant::now());
        drop((message, payload));
        self.queue(inbox, effects).await
    }

    async fn queue(&mut self, inbox: &mut Inbox, effects: Vec<Effect>) -> std::io::Result<()> {
        for effect in effects {
            match &effect {
                Effect::Rebirth { group, node } => self.rebirth(group, node).await?,
                Effect::Birth { samples, .. } | Effect::Data { samples, .. } => {
                    inbox.size += samples.len().max(1);
                    inbox.waiting.push(effect);
                }
                Effect::Death { .. } => {
                    inbox.size += 1;
                    inbox.waiting.push(effect);
                }
            }
        }
        Ok(())
    }

    async fn rebirth(&mut self, group: &str, node: &str) -> std::io::Result<()> {
        let (topic, payload) = sparkplug::rebirth(group, node, SystemTime::now());
        self.connection.publish(&topic, &payload, false).await
    }

    /// An intentional disconnect: the offline state goes out first, since the
    /// server then drops the Will.
    async fn leave(mut self) {
        if self.state(false).await.is_ok() {
            let _ = self.connection.disconnect().await;
        }
    }
}

fn roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // A plant broker often has a private authority installed on this server.
    for certificate in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(certificate);
    }
    roots
}

async fn secure(tcp: TcpStream, host: &str) -> Result<Box<dyn Stream>, Code> {
    const FAILED: Code = "tls_failed";
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| FAILED)?
    .with_root_certificates(roots())
    .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned(),
    )
    .map_err(|_| FAILED)?;
    let stream = tokio::time::timeout(
        CONNECT_TIMEOUT,
        TlsConnector::from(Arc::new(config)).connect(name, tcp),
    )
    .await
    .map_err(|_| FAILED)?
    .map_err(|_| FAILED)?;
    Ok(Box::new(stream))
}

/// Connects only to an address the installation's connector policy admits.
async fn open(
    policy: ConnectorPolicy,
    broker: &Broker,
) -> Result<(Box<dyn Stream>, SocketAddr), Code> {
    let (host, port) = (broker.host.clone(), broker.port);
    let tcp = tokio::task::spawn_blocking(move || {
        let destination = policy
            .resolve(&host, port)
            .map_err(|_| bilibi_integration::DESTINATION_REFUSED)?;
        let tcp = destination
            .connect(CONNECT_TIMEOUT)
            .map_err(|_| "unreachable")?;
        tcp.set_nonblocking(true).map_err(|_| "unreachable")?;
        Ok::<_, Code>(tcp)
    })
    .await
    .map_err(|_| "unreachable")??;
    let tcp = TcpStream::from_std(tcp).map_err(|_| "unreachable")?;
    let peer = tcp.peer_addr().map_err(|_| "unreachable")?;
    let stream = if broker.tls {
        secure(tcp, &broker.host).await?
    } else {
        Box::new(tcp) as Box<dyn Stream>
    };
    Ok((stream, peer))
}

/// Connects, subscribes the namespace and publishes the host online, in the
/// order Sparkplug sets for a host.
async fn establish(
    policy: ConnectorPolicy,
    broker: &Broker,
    reorder: Duration,
    limits: Limits,
) -> Result<(Host, Inbox), Code> {
    let (stream, peer) = open(policy, broker).await?;
    let mut connection = Connection::new(stream);
    let state_topic = format!("{}/STATE/{}", sparkplug::NAMESPACE, broker.host_id);
    let since = sparkplug::millis(SystemTime::now());
    let will = serde_json::json!({"online": false, "timestamp": since}).to_string();
    connection
        .connect(&Connect {
            client_id: &broker.host_id,
            username: &broker.username,
            password: &broker.password,
            will_topic: &state_topic,
            will: will.as_bytes(),
            keep_alive: KEEP_ALIVE.as_secs() as u16,
        })
        .await
        .map_err(|_| LOST)?;
    let answer = async {
        match connection.read().await {
            Ok(Packet::ConnAck(0)) => Ok(()),
            Ok(Packet::ConnAck(4 | 5)) => Err("sign_in_refused"),
            Ok(Packet::ConnAck(_)) => Err("connection_refused"),
            _ => Err("not_a_broker"),
        }
    };
    tokio::time::timeout(ANSWER_TIMEOUT, answer)
        .await
        .map_err(|_| "not_a_broker")??;
    connection
        .subscribe(&format!("{}/#", sparkplug::NAMESPACE))
        .await
        .map_err(|_| LOST)?;
    let mut host = Host {
        connection,
        state_topic,
        since,
        peer,
    };
    let mut inbox = Inbox {
        session: Session::new(reorder, limits),
        cache: Cache::default(),
        kept: Kept::new(limits),
        waiting: Vec::new(),
        size: 0,
    };
    // Retained messages may arrive before the acknowledgement.
    let subscribed = async {
        loop {
            match host.connection.read().await.map_err(|_| LOST)? {
                Packet::SubAck(granted) if granted.first().is_some_and(|qos| *qos < 2) => {
                    return Ok(())
                }
                Packet::SubAck(_) => return Err("subscription_refused"),
                packet => host.take(&mut inbox, packet).await.map_err(|_| LOST)?,
            }
        }
    };
    tokio::time::timeout(ANSWER_TIMEOUT, subscribed)
        .await
        .map_err(|_| "subscription_refused")??;
    host.state(true).await.map_err(|_| LOST)?;
    Ok((host, inbox))
}

async fn flush(
    telemetry: &Telemetry,
    db: &mut Db,
    fence: Fence,
    inbox: &mut Inbox,
) -> Result<bool, Code> {
    if inbox.waiting.is_empty() {
        return Ok(true);
    }
    let stored = async {
        let client = db.get_mut().await?;
        let added = store::apply(
            client,
            fence,
            &mut inbox.cache,
            &mut inbox.kept,
            &inbox.waiting,
        )
        .await?;
        if let Some(added) = added.filter(|added| *added > 0) {
            let limit = inbox.kept.limits.history;
            inbox.kept.full.history = store::trim(client, fence.tenant, limit, added).await?;
        }
        Ok::<_, bilibi_database::Error>(added.is_some())
    }
    .await;
    db.release();
    inbox.waiting.clear();
    inbox.size = 0;
    // A failed batch drops the connection: the next one starts from new births,
    // so no id cached inside the rolled-back batch survives.
    let ok = stored.map_err(|_| STORE)?;
    if ok {
        telemetry.notify(fence.tenant);
    }
    Ok(ok)
}

/// Passes messages until the reading is cancelled or the settings change.
async fn pump(
    telemetry: &Telemetry,
    db: &mut Db,
    reading: &Reading,
    fence: Fence,
    settings: &Settings,
    broker: &Broker,
    host: &mut Host,
    inbox: &mut Inbox,
) -> Result<(), Code> {
    let mut tick = tokio::time::interval(FLUSH_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let start = Instant::now();
    let (mut heard, mut pinged, mut beat) = (start, start, start);
    let mut last_full: Option<&'static str> = None;
    let mut pruned: Option<Instant> = None;
    let mut pruning = false;
    loop {
        let packet = tokio::select! {
            _ = reading.cancelled() => return Ok(()),
            packet = host.connection.read() => Some(packet.map_err(|_| LOST)?),
            _ = tick.tick() => None,
        };
        let now = Instant::now();
        let due = packet.is_none();
        if let Some(packet) = packet {
            heard = now;
            host.take(inbox, packet).await.map_err(|_| LOST)?;
        }
        if due {
            let late = inbox.session.expire(now);
            host.queue(inbox, late).await.map_err(|_| LOST)?;
        }
        if (due || inbox.size >= FLUSH_AT) && !flush(telemetry, db, fence, inbox).await? {
            return Ok(());
        }
        // Ping on a clock, not on silence, so a busy stream still hears back.
        if now - pinged >= KEEP_ALIVE {
            pinged = now;
            host.connection.ping().await.map_err(|_| LOST)?;
        }
        if now - heard >= KEEP_ALIVE * 2 {
            return Err(LOST);
        }
        if now - beat >= HEARTBEAT_EVERY {
            beat = now;
            let full = inbox.kept.full.code(inbox.session.full);
            let alive = async {
                let client = db.get().await?;
                let policy = ConnectorPolicy::load(settings, &**client).await?;
                let limits = limits::load(settings, &**client).await?;
                let alive = store::heartbeat(client, fence, full).await?;
                Ok::<_, bilibi_database::Error>((alive, policy, limits))
            }
            .await;
            db.release();
            let (alive, policy, limits) = alive.map_err(|_| STORE)?;
            if full != last_full {
                last_full = full;
                telemetry.notify(fence.tenant);
            }
            // Changed limits start over, so every node declares again.
            if !alive || limits != inbox.kept.limits {
                return Ok(());
            }
            // An operator who tightens the policy ends the connection.
            if !policy.admits(&broker.host, host.peer) {
                return Err(bilibi_integration::DESTINATION_REFUSED);
            }
        }
        if due && (pruning || pruned.is_none_or(|at| now - at >= PRUNE_EVERY)) {
            let more =
                async { store::prune(db.get_mut().await?, fence, broker.history_days).await }.await;
            db.release();
            pruning = more.map_err(|_| STORE)?;
            pruned = Some(now);
        }
    }
}

impl Listener {
    /// The broker's settings, or nothing to read: a removed broker is purged
    /// and its key released, a switched-off one just ends.
    async fn broker(
        &self,
        db: &mut Db,
        reading: &Reading,
    ) -> Result<Option<(Fence, Broker)>, Code> {
        let tenant = reading.tenant();
        let id: i64 = reading.key().parse().map_err(|_| "invalid_key")?;
        let row = async {
            Ok::<_, bilibi_database::Error>(db.get().await?.query_opt("SELECT host,port,tls,username,password_sealed,host_id,history_days,enabled,version,removed_at IS NOT NULL FROM base_telemetry_brokers WHERE tenant_id=$1 AND id=$2", &[&tenant, &id]).await?)
        }
        .await
        .map_err(|_| STORE)?;
        let Some(row) = row else {
            self.forget(db, reading, id).await?;
            return Ok(None);
        };
        if row.get::<_, bool>(9) {
            loop {
                if reading.is_cancelled() {
                    return Ok(None);
                }
                let more = async { store::purge(db.get().await?, tenant, id).await }.await;
                db.release();
                if !more.map_err(|_| STORE)? {
                    break;
                }
            }
            self.forget(db, reading, id).await?;
            return Ok(None);
        }
        if !row.get::<_, bool>(7) {
            return Ok(None);
        }
        let password = match row.get::<_, Option<serde_json::Value>>(4) {
            Some(sealed) => self
                .0
                .open_password(tenant, id, &sealed)
                .ok_or("password_unreadable")?,
            None => String::new(),
        };
        let fence = Fence {
            tenant,
            broker: id,
            version: row.get(8),
        };
        Ok(Some((
            fence,
            Broker {
                host: row.get(0),
                port: u16::try_from(row.get::<_, i32>(1)).map_err(|_| "invalid_key")?,
                tls: row.get(2),
                username: row.get(3),
                password,
                host_id: row.get(5),
                history_days: row.get(6),
            },
        )))
    }

    /// Deletes a removed broker's rows and stops reading its key, in one
    /// audited transaction of this reading.
    async fn forget(&self, db: &mut Db, reading: &Reading, id: i64) -> Result<(), Code> {
        let done = async {
            let client = db.get_mut().await?;
            let mut tx = reading.begin(client, "telemetry.broker.forget").await?;
            self.0
                .residents
                .release(&mut tx, reading.scope(), READER, &id.to_string())
                .await?;
            tx.sql()
                .execute(
                    "DELETE FROM base_telemetry_brokers WHERE tenant_id=$1 AND id=$2 AND removed_at IS NOT NULL",
                    &[&reading.tenant(), &id],
                )
                .await?;
            tx.commit().await
        }
        .await;
        db.release();
        done.map_err(|_| STORE)
    }

    async fn run(&self, db: &mut Db, reading: &Reading) -> Result<(), Code> {
        let Some((fence, broker)) = self.broker(db, reading).await? else {
            return Ok(());
        };
        let (policy, reorder, limits) = async {
            let client = db.get().await?;
            let policy = ConnectorPolicy::load(&self.0.settings, &**client).await?;
            let reorder = self.0.reorder_timeout(&**client).await?;
            let limits = limits::load(&self.0.settings, &**client).await?;
            Ok::<_, bilibi_database::Error>((policy, reorder, limits))
        }
        .await
        .map_err(|_| STORE)?;
        db.release();
        let established = tokio::select! {
            _ = reading.cancelled() => return Ok(()),
            established = establish(policy, &broker, reorder, limits) => established,
        };
        let ended = match established {
            Ok((mut host, mut inbox)) => {
                let nodes =
                    async { store::connected(db.get().await?, fence, &mut inbox.kept).await }.await;
                db.release();
                let mut ended = nodes.map_err(|_| STORE);
                if let Ok(nodes) = &ended {
                    self.0.notify(fence.tenant);
                    // Quiet nodes send no data to be noticed by: ask them all.
                    for (group, node) in nodes {
                        if host.rebirth(group, node).await.is_err() {
                            ended = Err(LOST);
                            break;
                        }
                    }
                }
                let ended = match ended {
                    Ok(_) => {
                        let settings = &self.0.settings;
                        pump(
                            &self.0, db, reading, fence, settings, &broker, &mut host, &mut inbox,
                        )
                        .await
                    }
                    Err(code) => Err(code),
                };
                if ended.is_ok() {
                    let _ = flush(&self.0, db, fence, &mut inbox).await;
                    host.leave().await;
                }
                // A failed connection is dropped, so the server sends the Will.
                ended
            }
            Err(code) => Err(code),
        };
        let recorded =
            async { store::disconnected(db.get().await?, fence, ended.err()).await }.await;
        db.release();
        recorded.map_err(|_| STORE)?;
        self.0.notify(fence.tenant);
        ended
    }
}
