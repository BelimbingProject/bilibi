//! What a Sparkplug Host Application keeps for one MQTT session: which edge
//! nodes and devices have sent their birth certificates, what their aliases
//! mean, the next sequence number and when to ask for a rebirth. No I/O: each
//! message becomes the effects to store or publish.
use crate::{
    limits::{Full, Limits},
    sparkplug::{self, Kind, Payload, Stored, Topic},
};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant, SystemTime},
};

/// A node is asked for its births at most this often.
const ASK_EVERY: Duration = Duration::from_secs(30);
/// Rows are held to the broker's limits when they are stored. This many times
/// as much is remembered, so new names that arrive first never crowd out ones
/// already kept.
const HEADROOM: usize = 2;

/// One edge node (`device` empty) or one device under it.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Machine {
    pub group: String,
    pub node: String,
    pub device: String,
}

#[derive(Debug)]
pub(crate) struct Sample {
    pub name: String,
    pub datatype: u32,
    pub unit: Option<String>,
    /// Absent when the data type is not stored.
    pub value: Option<Stored>,
    pub at: SystemTime,
    /// Buffered at the edge while it was offline: history, not the latest.
    pub historical: bool,
    /// The edge asks for it not to be kept.
    pub transient: bool,
}

#[derive(Debug)]
pub(crate) enum Effect {
    /// A birth certificate: the machine is online with these metrics.
    Birth {
        machine: Machine,
        samples: Vec<Sample>,
    },
    Data {
        machine: Machine,
        samples: Vec<Sample>,
    },
    /// The edge node with its devices (`device` empty), or one device, went
    /// offline.
    Death { machine: Machine },
    /// Ask the edge node for its births again.
    Rebirth { group: String, node: String },
}

#[derive(Default)]
struct Node {
    born: bool,
    birth_sequence: Option<u64>,
    next: u8,
    /// Sequence numbers skipped over, and when to give up waiting for them.
    missing: HashSet<u8>,
    give_up: Option<Instant>,
    /// Alias to device, name and data type; unique across the edge node.
    aliases: HashMap<u64, (String, String, Option<u32>)>,
    /// The aliases each device holds, so forgetting one costs only its own.
    named: HashMap<String, HashSet<u64>>,
    /// Data type of every value named in a birth, by device and then name.
    types: HashMap<String, HashMap<String, u32>>,
    /// How many names `types` holds.
    values: usize,
    devices: HashSet<String>,
    asked: Option<Instant>,
    /// Some of its values did not fit, so asking again would not help.
    cut: bool,
}

/// What nodes hold, counted against the broker's limits.
#[derive(Clone, Copy, Default)]
struct Held {
    devices: usize,
    values: usize,
    aliases: usize,
}

pub(crate) struct Session {
    nodes: HashMap<(String, String), Node>,
    held: Held,
    limits: Limits,
    /// What has been left out on this connection.
    pub full: Full,
    reorder: Duration,
}

fn birth_sequence(payload: &Payload) -> Option<u64> {
    let metric = payload
        .metrics
        .iter()
        .find(|metric| metric.name.as_deref() == Some("bdSeq"))?;
    match metric.value {
        Some(sparkplug::Value::Long(value)) => Some(value),
        Some(sparkplug::Value::Int(value)) => Some(u64::from(value)),
        _ => None,
    }
}
/// The protocol's own metrics: kept for their aliases, never stored.
fn control(name: &str) -> bool {
    name == "bdSeq" || name.starts_with("Node Control/") || name.starts_with("Device Control/")
}

fn ask(node: &mut Node, group: &str, name: &str, now: Instant, out: &mut Vec<Effect>) {
    if node.asked.is_none_or(|at| now >= at + ASK_EVERY) {
        node.asked = Some(now);
        out.push(Effect::Rebirth {
            group: group.to_owned(),
            node: name.to_owned(),
        });
    }
}

impl Node {
    fn held(&self) -> Held {
        Held {
            devices: self.devices.len(),
            values: self.values,
            aliases: self.aliases.len(),
        }
    }

    fn sequence(&mut self, seq: Option<u64>, reorder: Duration, now: Instant) {
        let Some(seq) = seq.map(|seq| seq as u8) else {
            return;
        };
        if seq == self.next {
            self.next = self.next.wrapping_add(1);
        } else if !self.missing.remove(&seq) {
            let ahead = seq.wrapping_sub(self.next);
            // More than half the circle ahead is a late copy of an old one.
            if ahead < 128 {
                self.missing
                    .extend((0..ahead).map(|step| self.next.wrapping_add(step)));
                self.next = seq.wrapping_add(1);
                self.give_up.get_or_insert(now + reorder);
            }
        }
        if self.missing.is_empty() {
            self.give_up = None;
        }
    }

