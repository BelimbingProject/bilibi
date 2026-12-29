//! Sparkplug B (Eclipse Sparkplug 3.0, ISO/IEC 20237:2023): the topic
//! namespace, the parts of `sparkplug_b.proto` a host reads, and how a metric
//! becomes a stored value. Fields this module leaves out are skipped by the
//! decoder.
use prost::encoding::{decode_key, decode_varint, skip_field, DecodeContext, WireType};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const NAMESPACE: &str = "spBv1.0";
/// The metric a host writes to ask an edge node for its birth certificates.
const REBIRTH: &str = "Node Control/Rebirth";
/// Longest stored metric name, identifier and text value, in characters.
pub(crate) const NAME_MAX: usize = 255;
const TEXT_MAX: usize = 1024;
/// How deep a template instance inside a template instance is read.
const DEPTH_MAX: usize = 4;
/// Most metrics one message may hold, template members included.
const MESSAGE_METRICS_MAX: usize = 50_000;
/// Most property names and values one message may hold.
const MESSAGE_PROPERTIES_MAX: usize = 200_000;
/// Deepest nesting of one message.
const MESSAGE_DEPTH_MAX: usize = 32;

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Payload {
    #[prost(uint64, optional, tag = "1")]
    pub timestamp: Option<u64>,
    #[prost(message, repeated, tag = "2")]
    pub metrics: Vec<Metric>,
    #[prost(uint64, optional, tag = "3")]
    pub seq: Option<u64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Metric {
    #[prost(string, optional, tag = "1")]
    pub name: Option<String>,
    #[prost(uint64, optional, tag = "2")]
    pub alias: Option<u64>,
    #[prost(uint64, optional, tag = "3")]
    pub timestamp: Option<u64>,
    #[prost(uint32, optional, tag = "4")]
    pub datatype: Option<u32>,
    #[prost(bool, optional, tag = "5")]
    pub is_historical: Option<bool>,
    #[prost(bool, optional, tag = "6")]
    pub is_transient: Option<bool>,
    #[prost(bool, optional, tag = "7")]
    pub is_null: Option<bool>,
    #[prost(message, optional, tag = "9")]
    pub properties: Option<PropertySet>,
    #[prost(oneof = "Value", tags = "10, 11, 12, 13, 14, 15, 18")]
    pub value: Option<Value>,
}

/// Data sets, bytes and files (tags 16 and 17) are not stored.
#[derive(Clone, PartialEq, prost::Oneof)]
pub(crate) enum Value {
    #[prost(uint32, tag = "10")]
    Int(u32),
    #[prost(uint64, tag = "11")]
    Long(u64),
    #[prost(float, tag = "12")]
    Float(f32),
    #[prost(double, tag = "13")]
    Double(f64),
    #[prost(bool, tag = "14")]
    Boolean(bool),
    #[prost(string, tag = "15")]
    Text(String),
    #[prost(message, tag = "18")]
    Template(Template),
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Template {
    #[prost(message, repeated, tag = "2")]
    pub metrics: Vec<Metric>,
    #[prost(bool, optional, tag = "5")]
    pub is_definition: Option<bool>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct PropertySet {
    #[prost(string, repeated, tag = "1")]
    pub keys: Vec<String>,
    #[prost(message, repeated, tag = "2")]
    pub values: Vec<PropertyValue>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct PropertyValue {
    #[prost(string, optional, tag = "8")]
    pub text: Option<String>,
}

/// The parts of a message that repeat.
#[derive(Clone, Copy)]
enum Part {
    Payload,
    Metric,
    Template,
    Properties,
}

/// Metrics and properties a message may still hold.
struct Room {
    metrics: usize,
    properties: usize,
}

fn count(mut body: &[u8], part: Part, depth: usize, room: &mut Room) -> Option<()> {
    while !body.is_empty() {
        let (tag, wire) = decode_key(&mut body).ok()?;
        let inner = match (part, tag) {
            (Part::Payload | Part::Template, 2) => {
                room.metrics = room.metrics.checked_sub(1)?;
                Some(Part::Metric)
            }
            (Part::Metric, 9) => Some(Part::Properties),
            (Part::Metric, 18) => Some(Part::Template),
            (Part::Properties, 1 | 2) => {
                room.properties = room.properties.checked_sub(1)?;
                None
            }
            _ => None,
        };
        match inner {
            Some(inner) if wire == WireType::LengthDelimited => {
                let length = usize::try_from(decode_varint(&mut body).ok()?).ok()?;
                let (nested, rest) = body.split_at_checked(length)?;
                body = rest;
                count(nested, inner, depth.checked_sub(1)?, room)?;
            }
            _ => skip_field(wire, tag, &mut body, DecodeContext::default()).ok()?,
        }
    }
    Some(())
}

/// The message, unless it is malformed or holds too much. It is counted before
/// it is decoded, since an entry takes far more memory than its bytes.
pub(crate) fn decode(body: &[u8]) -> Option<Payload> {
    let mut room = Room {
        metrics: MESSAGE_METRICS_MAX,
        properties: MESSAGE_PROPERTIES_MAX,
    };
    count(body, Part::Payload, MESSAGE_DEPTH_MAX, &mut room)?;
    <Payload as prost::Message>::decode(body).ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    NodeBirth,
    NodeDeath,
    NodeData,
    DeviceBirth,
    DeviceDeath,
    DeviceData,
}

/// `spBv1.0/{group}/{kind}/{node}[/{device}]`. Commands and host state are
/// not read.
#[derive(Debug)]
pub(crate) struct Topic<'a> {
    pub group: &'a str,
    pub kind: Kind,
    pub node: &'a str,
    /// Empty for a message of the edge node itself.
    pub device: &'a str,
}

pub(crate) fn topic(topic: &str) -> Option<Topic<'_>> {
    let mut parts = topic.split('/');
    if parts.next()? != NAMESPACE {
        return None;
    }
    let (group, kind, node) = (parts.next()?, parts.next()?, parts.next()?);
    let device = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let kind = match (kind, device.is_some()) {
        ("NBIRTH", false) => Kind::NodeBirth,
        ("NDEATH", false) => Kind::NodeDeath,
        ("NDATA", false) => Kind::NodeData,
        ("DBIRTH", true) => Kind::DeviceBirth,
        ("DDEATH", true) => Kind::DeviceDeath,
        ("DDATA", true) => Kind::DeviceData,
        _ => return None,
    };
    let device = device.unwrap_or_default();
    let fits = |part: &str| part.chars().count() <= NAME_MAX && !part.contains('\0');
    (fits(group)
        && fits(node)
        && fits(device)
        && !group.is_empty()
        && !node.is_empty()
        && (device.is_empty()
            != matches!(
                kind,
                Kind::DeviceBirth | Kind::DeviceDeath | Kind::DeviceData
            )))
    .then_some(Topic {
        group,
        kind,
        node,
        device,
    })
}

/// The `NCMD` topic and payload that ask a node to send its births again.
pub(crate) fn rebirth(group: &str, node: &str, now: SystemTime) -> (String, Vec<u8>) {
    let at = millis(now);
    let payload = Payload {
        timestamp: Some(at),
        metrics: vec![Metric {
            name: Some(REBIRTH.into()),
            timestamp: Some(at),
            datatype: Some(11),
            value: Some(Value::Boolean(true)),
            ..Metric::default()
        }],
        seq: None,
    };
    (
        format!("{NAMESPACE}/{group}/NCMD/{node}"),
        prost::Message::encode_to_vec(&payload),
    )
}

pub(crate) fn millis(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// A payload time, or `received` when it is absent or cannot be true: before
/// 2000, or more than a day ahead of this server.
pub(crate) fn instant(millis: Option<u64>, received: SystemTime) -> SystemTime {
    const EARLIEST: u64 = 946_684_800_000;
    millis
        .filter(|at| *at >= EARLIEST && *at <= self::millis(received) + 86_400_000)
        .map_or(received, |at| UNIX_EPOCH + Duration::from_millis(at))
}

/// A stored value: its exact text, and a number when it has one. Both are
/// absent for a null.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Stored {
    pub text: Option<String>,
    pub number: Option<f64>,
}

fn clipped(text: &str) -> String {
    text.chars().filter(|c| *c != '\0').take(TEXT_MAX).collect()
}

/// `value` read by its Sparkplug data type. A signed integer travels as the
/// two's complement of the unsigned protobuf field. `None` for a type that is
/// not stored (data sets, bytes, files, arrays, templates).
pub(crate) fn stored(datatype: u32, metric: &Metric) -> Option<Stored> {
    if metric.is_null == Some(true) {
        return Some(Stored::default());
    }
    let whole = |value: i128| Stored {
        text: Some(value.to_string()),
        number: Some(value as f64),
    };
    let real = |text: String, value: f64| Stored {
        text: Some(text),
        number: value.is_finite().then_some(value),
    };
    let raw = match metric.value.as_ref()? {
        Value::Int(value) => Some(u64::from(*value)),
        Value::Long(value) => Some(*value),
        _ => None,
    };
    Some(match (datatype, metric.value.as_ref()?) {
        (1, _) => whole(i128::from(raw? as u8 as i8)),
        (2, _) => whole(i128::from(raw? as u16 as i16)),
        (3, _) => whole(i128::from(raw? as u32 as i32)),
        (4, _) => whole(i128::from(raw? as i64)),
        (5..=8, _) => whole(i128::from(raw?)),
        (9, Value::Float(value)) => real(value.to_string(), f64::from(*value)),
        (10, Value::Double(value)) => real(value.to_string(), *value),
        (11, Value::Boolean(value)) => Stored {
            text: Some(value.to_string()),
            number: Some(f64::from(u8::from(*value))),
        },
        (12 | 14 | 15, Value::Text(value)) => Stored {
            text: Some(clipped(value)),
            number: None,
        },
        (13, _) => Stored {
            text: Some(
                jiff::Timestamp::from_millisecond(i64::try_from(raw?).ok()?)
                    .ok()?
                    .to_string(),
            ),
            number: None,
        },
        _ => return None,
    })
}

/// The engineering unit property edge gateways send.
pub(crate) fn unit(metric: &Metric) -> Option<String> {
    let set = metric.properties.as_ref()?;
    set.keys
        .iter()
        .zip(&set.values)
        .find(|(key, _)| matches!(key.as_str(), "engUnit" | "engUnits" | "unit"))
        .and_then(|(_, value)| value.text.as_deref())
        .map(|unit| clipped(unit).chars().take(32).collect())
}

/// One measurable value of a message: a metric, or a member of a template
/// instance named `parent/member`.
#[derive(Debug)]
pub(crate) struct Leaf<'a> {
    pub name: String,
    pub datatype: Option<u32>,
    pub metric: &'a Metric,
}

/// Flattens `metric`, already resolved to `name`, into its leaves.
pub(crate) fn leaves<'a>(
    name: &str,
    datatype: Option<u32>,
    metric: &'a Metric,
    out: &mut Vec<Leaf<'a>>,
) {
    fn walk<'a>(
        name: String,
        datatype: Option<u32>,
        metric: &'a Metric,
        depth: usize,
        out: &mut Vec<Leaf<'a>>,
    ) {
        if name.chars().count() > NAME_MAX || name.contains('\0') {
            return;
        }
        match &metric.value {
            Some(Value::Template(template)) => {
                if template.is_definition != Some(true) && depth < DEPTH_MAX {
                    for member in &template.metrics {
                        if let Some(part) = member.name.as_deref().filter(|part| !part.is_empty()) {
                            walk(
                                format!("{name}/{part}"),
                                member.datatype,
                                member,
                                depth + 1,
                                out,
                            );
                        }
                    }
                }
            }
            _ => out.push(Leaf {
                name,
                datatype,
                metric,
            }),
        }
    }
    walk(name.to_owned(), datatype, metric, 0, out);
}
