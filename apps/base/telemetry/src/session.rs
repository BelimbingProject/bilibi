//! What a Sparkplug Host Application keeps for one MQTT session: which edge
//! nodes and devices have sent their birth certificates, what their aliases
//! mean, the next sequence number and when to ask for a rebirth. No I/O: each
//! message becomes the effects to store or publish.
use crate::sparkplug::{self, Kind, Payload, Stored, Topic};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant, SystemTime},
};

/// Bounds on what one publisher can make the listener remember.
const NODES_MAX: usize = 5_000;
const METRICS_MAX: usize = 20_000;
const DEVICES_MAX: usize = 1_000;
/// A node is asked for its births at most this often.
const ASK_EVERY: Duration = Duration::from_secs(30);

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
    /// Data type of every value named in a birth, by device and name.
    types: HashMap<(String, String), u32>,
    devices: HashSet<String>,
    asked: Option<Instant>,
}

pub(crate) struct Session {
    nodes: HashMap<(String, String), Node>,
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
        self.aliases.retain(|_, (owner, ..)| owner != device);
        self.types.retain(|(owner, _), _| owner != device);
    }

    /// A birth certificate's metrics, remembering their aliases and types.
    fn declare(&mut self, device: &str, payload: &Payload, received: SystemTime) -> Vec<Sample> {
        let mut samples = Vec::new();
        for metric in &payload.metrics {
            let Some(name) = metric
                .name
                .as_deref()
                .filter(|name| !name.is_empty() && name.chars().count() <= sparkplug::NAME_MAX)
            else {
                continue;
            };
            if let Some(alias) = metric.alias.filter(|_| self.aliases.len() < METRICS_MAX) {
                self.aliases
                    .insert(alias, (device.into(), name.into(), metric.datatype));
            }
            if control(name) {
                continue;
            }
            let mut leaves = Vec::new();
            sparkplug::leaves(name, metric.datatype, metric, &mut leaves);
            for leaf in leaves {
                // A repeated name adds no type, so the samples are bounded too.
                if self.types.len() >= METRICS_MAX || samples.len() >= METRICS_MAX {
                    break;
                }
                let datatype = leaf.datatype.unwrap_or_default();
                self.types
                    .insert((device.into(), leaf.name.clone()), datatype);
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
                let Some(born) = self.types.get(&(device.to_owned(), leaf.name.clone())) else {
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

impl Session {
    pub(crate) fn new(reorder: Duration) -> Self {
        Self {
            nodes: HashMap::new(),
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
        let mut out = Vec::new();
        let key = (topic.group.to_owned(), topic.node.to_owned());
        if self.nodes.len() >= NODES_MAX && !self.nodes.contains_key(&key) {
            return out;
        }
        let node = self.nodes.entry(key).or_default();
        let machine = Machine {
            group: topic.group.to_owned(),
            node: topic.node.to_owned(),
            device: topic.device.to_owned(),
        };
        match topic.kind {
            Kind::NodeBirth => {
                *node = Node {
                    born: true,
                    birth_sequence: birth_sequence(payload),
                    next: (payload.seq.unwrap_or_default() as u8).wrapping_add(1),
                    asked: node.asked,
                    ..Node::default()
                };
                let samples = node.declare("", payload, received);
                out.push(Effect::Birth { machine, samples });
            }
            // A Will left over from an earlier connection of the node carries
            // that connection's number and is ignored.
            Kind::NodeDeath => {
                if node.born
                    && node.birth_sequence.is_some()
                    && birth_sequence(payload) != node.birth_sequence
                {
                    return out;
                }
                *node = Node {
                    asked: node.asked,
                    ..Node::default()
                };
                out.push(Effect::Death { machine });
            }
            _ if !node.born => ask(node, topic.group, topic.node, now, &mut out),
            kind => {
                node.sequence(payload.seq, self.reorder, now);
                match kind {
                    Kind::DeviceBirth
                        if node.devices.len() < DEVICES_MAX
                            || node.devices.contains(topic.device) =>
                    {
                        node.forget(topic.device);
                        node.devices.insert(topic.device.to_owned());
                        let samples = node.declare(topic.device, payload, received);
                        out.push(Effect::Birth { machine, samples });
                    }
                    Kind::DeviceBirth => {}
                    Kind::DeviceDeath => {
                        node.devices.remove(topic.device);
                        node.forget(topic.device);
                        out.push(Effect::Death { machine });
                    }
                    _ if kind == Kind::DeviceData && !node.devices.contains(topic.device) => {
                        ask(node, topic.group, topic.node, now, &mut out);
                    }
                    _ => {
                        let (samples, known) = node.read(topic.device, payload, received);
                        if !samples.is_empty() {
                            out.push(Effect::Data { machine, samples });
                        }
                        if !known {
                            ask(node, topic.group, topic.node, now, &mut out);
                        }
                    }
                }
            }
        }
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