    fn forget(&mut self, device: &str) {
        if let Some(types) = self.types.remove(device) {
            self.values -= types.len();
        }
        for alias in self.named.remove(device).unwrap_or_default() {
            self.aliases.remove(&alias);
        }
    }

    fn alias(&mut self, alias: u64, device: &str, name: &str, datatype: Option<u32>) {
        let held = (device.to_owned(), name.to_owned(), datatype);
        if let Some((before, ..)) = self.aliases.insert(alias, held) {
            if before != device {
                if let Some(aliases) = self.named.get_mut(&before) {
                    aliases.remove(&alias);
                }
            }
        }
        self.named
            .entry(device.to_owned())
            .or_default()
            .insert(alias);
    }

    /// A birth certificate's metrics, remembering their aliases and types, as
    /// far as `room` for this edge node allows.
    fn declare(
        &mut self,
        device: &str,
        payload: &Payload,
        received: SystemTime,
        room: Held,
    ) -> Vec<Sample> {
        let mut samples = Vec::new();
        for metric in &payload.metrics {
            let Some(name) = metric
                .name
                .as_deref()
                .filter(|name| !name.is_empty() && name.chars().count() <= sparkplug::NAME_MAX)
            else {
                continue;
            };
            if let Some(alias) = metric.alias {
                if self.aliases.len() < room.aliases || self.aliases.contains_key(&alias) {
                    self.alias(alias, device, name, metric.datatype);
                } else {
                    self.cut = true;
                }
            }
            if control(name) {
                continue;
            }
            let mut leaves = Vec::new();
            sparkplug::leaves(name, metric.datatype, metric, &mut leaves);
            for leaf in leaves {
                let types = self.types.entry(device.to_owned()).or_default();
                if self.values >= room.values && !types.contains_key(&leaf.name) {
                    self.cut = true;
                    continue;
                }
                let datatype = leaf.datatype.unwrap_or_default();
                if types.insert(leaf.name.clone(), datatype).is_none() {
                    self.values += 1;
                }
                samples.push(Sample {
                    value: sparkplug::stored(datatype, leaf.metric),
                    unit: sparkplug::unit(leaf.metric),
                    at: sparkplug::instant(leaf.metric.timestamp.or(payload.timestamp), received),
                    historical: leaf.metric.is_historical == Some(true),
                    transient: leaf.metric.is_transient == Some(true),
                    name: leaf.name,
                    datatype,
                });
            }
        }
        samples
    }

    /// A data message's metrics, and whether all of them were in the births.
    fn read(&self, device: &str, payload: &Payload, received: SystemTime) -> (Vec<Sample>, bool) {
        let mut samples = Vec::new();
        let mut known = true;
        for metric in &payload.metrics {
            let named = metric.name.as_deref().filter(|name| !name.is_empty());
            let (name, datatype) = match (named, metric.alias) {
                (Some(name), _) => (name, metric.datatype),
                (None, Some(alias)) => match self.aliases.get(&alias) {
                    Some((owner, name, datatype)) if owner == device => {
                        (name.as_str(), metric.datatype.or(*datatype))
                    }
                    _ => {
                        known = false;
                        continue;
                    }
                },
                (None, None) => continue,
            };
            if control(name) {
                continue;
            }
            let mut leaves = Vec::new();
            sparkplug::leaves(name, datatype, metric, &mut leaves);
            for leaf in leaves {
                let born = self
                    .types
                    .get(device)
                    .and_then(|types| types.get(&leaf.name));
                let Some(born) = born else {
                    known = false;
                    continue;
                };
                let datatype = leaf.datatype.unwrap_or(*born);
                let Some(value) = sparkplug::stored(datatype, leaf.metric) else {
                    continue;
                };
                samples.push(Sample {
                    value: Some(value),
                    unit: None,
                    at: sparkplug::instant(
                        leaf.metric
                            .timestamp
                            .or(metric.timestamp)
                            .or(payload.timestamp),
                        received,
                    ),
                    historical: leaf.metric.is_historical.or(metric.is_historical) == Some(true),
                    transient: leaf.metric.is_transient.or(metric.is_transient) == Some(true),
                    name: leaf.name,
                    datatype,
                });
            }
        }
        (samples, known)
    }
}

