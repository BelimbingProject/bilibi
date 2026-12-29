//! The part of MQTT 3.1.1 (OASIS; ISO/IEC 20922) a subscriber needs: connect
//! with a Will, subscribe, publish, acknowledge and ping, over a stream the
//! caller opened. No client library: the listener must connect to the address
//! `ConnectorPolicy` checked, over TLS verified for the configured name.
use bytes::{Buf, Bytes, BytesMut};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The largest packet accepted. A birth certificate names every metric of an
/// edge node, so it is the large one.
const MAX_PACKET: usize = 8 * 1024 * 1024;

pub(crate) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

#[derive(Debug, PartialEq)]
pub(crate) enum Packet {
    /// The CONNACK return code; 0 accepted.
    ConnAck(u8),
    /// The granted QoS of each filter; 0x80 refused.
    SubAck(Vec<u8>),
    Publish {
        topic: String,
        payload: Bytes,
        /// The packet identifier to acknowledge, at QoS 1.
        ack: Option<u16>,
    },
    Other,
}

pub(crate) struct Connect<'a> {
    pub client_id: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub will_topic: &'a str,
    /// Sent retained at QoS 1.
    pub will: &'a [u8],
    pub keep_alive: u16,
}

pub(crate) struct Connection {
    stream: Box<dyn Stream>,
    buffer: BytesMut,
}

fn broken(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}
fn text(out: &mut Vec<u8>, value: &[u8]) -> io::Result<()> {
    let length = u16::try_from(value.len()).map_err(|_| broken("field too long"))?;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(value);
    Ok(())
}
/// A fixed header and its body.
fn packet(first: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![first];
    let mut length = body.len();
    loop {
        let byte = (length % 128) as u8;
        length /= 128;
        out.push(if length > 0 { byte | 128 } else { byte });
        if length == 0 {
            break;
        }
    }
    out.extend_from_slice(body);
    out
}

/// The next whole packet of `buffer`, if it holds one.
fn parse(buffer: &mut BytesMut) -> io::Result<Option<Packet>> {
    let Some(&first) = buffer.first() else {
        return Ok(None);
    };
    let (mut length, mut shift, mut header) = (0usize, 0u32, 1usize);
    loop {
        let Some(&byte) = buffer.get(header) else {
            return Ok(None);
        };
        length |= usize::from(byte & 127) << shift;
        header += 1;
        if byte & 128 == 0 {
            break;
        }
        shift += 7;
        if shift > 21 {
            return Err(broken("remaining length"));
        }
    }
    if length > MAX_PACKET {
        return Err(broken("packet too large"));
    }
    if buffer.len() < header + length {
        buffer.reserve(header + length - buffer.len());
        return Ok(None);
    }
    buffer.advance(header);
    let mut body = buffer.split_to(length).freeze();
    Ok(Some(match first >> 4 {
        2 if body.len() == 2 => Packet::ConnAck(body[1]),
        9 if body.len() >= 3 => Packet::SubAck(body[2..].to_vec()),
        3 => {
            let qos = (first >> 1) & 3;
            if qos > 1 || body.len() < 2 {
                return Err(broken("publish"));
            }
            let size = usize::from(body.get_u16());
            if body.len() < size + if qos == 1 { 2 } else { 0 } {
                return Err(broken("publish"));
            }
            let topic = String::from_utf8(body.split_to(size).to_vec())
                .map_err(|_| broken("topic is not UTF-8"))?;
            let ack = (qos == 1).then(|| body.get_u16());
            Packet::Publish {
                topic,
                payload: body,
                ack,
            }
        }
        _ => Packet::Other,
    }))
}

impl Connection {
    pub(crate) fn new(stream: Box<dyn Stream>) -> Self {
        Self {
            stream,
            buffer: BytesMut::with_capacity(16 * 1024),
        }
    }

    /// The next packet. Cancel safe: a partial packet stays buffered.
    pub(crate) async fn read(&mut self) -> io::Result<Packet> {
        loop {
            if let Some(packet) = parse(&mut self.buffer)? {
                return Ok(packet);
            }
            if self.stream.read_buf(&mut self.buffer).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    }

    async fn send(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        let write = async {
            self.stream.write_all(&bytes).await?;
            self.stream.flush().await
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), write)
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }

    /// CONNECT with a clean session, as Sparkplug requires of a host.
    pub(crate) async fn connect(&mut self, connect: &Connect<'_>) -> io::Result<()> {
        let mut body = Vec::new();
        text(&mut body, b"MQTT")?;
        body.push(4);
        // Clean session, Will, Will QoS 1, Will retain.
        let mut flags = 0b0010_1110;
        if !connect.username.is_empty() {
            flags |= 0b1000_0000;
            if !connect.password.is_empty() {
                flags |= 0b0100_0000;
            }
        }
        body.push(flags);
        body.extend_from_slice(&connect.keep_alive.to_be_bytes());
        text(&mut body, connect.client_id.as_bytes())?;
        text(&mut body, connect.will_topic.as_bytes())?;
        text(&mut body, connect.will)?;
        if !connect.username.is_empty() {
            text(&mut body, connect.username.as_bytes())?;
            if !connect.password.is_empty() {
                text(&mut body, connect.password.as_bytes())?;
            }
        }
        self.send(packet(0x10, &body)).await
    }

    /// Subscribes one filter at QoS 1.
    pub(crate) async fn subscribe(&mut self, filter: &str) -> io::Result<()> {
        let mut body = 1u16.to_be_bytes().to_vec();
        text(&mut body, filter.as_bytes())?;
        body.push(1);
        self.send(packet(0x82, &body)).await
    }

    /// Publishes at QoS 0, or retained at QoS 1.
    pub(crate) async fn publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        retained: bool,
    ) -> io::Result<()> {
        let mut body = Vec::new();
        text(&mut body, topic.as_bytes())?;
        if retained {
            // The only QoS 1 publish is the host's state, one in flight.
            body.extend_from_slice(&2u16.to_be_bytes());
        }
        body.extend_from_slice(payload);
        self.send(packet(if retained { 0x33 } else { 0x30 }, &body))
            .await
    }

    pub(crate) async fn acknowledge(&mut self, id: u16) -> io::Result<()> {
        self.send(packet(0x40, &id.to_be_bytes())).await
    }

    pub(crate) async fn ping(&mut self) -> io::Result<()> {
        self.send(packet(0xC0, &[])).await
    }

    /// DISCONNECT: the server then drops the Will.
    pub(crate) async fn disconnect(&mut self) -> io::Result<()> {
        self.send(packet(0xE0, &[])).await?;
        self.stream.shutdown().await
    }
}