impl Node {
    /// One message of this edge node or one of its devices. `room` is what the
    /// broker's limits leave for this node.
    fn handle(
        &mut self,
        topic: &Topic<'_>,
        payload: &Payload,
        received: SystemTime,
        now: Instant,
        reorder: Duration,
        room: Held,
    ) -> (Vec<Effect>, Full) {
        let (mut out, mut full) = (Vec::new(), Full::default());
        let machine = Machine {
            group: topic.group.to_owned(),
            node: topic.node.to_owned(),
            device: topic.device.to_owned(),
        };
        let known_device = self.devices.contains(topic.device);
        match topic.kind {
            Kind::NodeBirth => {
                *self = Node {
                    born: true,
                    birth_sequence: birth_sequence(payload),
                    next: (payload.seq.unwrap_or_default() as u8).wrapping_add(1),
                    asked: self.asked,
                    ..Node::default()
                };
                let samples = self.declare("", payload, received, room);
                full.values = self.cut;
                out.push(Effect::Birth { machine, samples });
            }
            // A Will left over from an earlier connection of the node carries
            // that connection's number and is ignored.
            Kind::NodeDeath => {
                if self.born
                    && self.birth_sequence.is_some()
                    && birth_sequence(payload) != self.birth_sequence
                {
                    return (out, full);
                }
                *self = Node {
                    asked: self.asked,
                    ..Node::default()
                };
                out.push(Effect::Death { machine });
            }
            _ if !self.born => ask(self, topic.group, topic.node, now, &mut out),
            kind => {
                self.sequence(payload.seq, reorder, now);
                match kind {
                    Kind::DeviceBirth if known_device || self.devices.len() < room.devices => {
                        self.forget(topic.device);
                        self.devices.insert(topic.device.to_owned());
                        let samples = self.declare(topic.device, payload, received, room);
                        full.values = self.cut;
                        out.push(Effect::Birth { machine, samples });
                    }
                    Kind::DeviceBirth => full.machines = true,
                    Kind::DeviceDeath => {
                        self.devices.remove(topic.device);
                        self.forget(topic.device);
                        out.push(Effect::Death { machine });
                    }
                    Kind::DeviceData if !known_device => {
                        // A device there is no room for is not asked for.
                        if self.devices.len() < room.devices {
                            ask(self, topic.group, topic.node, now, &mut out);
                        } else {
                            full.machines = true;
                        }
                    }
                    _ => {
                        let (samples, known) = self.read(topic.device, payload, received);
                        if !samples.is_empty() {
                            out.push(Effect::Data { machine, samples });
                        }
                        if !known && !self.cut {
                            ask(self, topic.group, topic.node, now, &mut out);
                        }
                    }
                }
            }
        }
        (out, full)
    }
}

impl Session {
    pub(crate) fn new(reorder: Duration, limits: Limits) -> Self {
        Self {
            nodes: HashMap::new(),
            held: Held::default(),
            limits,
            full: Full::default(),
            reorder,
        }
    }

    pub(crate) fn handle(
        &mut self,
        topic: &Topic<'_>,
        payload: &Payload,
        received: SystemTime,
        now: Instant,
    ) -> Vec<Effect> {
        let key = (topic.group.to_owned(), topic.node.to_owned());
        let machines = self.limits.machines.saturating_mul(HEADROOM);
        let values = self.limits.values.saturating_mul(HEADROOM);
        // Edge nodes and devices are machines alike.
        if !self.nodes.contains_key(&key) && self.nodes.len() + self.held.devices >= machines {
            self.full.machines = true;
            return Vec::new();
        }
        self.nodes.entry(key.clone()).or_default();
        let nodes = self.nodes.len();
        let Some(node) = self.nodes.get_mut(&key) else {
            return Vec::new();
        };
        let own = node.held();
        let others = Held {
            devices: self.held.devices - own.devices,
            values: self.held.values - own.values,
            aliases: self.held.aliases - own.aliases,
        };
        let room = Held {
            devices: machines.saturating_sub(nodes + others.devices),
            values: values.saturating_sub(others.values),
            // Aliases also name templates and the protocol's own metrics.
            aliases: values.saturating_mul(2).saturating_sub(others.aliases),
        };
        let (out, full) = node.handle(topic, payload, received, now, self.reorder, room);
        let own = node.held();
        self.held = Held {
            devices: others.devices + own.devices,
            values: others.values + own.values,
            aliases: others.aliases + own.aliases,
        };
        self.full.machines |= full.machines;
        self.full.values |= full.values;
        out
    }

    /// Rebirth requests for gaps the reorder timeout did not fill.
    pub(crate) fn expire(&mut self, now: Instant) -> Vec<Effect> {
        let mut out = Vec::new();
        for ((group, name), node) in &mut self.nodes {
            if node.give_up.is_some_and(|at| now >= at) {
                node.give_up = None;
                node.missing.clear();
                ask(node, group, name, now, &mut out);
            }
        }
        out
    }
}
